use super::*;
use agentkit_core::ToolCall;
use serde_json::json;

fn call(id: &str, reasoning: Option<&str>) -> ChatMessage {
    let mut message = ChatMessage::text("assistant", "");
    message.tool_calls.push(ToolCall {
        id: id.into(),
        name: "read_file".into(),
        arguments_json: "{}".into(),
    });
    if let Some(text) = reasoning {
        message.metadata = Some(serde_json::Map::from_iter([(
            agentkit_core::REASONING_METADATA_KEY.to_owned(),
            json!(text),
        )]));
    }
    message
}

fn result(id: &str, text: &str) -> ChatMessage {
    let mut message = ChatMessage::text("tool", text);
    message.tool_call_id = Some(id.into());
    message
}

/// Two runs that both used call id `call`: the store history and the
/// request the loop built, which leads with the system prompt.
fn histories() -> (Vec<Entry>, Vec<ChatMessage>) {
    let messages = vec![
        ChatMessage::text("user", "one"),
        call("call", Some("think 1")),
        result("call", "RESULT-0"),
        ChatMessage::text("assistant", "done"),
        ChatMessage::text("user", "two"),
        call("call", Some("think 2")),
        result("call", "RESULT-1"),
        call("call-1", Some("think 3")),
        result("call-1", "RESULT-2"),
    ];
    let entries = messages
        .iter()
        .enumerate()
        .map(|(at, message)| (message.clone(), Some(format!("m{at}"))))
        .collect();
    let mut request = messages;
    request.insert(0, ChatMessage::text("system", "S"));
    (entries, request)
}

#[test]
fn only_tool_requests_off_the_continuation_lane_are_eligible() {
    let tools = vec![
        serde_json::from_value::<ToolDefinition>(json!({
            "name": "read_file", "version": "1", "effect": "read",
            "capability": "fs.read", "description": "read", "inputSchema": {"type": "object"},
        }))
        .unwrap(),
    ];
    let base = ChatRequest {
        tools,
        ..ChatRequest::default()
    };
    assert!(eligible(&base));
    assert!(!eligible(&ChatRequest::default()), "tool-less");
    let resumed = ChatRequest {
        continuation: Some(json!({})),
        ..base.clone()
    };
    assert!(!eligible(&resumed), "continuation");
    let required = ChatRequest {
        continuation_required: true,
        ..base.clone()
    };
    assert!(!eligible(&required), "continuation required");
    // The lane's first request has no checkpoint yet, but the one it saves
    // replays the bytes it was sent.
    let lane = ChatRequest {
        continuation_scope: Some(agentkit_core::ContinuationScope {
            chat_id: "s1".into(),
            branch_id: "b".into(),
        }),
        ..base
    };
    assert!(!eligible(&lane), "continuation lane");
}

#[test]
fn a_repeated_call_id_is_matched_from_the_end() {
    let (before, mut request) = histories();
    let mut after = before.clone();
    // The second run's `call` (store index 6) is masked, not the first's.
    after[6].0.content = json!("[result masked]");
    masking::drop_reasoning(&mut after[5].0);
    let patches = overlay(&before, &after, &request);
    assert_eq!(
        patches,
        vec![
            Patch::Reasoning {
                index: 6,
                call_id: "call".into(),
                from: json!("think 2"),
            },
            Patch::Content {
                index: 7,
                call_id: "call".into(),
                from: json!("RESULT-1"),
                content: json!("[result masked]"),
            },
        ]
    );
    replay(&patches, &mut request);
    let once = request.clone();
    replay(&patches, &mut request);
    assert_eq!(request, once, "replay is idempotent");
    assert_eq!(request[3].content, json!("RESULT-0"));
    assert_eq!(request[7].content, json!("[result masked]"));
    assert!(reasoning(&request[2]).is_some());
    assert!(reasoning(&request[6]).is_none());
    assert!(reasoning(&request[8]).is_some());
}

