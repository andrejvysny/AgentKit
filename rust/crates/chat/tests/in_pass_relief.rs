//! ADR 0034, in-pass rule: one autonomous turn (one attempt, many model
//! requests) is masked between its requests once they pass the trigger, so it
//! ends with an answer instead of `context_overflow`. The batch is the same
//! durable record a later attempt applies.
#![cfg(unix)]

use agentkit_chat::*;
use agentkit_core::{
    ChatMessage, ChatProvider, ChatRequest, CoreError, OutputGate, OutputHandle, OutputStore,
    ProviderEvent, ProviderStream, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use agentkit_engine::{SharedRuntime, SystemRuntime, TaskExecutor};
use agentkit_governance::{
    ContributedTool, GovernanceResult, ToolContributionContext, ToolContributor,
};
use agentkit_sessions::*;
use agentkit_store::{RecoveryMode, SqliteStore, TaskStatus};
use agentkit_testkit::{InMemoryOutputStore, ManualClock};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// Tool rounds of the long turn: about 1,250 tokens each, so the turn needs
/// far more than the 26k-token message budget of `WINDOW`.
const LONG_ROUNDS: usize = 26;
const WINDOW: &str =
    r#"{"windowTokens":30000,"reserveTokens":4000,"masking":{"keepRecentTokens":4000}}"#;
const MASKED: &str = "[result masked to save context · ";

/// Asks for `read_file` until the turn has `rounds` results, then answers.
/// With `block_after_batch` it never answers the second request that carries
/// masked results: the attempt hangs there until the test kills it.
struct Model {
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    rounds: Arc<AtomicUsize>,
    reasoning: bool,
    /// Characters of reasoning per call.
    reasoning_chars: usize,
    block_after_batch: bool,
    blocked: Arc<AtomicBool>,
}

/// Tool results since the turn's user message. The attachments the loop
/// lifts out of a result ride in a user message of parts: not a turn.
fn rounds_done(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .rev()
        .take_while(|message| message.role != "user" || message.content.is_array())
        .filter(|message| message.role == "tool")
        .count()
}

fn is_masked(message: &ChatMessage) -> bool {
    message.role == "tool"
        && message
            .content
            .as_str()
            .is_some_and(|text| text.starts_with(MASKED))
}

#[async_trait]
impl ChatProvider for Model {
    fn id(&self) -> &str {
        "test"
    }
    fn stream_chat(&self, input: ChatRequest, _: CancellationToken) -> ProviderStream {
        let done = rounds_done(&input.messages);
        let ask = !input.tools.is_empty() && done < self.rounds.load(Ordering::SeqCst);
        let masked_before = {
            let mut requests = self.requests.lock().unwrap();
            let seen = requests
                .iter()
                .filter(|request| request.messages.iter().any(is_masked))
                .count();
            requests.push(input.clone());
            seen
        };
        if self.block_after_batch
            && masked_before == 1
            && input.messages.iter().any(is_masked)
            && !self.blocked.swap(true, Ordering::SeqCst)
        {
            return Box::pin(futures::stream::pending());
        }
        let calls = if ask {
            vec![agentkit_core::ToolCall {
                id: match done {
                    0 => "call".to_owned(),
                    n => format!("call-{n}"),
                },
                name: "read_file".into(),
                arguments_json: "{\"path\":\"a.txt\"}".into(),
            }]
        } else {
            vec![]
        };
        let finish = if ask { "tool_calls" } else { "stop" };
        let content = if ask { "" } else { "done" };
        let event = if ask && self.reasoning {
            ProviderEvent::Event {
                kind: "run.message.completed".into(),
                data: json!({
                    "content": content, "toolCallCount": calls.len(), "toolCalls": calls,
                    "finishReason": finish,
                    "reasoningContent": format!("THINK {}", "r".repeat(self.reasoning_chars)),
                }),
            }
        } else {
            ProviderEvent::Completed {
                content: content.into(),
                tool_calls: calls,
                finish_reason: finish.into(),
            }
        };
        Box::pin(futures::stream::iter([Ok(event)]))
    }
}

/// About 5 KiB per call, numbered. With `attachments` the first three
/// results carry `modelContent`; with `live` the first one carries the read
/// details that make it a live read.
struct ReadFile {
    definition: ToolDefinition,
    calls: AtomicUsize,
    attachments: bool,
    live: bool,
    /// The live reads the tool was handed, per call.
    seen_live: Arc<Mutex<Vec<usize>>>,
}

#[async_trait]
impl Tool for ReadFile {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let live = context.metadata.get(agentkit_core::LIVE_READS_METADATA_KEY);
        let live = live.and_then(Value::as_array).map_or(0, Vec::len);
        self.seen_live.lock().unwrap().push(live);
        let body = format!(
            "RESULT-{n}\n{}",
            "the quick brown fox jumps over the lazy dog\n".repeat(110)
        );
        let mut data = json!({"content": body});
        if self.live && n == 0 {
            data = json!({"content": body, "canonicalPath": "/w/a.txt", "sha256": "ab".repeat(32),
                "offset": 1, "limit": null, "lines": 110, "complete": true});
        }
        let model_content = (self.attachments && n < 3)
            .then(|| vec![json!({"type": "text", "text": format!("ATTACHED-{n}")})]);
        Ok(ToolResult {
            ok: true,
            data: Some(data),
            sources: vec![],
            warnings: vec![],
            truncated: false,
            limits: context.limits,
            model_data: None,
            summary: None,
            status: None,
            model_content,
        })
    }
}

