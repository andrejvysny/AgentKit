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