#[test]
fn a_match_with_other_bytes_or_a_moved_message_is_skipped() {
    let (before, mut request) = histories();
    let mut after = before.clone();
    after[2].0.content = json!("[result masked]");
    request[3].content = json!("something else");
    assert!(overlay(&before, &after, &request).is_empty());
    // A replay finds other bytes, or another call, where the patch points.
    let patches = [
        Patch::Content {
            index: 3,
            call_id: "call".into(),
            from: json!("RESULT-0"),
            content: json!("[result masked]"),
        },
        Patch::Content {
            index: 7,
            call_id: "other".into(),
            from: json!("RESULT-1"),
            content: json!("[result masked]"),
        },
    ];
    replay(&patches, &mut request);
    assert_eq!(request[3].content, json!("something else"));
    assert_eq!(request[7].content, json!("RESULT-1"));
}

#[test]
fn only_what_the_request_shows_as_stored_is_placeable() {
    let (mut entries, mut request) = histories();
    // The loop lifted attachments out of the first result for the request.
    request[3].content = json!("RESULT-0 without its attachments");
    // A final answer's reasoning has no call to be found by.
    entries[3].0.metadata = call("x", Some("think")).metadata;
    request[4].metadata = entries[3].0.metadata.clone();
    // The tools may stub a repeat of the newest read.
    let live = HashSet::from(["m8".to_owned()]);
    let mut ids: Vec<String> = placeable(&entries, &request, &live).into_iter().collect();
    ids.sort_unstable();
    assert_eq!(ids, ["m1", "m5", "m6", "m7"]);
    // A batch over the placeable entries leaves no change the overlay drops.
    let mut after = entries.clone();
    after[6].0.content = json!("[result masked]");
    masking::drop_reasoning(&mut after[1].0);
    assert_eq!(overlay(&entries, &after, &request).len(), 2);
}

#[test]
fn a_tool_less_request_carries_the_overlay_but_runs_no_batch() {
    let (_, mut request) = histories();
    let patches = [Patch::Content {
        index: 7,
        call_id: "call".into(),
        from: json!("RESULT-1"),
        content: json!("[result masked]"),
    }];
    let mut input = ChatRequest {
        messages: request.clone(),
        ..ChatRequest::default()
    };
    assert!(!lay_over(&patches, &mut input), "tool-less");
    replay(&patches, &mut request);
    assert_eq!(input.messages, request);
    assert_eq!(input.messages[7].content, json!("[result masked]"));
}

mod committed {
    use super::*;
    use crate::chat::{context_budget::ContextAssembly, history::HistoryPolicy};
    use agentkit_store::{ClaimInput, MessageInput, SqliteStore, SubmitTask};
    use agentkit_testkit::{InMemoryOutputStore, ManualClock};
    use tokio_util::sync::CancellationToken;

    struct Clock;
    impl crate::Runtime for Clock {
        fn now_ms(&self) -> i64 {
            1000
        }
        fn id(&self) -> String {
            "id".into()
        }
    }