struct ReadContributor(Arc<dyn Tool>);

#[async_trait]
impl ToolContributor for ReadContributor {
    fn namespace(&self) -> &str {
        "coding"
    }
    async fn contribute(
        &self,
        _: &ToolContributionContext,
    ) -> GovernanceResult<Vec<ContributedTool>> {
        Ok(vec![ContributedTool::Read(self.0.clone())])
    }
}

#[derive(Default)]
struct Setup {
    reasoning: bool,
    /// Large reasoning on every call, from a model whose profile does not
    /// send it back.
    unsent_reasoning: bool,
    attachments: bool,
    live_reads: bool,
    block_after_batch: bool,
    usage: Option<Arc<dyn UsageAuthorizer>>,
}

struct Session {
    store: SqliteStore,
    host: AgentHost,
    service: AgentSessionService<SqliteStore>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    outputs: Arc<InMemoryOutputStore>,
    rounds: Arc<AtomicUsize>,
    blocked: Arc<AtomicBool>,
    seen_live: Arc<Mutex<Vec<usize>>>,
}

async fn session(context: &str, setup: Setup) -> Session {
    let requests = Arc::new(Mutex::new(vec![]));
    let rounds = Arc::new(AtomicUsize::new(1));
    let blocked = Arc::new(AtomicBool::new(false));
    let seen_live = Arc::new(Mutex::new(vec![]));
    let outputs = Arc::new(InMemoryOutputStore::new(ManualClock::new(
        1_760_000_000_000,
    )));
    let tool: Arc<dyn Tool> = Arc::new(ReadFile {
        definition: serde_json::from_value(json!({
            "name": "read_file", "version": "1", "effect": "read",
            "capability": "fs.read", "description": "read",
            "inputSchema": {"type": "object"},
        }))
        .unwrap(),
        calls: AtomicUsize::new(0),
        attachments: setup.attachments,
        live: setup.live_reads,
        seen_live: seen_live.clone(),
    });
    let model = Model {
        requests: requests.clone(),
        rounds: rounds.clone(),
        reasoning: setup.reasoning || setup.unsent_reasoning,
        reasoning_chars: if setup.unsent_reasoning { 4000 } else { 400 },
        block_after_batch: setup.block_after_batch,
        blocked: blocked.clone(),
    };
    let store_port: Arc<dyn OutputStore> = outputs.clone();
    let executor: Arc<dyn TaskExecutor<SqliteStore>> = Arc::new(
        AgentExecutor::new(Arc::new(model), Arc::new(ToolRegistry::new())).with_options(
            AgentExecutorOptions {
                max_tool_iterations: 48,
                usage: setup.usage,
                tool_contributors: vec![Arc::new(ReadContributor(tool))],
                output: Some(Arc::new(OutputGate::new(store_port))),
                ..Default::default()
            },
        ),
    );
    let store = SqliteStore::memory(64).unwrap();
    let runtime: SharedRuntime = Arc::new(SystemRuntime);
    let host = AgentHost::new(
        store.clone(),
        HashMap::from([(CHAT_TURN_TASK_KIND.to_owned(), executor)]),
        runtime.clone(),
        HostOptions::default(),
    )
    .unwrap();
    let service = AgentSessionService::new(AgentSessionServiceDeps {
        store: store.clone(),
        runtime,
        plan_approval: None,
        wake: Some(host.wake_handle()),
    })
    .with_profiles(Arc::new(
        ProfileRegistry::new(&[json!({"id":"coding","instructions":"","tools":["read_file"]})])
            .unwrap(),
    ));
    host.set_session_flush_planner(Arc::new(service.clone()))
        .await;
    let input = CreateSessionInput {
        session_id: Some("s1".into()),
        title: None,
        profile_id: "coding".into(),
        profile_digest: None,
        reasoning_effort: None,
        content_selection: None,
        provider_id: None,
        model: Some("model".into()),
        workspace: None,
        context: Some(serde_json::from_str(context).unwrap()),
        skills: None,
        turn_kind: None,
        execution_mode: None,
        metadata: None,
    };
    if setup.reasoning {
        let mut profile =
            agentkit_core::builtin_profile(agentkit_core::GENERIC_PROFILE_ID).unwrap();
        profile.reasoning.send_back = true;
        let input = CreateSessionInput {
            metadata: Some(with_model_profile(&json!({}), &profile)),
            ..input
        };
        service
            .create_session_with_host_metadata(&input)
            .await
            .unwrap();
    } else {
        service.create_session(&input).await.unwrap();
    }
    Session {
        store,
        host,
        service,
        requests,
        outputs,
        rounds,
        blocked,
        seen_live,
    }
}

impl Session {
    async fn send(&self, text: &str) -> String {
        let sent = self
            .service
            .send(
                "s1",
                &SendInput {
                    frozen_payload: None,
                    content: json!(text),
                    input_id: None,
                    when_busy: WhenBusy::Reject,
                    turn_id: None,
                    on_settled: None,
                },
            )
            .await
            .unwrap();
        let AgentSendResult::Turn { turn_id, .. } = sent else {
            panic!("an idle session starts the turn")
        };
        turn_id
    }

    async fn status(&self, turn_id: &str) -> TaskStatus {
        self.store.get_task(turn_id).await.unwrap().unwrap().status
    }

    /// One turn of `rounds` tool rounds, run to its end.
    async fn turn(&self, text: &str, rounds: usize) -> String {
        self.rounds.store(rounds, Ordering::SeqCst);
        let turn_id = self.send(text).await;
        self.host.run_once().await.unwrap();
        let task = self.store.get_task(&turn_id).await.unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Completed, "{:?}", task.error);
        turn_id
    }

    async fn cache_breaks(&self, turn_id: &str) -> Vec<Value> {
        self.store
            .events_after_number(turn_id, None, 1000)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event["type"] == "context.cache_break")
            .map(|event| event.event["data"].clone())
            .collect()
    }

    async fn masks(&self) -> usize {
        self.store.list_context_masks("s1").await.unwrap().len()
    }

    fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn is_prefix(old: &[ChatMessage], new: &[ChatMessage]) -> bool {
    new.len() >= old.len() && old.iter().zip(new).all(|(a, b)| a == b)
}

/// The first request that carries masked results.
fn first_masked(requests: &[ChatRequest]) -> usize {
    requests
        .iter()
        .position(|request| request.messages.iter().any(is_masked))
        .expect("a request after the trigger carries masked results")
}

fn assert_paired(requests: &[ChatRequest]) {
    for (at, request) in requests.iter().enumerate() {
        for (index, message) in request.messages.iter().enumerate() {
            for call in &message.tool_calls {
                assert!(
                    request.messages[index + 1..]
                        .iter()
                        .any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some(&call.id)),
                    "request {at}: call {} lost its result",
                    call.id
                );
            }
        }
    }
}

fn has_reasoning(message: &ChatMessage) -> bool {
    message
        .metadata
        .as_ref()
        .is_some_and(|metadata| metadata.contains_key(agentkit_core::REASONING_METADATA_KEY))
}

#[tokio::test]
async fn without_masking_the_long_turn_overflows() {
    let s = session(
        r#"{"windowTokens":30000,"reserveTokens":4000,"masking":{"enabled":false}}"#,
        Setup::default(),
    )
    .await;
    s.turn("warm up", 1).await;
    s.rounds.store(LONG_ROUNDS, Ordering::SeqCst);
    let long = s.send("work through the build").await;
    s.host.run_once().await.unwrap();
    let task = s.store.get_task(&long).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    let failed: Vec<Value> = s
        .store
        .events_after_number(&long, None, 1000)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event["type"] == "run.failed")
        .map(|event| event.event["data"].clone())
        .collect();
    assert!(
        failed
            .iter()
            .any(|data| data.to_string().contains("context_overflow")),
        "{failed:?} {:?}",
        task.error
    );
}