    /// A session chat of one turn: eight read calls, each with a 4000-byte
    /// result (about 8000 tokens), in a 10_000-token window (B = 9000,
    /// trigger 7200).
    async fn turn() -> (ExecutionContext, Vec<ChatMessage>) {
        let store = SqliteStore::memory(2).unwrap();
        let descriptor = json!({"agentkit.session": {"version": 1, "profile": {"id": "p"},
            "createdAt": "2026-01-01T00:00:00.000Z",
            "context": {"windowTokens": 10_000, "reserveTokens": 1000}}});
        store
            .create_chat("chat", None, descriptor, 1000)
            .await
            .unwrap();
        let task = SubmitTask {
            task_id: "run".into(),
            kind: crate::CHAT_TURN_TASK_KIND.into(),
            scope_id: "chat".into(),
            payload: json!({}),
            priority: 0,
            now: 1000,
            available_at: None,
            depends_on: vec![],
            parent_task_id: None,
            exclusive_scope: false,
        };
        store.submit(task).await.unwrap();
        let claim = ClaimInput {
            owner_id: "worker".into(),
            now: 1000,
            ttl_ms: 60_000,
            kinds: vec![],
            busy_scopes: vec![],
            max_attempts: 3,
        };
        let claimed = store.claim(claim).await.unwrap().unwrap();
        let context = ExecutionContext {
            task: claimed.task,
            attempt_id: claimed.lease.attempt_id.clone(),
            cancellation: CancellationToken::new(),
            interruption: CancellationToken::new(),
            suspension: Arc::new(Mutex::new(None)),
            store: store.clone(),
            fence: claimed.lease.fence(),
            runtime: Arc::new(Clock),
            event_gate: Arc::new(Mutex::new(())),
        };
        let mut messages = vec![ChatMessage::text("user", "go")];
        for n in 0..8 {
            let id = format!("c{n}");
            messages.push(call(&id, None));
            messages.push(result(&id, &format!("{n}{}", "x".repeat(4000))));
        }
        for (at, message) in messages.iter().enumerate() {
            let input = MessageInput {
                id: Some(format!("m{at}")),
                chat_id: "chat".into(),
                run_id: Some("run".into()),
                role: message.role.clone(),
                content: message.content.clone(),
                tool_call_id: message.tool_call_id.clone(),
                tool_calls: (!message.tool_calls.is_empty())
                    .then(|| serde_json::to_value(&message.tool_calls).unwrap()),
                metadata: json!({"internal": message.role != "user"}),
                ..MessageInput::default()
            };
            store
                .append_message(input, Some(context.fence.clone()), 1000)
                .await
                .unwrap();
        }
        (context, messages)
    }

    fn masked(messages: &[ChatMessage]) -> usize {
        messages
            .iter()
            .filter(|m| {
                m.content
                    .as_str()
                    .is_some_and(|t| t.starts_with("[result masked"))
            })
            .count()
    }

    /// A record this attempt committed, whose overlay it never laid (its
    /// break call failed): the next run finds the stored record enough to
    /// get under the trigger, writes nothing, and still lays it over.
    #[tokio::test]
    async fn a_stored_record_the_request_lacks_is_laid_over_without_a_new_batch() {
        let (context, messages) = turn().await;
        let assembly = ContextAssembly {
            policy: HistoryPolicy::Transcript,
            masking: masking::MaskSettings {
                keep_recent_tokens: 0,
                ..masking::MaskSettings::default()
            },
            auto_compaction: None,
        };
        let budget = ContextBudget::resolve(&context, "chat", "p", "m")
            .await
            .unwrap();
        let outputs: Arc<dyn OutputStore> = Arc::new(InMemoryOutputStore::new(ManualClock::new(
            1_760_000_000_000,
        )));
        let tools = [serde_json::from_value::<ToolDefinition>(json!({
            "name": "read_file", "version": "1", "effect": "read",
            "capability": "fs.read", "description": "read", "inputSchema": {"type": "object"},
        }))
        .unwrap()];
        let relief = Relief::new(Setup {
            session: true,
            context: &context,
            chat_id: "chat",
            anchor: "anchor",
            assembly: &assembly,
            budget: budget.as_ref(),
            tools: &[],
            store: Some(&outputs),
            reasoning_sent: false,
        })
        .unwrap();
        relief
            .arm(0, None, PromptLayout::of(None, None, None), &[])
            .await;
        let request = |messages: &[ChatMessage]| ChatRequest {
            messages: messages.to_vec(),
            tools: tools.to_vec(),
            ..ChatRequest::default()
        };
        let mut first = request(&messages);
        relief.apply(&mut first, false).await;
        let written = context.store.list_context_masks("chat").await.unwrap();
        assert_eq!(written.len(), 1);
        let count = written[0]["masks"].as_array().unwrap().len();
        assert!(count > 0 && masked(&first.messages) == count);
        // Another attempt's state: the record stands, no overlay was laid.
        let armed = relief.state.lock().await.armed.clone();
        *relief.state.lock().await = State {
            armed,
            ..State::default()
        };
        let mut next = request(&messages);
        let events = relief.apply(&mut next, false).await;
        assert_eq!(
            context
                .store
                .list_context_masks("chat")
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(masked(&next.messages), count, "{events:?}");
    }
}