#[tokio::test]
async fn a_long_turn_is_masked_between_its_requests() {
    let s = session(WINDOW, Setup::default()).await;
    // An earlier run used call id `call` as well: the overlay must find the
    // long turn's own `call`, counted from the end.
    s.turn("warm up", 1).await;
    let warm = s.requests().len();
    let long = s.turn("work through the build", LONG_ROUNDS).await;
    let requests = s.requests()[warm..].to_vec();
    assert_eq!(requests.len(), LONG_ROUNDS + 1);
    let batch = first_masked(&requests);
    assert!(batch > 0);
    let (before, after) = (&requests[batch - 1], &requests[batch]);
    assert_eq!(before.messages.len(), after.messages.len() - 2);
    // Each masked body pages back exactly the result that stood there.
    for (index, message) in after.messages.iter().enumerate() {
        if !is_masked(message) {
            continue;
        }
        let old = &before.messages[index];
        assert_eq!(old.tool_call_id, message.tool_call_id);
        let text = message.content.as_str().unwrap();
        let handle = text
            .rsplit("handle ")
            .next()
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap();
        let info = s
            .outputs
            .info(&OutputHandle::parse(handle).unwrap())
            .await
            .unwrap();
        let shown = old.content.as_str().unwrap();
        assert!(shown.contains("RESULT-"), "{shown}");
        assert_eq!(info.sha256, agentkit_kernel::sha256_hex(shown));
    }
    // The warm-up's result is old enough to go; the newest batch stays.
    let results: Vec<&ChatMessage> = after.messages.iter().filter(|m| m.role == "tool").collect();
    assert!(is_masked(results[0]), "the earlier run's `call`");
    assert!(!is_masked(results.last().unwrap()));
    // One break per batch, each a mask break.
    let breaks = s.cache_breaks(&long).await;
    assert!(!breaks.is_empty());
    assert_eq!(breaks.len(), s.masks().await, "{breaks:?}");
    assert!(
        breaks.iter().all(|data| data["reason"] == "mask"),
        "{breaks:?}"
    );
    // The two requests after the batch share every byte before the newest
    // step: the overlay replays identically.
    assert!(is_prefix(&after.messages, &requests[batch + 1].messages));
    assert_paired(&requests);
}

#[tokio::test]
async fn a_send_back_profile_drops_old_reasoning_between_requests() {
    let setup = Setup {
        reasoning: true,
        ..Setup::default()
    };
    let s = session(WINDOW, setup).await;
    s.turn("warm up", 1).await;
    let warm = s.requests().len();
    let long = s.turn("work through the build", LONG_ROUNDS).await;
    let requests = s.requests()[warm..].to_vec();
    let after = &requests[first_masked(&requests)];
    let calls: Vec<&ChatMessage> = after
        .messages
        .iter()
        .filter(|m| m.role == "assistant" && !m.tool_calls.is_empty())
        .collect();
    assert!(
        !has_reasoning(calls[0]),
        "the oldest call lost its reasoning"
    );
    assert!(
        has_reasoning(calls.last().unwrap()),
        "the newest call kept it"
    );
    let records = s.store.list_context_masks("s1").await.unwrap();
    // Newest first: the last record is the first batch.
    let dropped = records.last().unwrap()["reasoning"]
        .as_array()
        .map_or(0, Vec::len);
    assert!(dropped > 0);
    let breaks = s.cache_breaks(&long).await;
    assert_eq!(breaks[0]["reason"], "mask");
    assert_eq!(breaks[0]["reasoning_dropped"], dropped);
    assert_paired(&requests);
}

#[tokio::test]
async fn the_next_attempt_assembles_the_masked_view_without_a_second_break() {
    let setup = Setup {
        block_after_batch: true,
        ..Setup::default()
    };
    let s = session(WINDOW, setup).await;
    s.turn("warm up", 1).await;
    s.rounds.store(LONG_ROUNDS, Ordering::SeqCst);
    let long = s.send("work through the build").await;
    // Attempt 1 runs past its first in-pass batch, then dies mid-request.
    let host = s.host.clone();
    let running = tokio::spawn(async move { host.run_once().await });
    let blocked = s.blocked.clone();
    tokio::time::timeout(Duration::from_secs(10), async move {
        while !blocked.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the attempt reached the request after the batch");
    running.abort();
    let _ = running.await;
    let (masks, breaks) = (s.masks().await, s.cache_breaks(&long).await);
    assert_eq!((masks, breaks.len()), (1, 1), "{breaks:?}");
    let sent = s.requests().len();
    let hung = s.requests()[sent - 1].clone();
    s.store
        .recover(now_ms() + 601_000, 10, 0, RecoveryMode::Manual)
        .await
        .unwrap();
    s.service.resume("s1", &long).await.unwrap();
    s.host.run_once().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !s.status(&long).await.is_terminal() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the resumed turn settles");
    assert_eq!(s.status(&long).await, TaskStatus::Completed);
    // Attempt 2's first request applies the stored record: every result the
    // hung request showed masked is masked the same way.
    let resumed = &s.requests()[sent];
    let bodies = |request: &ChatRequest| -> Vec<Value> {
        request
            .messages
            .iter()
            .filter(|m| is_masked(m))
            .map(|m| m.content.clone())
            .collect()
    };
    assert_eq!(bodies(resumed), bodies(&hung));
    // A break only for a record written after the resume, never again for
    // the one attempt 1 announced.
    let after = s.cache_breaks(&long).await;
    assert_eq!(
        after.len() - breaks.len(),
        s.masks().await - masks,
        "{after:?}"
    );
    assert!(
        after[1..]
            .iter()
            .all(|data| data["epoch"] != breaks[0]["epoch"])
    );
    assert!(
        after.iter().all(|data| data["recovered"].is_null()),
        "{after:?}"
    );
    assert_paired(&s.requests());
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// Refuses the first request whose estimate dropped: the one a batch relieved.
#[derive(Default)]
struct RefuseRelieved {
    last: Mutex<u64>,
    refused: AtomicBool,
}

#[async_trait]
impl UsageAuthorizer for RefuseRelieved {
    async fn authorize(&self, _: &str, usage: &Value) -> ChatResult<()> {
        let estimate = usage["estimatedPromptTokens"].as_u64().unwrap();
        let last = std::mem::replace(&mut *self.last.lock().unwrap(), estimate);
        if estimate + 1_000 < last && !self.refused.swap(true, Ordering::SeqCst) {
            return Err(ChatError::HookTimeout("usage.authorize".into()));
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_relieved_request_that_fails_still_reports_its_break() {
    let refusing = Arc::new(RefuseRelieved::default());
    let setup = Setup {
        usage: Some(refusing.clone()),
        ..Setup::default()
    };
    let s = session(WINDOW, setup).await;
    s.turn("warm up", 1).await;
    s.rounds.store(LONG_ROUNDS, Ordering::SeqCst);
    let long = s.send("work through the build").await;
    let _ = s.host.run_once().await;
    assert!(refusing.refused.load(Ordering::SeqCst));
    assert_eq!(s.masks().await, 1, "the batch was committed");
    let breaks = s.cache_breaks(&long).await;
    assert_eq!(breaks.len(), 1, "{breaks:?}");
    assert_eq!(breaks[0]["reason"], "mask");
}

/// Hangs on the first request whose estimate dropped, the one a batch
/// relieved: past the batch's commit, before any of its events reach the run.
#[derive(Default)]
struct HangRelieved {
    last: Mutex<u64>,
    hung: AtomicBool,
}

#[async_trait]
impl UsageAuthorizer for HangRelieved {
    async fn authorize(&self, _: &str, usage: &Value) -> ChatResult<()> {
        let estimate = usage["estimatedPromptTokens"].as_u64().unwrap();
        let last = std::mem::replace(&mut *self.last.lock().unwrap(), estimate);
        if estimate + 1_000 < last && !self.hung.swap(true, Ordering::SeqCst) {
            futures::future::pending::<()>().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_break_lost_with_its_request_is_recovered_once() {
    let hanging = Arc::new(HangRelieved::default());
    let setup = Setup {
        usage: Some(hanging.clone()),
        ..Setup::default()
    };
    let s = session(WINDOW, setup).await;
    s.turn("warm up", 1).await;
    s.rounds.store(LONG_ROUNDS, Ordering::SeqCst);
    let long = s.send("work through the build").await;
    let host = s.host.clone();
    let running = tokio::spawn(async move { host.run_once().await });
    let hung = hanging.clone();
    tokio::time::timeout(Duration::from_secs(5), async move {
        while !hung.hung.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the relieved request reached the usage check");
    running.abort();
    let _ = running.await;
    // The batch is committed; its break never reached the log.
    assert_eq!(s.masks().await, 1);
    assert!(s.cache_breaks(&long).await.is_empty());
    s.store
        .recover(now_ms() + 601_000, 10, 0, RecoveryMode::Manual)
        .await
        .unwrap();
    s.service.resume("s1", &long).await.unwrap();
    s.host.run_once().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !s.status(&long).await.is_terminal() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the resumed turn settles");
    assert_eq!(s.status(&long).await, TaskStatus::Completed);
    // Attempt 2 announces the lost break once; every later batch has its own.
    let breaks = s.cache_breaks(&long).await;
    assert_eq!(breaks[0]["recovered"], true, "{breaks:?}");
    assert_eq!(breaks[0]["reason"], "mask", "{breaks:?}");
    assert!(breaks[1..].iter().all(|data| data["recovered"].is_null()));
    assert_eq!(breaks.len(), s.masks().await, "{breaks:?}");
}

#[tokio::test]
async fn a_later_turn_does_not_announce_a_delivered_in_pass_break_again() {
    let s = session(WINDOW, Setup::default()).await;
    s.turn("warm up", 1).await;
    let long = s.turn("work through the build", LONG_ROUNDS).await;
    assert!(!s.cache_breaks(&long).await.is_empty());
    let next = s.turn("thanks", 0).await;
    assert_eq!(s.cache_breaks(&next).await, Vec::<Value>::new());
}

#[tokio::test]
async fn reasoning_that_is_never_sent_neither_triggers_nor_overflows() {
    let setup = Setup {
        unsent_reasoning: true,
        ..Setup::default()
    };
    let s = session(WINDOW, setup).await;
    s.turn("warm up", 1).await;
    let warm = s.requests().len();
    let long = s.turn("work through the build", LONG_ROUNDS).await;
    let requests = s.requests()[warm..].to_vec();
    assert!(
        requests
            .iter()
            .all(|request| !request.messages.iter().any(has_reasoning)),
        "no request carries reasoning it does not send"
    );
    first_masked(&requests);
    let breaks = s.cache_breaks(&long).await;
    assert_eq!(breaks.len(), s.masks().await, "{breaks:?}");
    assert!(breaks.iter().all(|data| data["reason"] == "mask"));
    assert_paired(&requests);
}

#[tokio::test]
async fn an_in_pass_record_is_all_in_the_request_of_its_pass() {
    let setup = Setup {
        attachments: true,
        ..Setup::default()
    };
    let s = session(WINDOW, setup).await;
    s.turn("warm up", 1).await;
    let warm = s.requests().len();
    let long = s.turn("work through the build", LONG_ROUNDS).await;
    let requests = s.requests()[warm..].to_vec();
    let after = &requests[first_masked(&requests)];
    // Newest first: the last record is the first batch, written in the pass.
    let records = s.store.list_context_masks("s1").await.unwrap();
    let first = records.last().unwrap();
    let shown = after.messages.iter().filter(|m| is_masked(m)).count();
    assert_eq!(shown, first["masks"].as_array().unwrap().len(), "{first}");
    assert_eq!(first["images"], json!([]));
    // The results the loop rewrote for the request stay whole.
    let attached: Vec<&ChatMessage> = after
        .messages
        .iter()
        .filter(|m| m.role == "user" && m.content.is_array())
        .collect();
    assert_eq!(attached.len(), 3, "the three results with attachments");
    let breaks = s.cache_breaks(&long).await;
    assert_eq!(
        breaks[0]["results_masked"],
        first["masks"].as_array().unwrap().len()
    );
    assert_paired(&requests);
}

#[tokio::test]
async fn a_read_the_tools_may_stub_stays_whole_through_the_pass() {
    let setup = Setup {
        live_reads: true,
        ..Setup::default()
    };
    let s = session(WINDOW, setup).await;
    s.turn("warm up", 1).await;
    let warm = s.requests().len();
    s.turn("work through the build", LONG_ROUNDS).await;
    // The long turn's tools were handed the warm-up's read as live.
    assert!(
        s.seen_live.lock().unwrap()[1..]
            .iter()
            .all(|live| *live == 1)
    );
    let requests = s.requests()[warm..].to_vec();
    let batch = first_masked(&requests);
    for request in &requests[batch..] {
        let read = request.messages.iter().find(|m| m.role == "tool").unwrap();
        assert!(!is_masked(read), "the live read is masked");
        assert!(read.content.as_str().unwrap().contains("RESULT-0"));
    }
    assert_paired(&requests);
}
