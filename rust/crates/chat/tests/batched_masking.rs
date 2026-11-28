//! CE-13 (roadmap 2.4, ADR 0034): in a 60-turn tool-heavy session the cached
//! prefix breaks only at the few points where batched masking (or compaction)
//! rewrote it, and every masked result stays readable through its handle.
#![cfg(unix)]

use agentkit_chat::*;
use agentkit_core::{
    ByteOrLineRange, ChatMessage, ChatProvider, ChatRequest, CoreError, Match, OutputError,
    OutputGate, OutputHandle, OutputInfo, OutputMeta, OutputSlice, OutputStore, ProviderEvent,
    ProviderStream, PurgeReport, Runtime, Tool, ToolContext, ToolDefinition, ToolRegistry,
    ToolResult,
};
use agentkit_engine::{SharedRuntime, SystemRuntime, TaskExecutor};
use agentkit_governance::{
    ContributedTool, GovernanceResult, ToolContributionContext, ToolContributor,
};
use agentkit_sessions::*;
use agentkit_store::{SqliteStore, TaskStatus};
use agentkit_testkit::{InMemoryOutputStore, ManualClock, cache_provider::CacheSimulatingProvider};
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

const TURNS: usize = 60;

struct Counter(AtomicU64);
impl Runtime for Counter {
    fn now_ms(&self) -> i64 {
        1_000
    }
    fn id(&self) -> String {
        format!("call-{}", self.0.fetch_add(1, Ordering::SeqCst))
    }
}

/// What the provider billed for one request.
#[derive(Clone, Copy)]
struct Billed {
    prompt: u64,
    cached: u64,
}

/// Cache simulation underneath; a turn asks for `read_file` `rounds` times
/// (once by default), then answers.
struct ToolHeavy {
    cache: CacheSimulatingProvider,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    billed: Arc<Mutex<Vec<Billed>>>,
    rounds: Arc<AtomicUsize>,
    /// Each tool round's completion carries this reasoning.
    reasoning: Option<String>,
}

/// Tool results since the turn's user message.
fn rounds_done(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .rev()
        .take_while(|message| message.role != "user")
        .filter(|message| message.role == "tool")
        .count()
}

#[async_trait]
impl ChatProvider for ToolHeavy {
    fn id(&self) -> &str {
        "test"
    }
    fn stream_chat(&self, input: ChatRequest, cancel: CancellationToken) -> ProviderStream {
        let done = rounds_done(&input.messages);
        let ask = !input.tools.is_empty() && done < self.rounds.load(Ordering::SeqCst);
        // Later rounds of one turn need ids of their own.
        let call_id = match done {
            0 => "call".to_owned(),
            n => format!("call-{n}"),
        };
        self.requests.lock().unwrap().push(input.clone());
        let billed = self.billed.clone();
        let reasoning = self.reasoning.clone().filter(|_| ask);
        Box::pin(
            self.cache
                .stream_chat(input, cancel)
                .map(move |event| match event? {
                    ProviderEvent::Usage(usage) => {
                        billed.lock().unwrap().push(Billed {
                            prompt: usage["promptTokens"].as_u64().unwrap_or(0),
                            cached: usage["cachedPromptTokens"].as_u64().unwrap_or(0),
                        });
                        Ok(ProviderEvent::Usage(usage))
                    }
                    ProviderEvent::Completed { .. } if ask => Ok(with_reasoning(
                        ProviderEvent::Completed {
                            content: String::new(),
                            finish_reason: "tool_calls".into(),
                            tool_calls: vec![agentkit_core::ToolCall {
                                id: call_id.clone(),
                                name: "read_file".into(),
                                arguments_json: "{\"path\":\"a.txt\"}".into(),
                            }],
                        },
                        reasoning.as_deref(),
                    )),
                    ProviderEvent::Completed { .. } => Ok(ProviderEvent::Completed {
                        content: "done".into(),
                        finish_reason: "stop".into(),
                        tool_calls: vec![],
                    }),
                    other => Ok(other),
                }),
        )
    }
}

/// The completion as the `run.message.completed` event a reasoning model
/// streams, which is where the run loop takes `reasoningContent` from.
fn with_reasoning(event: ProviderEvent, reasoning: Option<&str>) -> ProviderEvent {
    let (
        Some(reasoning),
        ProviderEvent::Completed {
            content,
            tool_calls,
            finish_reason,
        },
    ) = (reasoning, &event)
    else {
        return event;
    };
    ProviderEvent::Event {
        kind: "run.message.completed".into(),
        data: json!({
            "content": content,
            "toolCallCount": tool_calls.len(),
            "toolCalls": tool_calls,
            "finishReason": finish_reason,
            "reasoningContent": reasoning,
        }),
    }
}

/// Each call returns about 5 KiB, numbered so a read-back can be recognised.
struct ReadFile {
    definition: ToolDefinition,
    calls: AtomicUsize,
    /// A handle of another output the result text quotes at its end.
    quote: Option<String>,
}

/// An output store that holds nothing: every write is refused.
struct Refusing(Arc<InMemoryOutputStore>);

#[async_trait]
impl OutputStore for Refusing {
    async fn put(&self, _: OutputMeta, _: Vec<u8>) -> Result<OutputHandle, OutputError> {
        Err(OutputError::Storage("refused".into()))
    }
    async fn info(&self, handle: &OutputHandle) -> Result<OutputInfo, OutputError> {
        self.0.info(handle).await
    }
    async fn read(
        &self,
        handle: &OutputHandle,
        range: ByteOrLineRange,
    ) -> Result<OutputSlice, OutputError> {
        self.0.read(handle, range).await
    }
    async fn search(
        &self,
        handle: &OutputHandle,
        pattern: &str,
        max_matches: u32,
    ) -> Result<Vec<Match>, OutputError> {
        self.0.search(handle, pattern, max_matches).await
    }
    async fn purge_session(&self, session: &str) -> Result<PurgeReport, OutputError> {
        self.0.purge_session(session).await
    }
}

#[derive(Default)]
struct Setup {
    /// The tool's results quote a handle that belongs to another call.
    quote_foreign_handle: bool,
    /// The output store refuses every write.
    refuse_writes: bool,
    /// Tool rounds carry reasoning, and the session's frozen model profile
    /// sends it back.
    reasoning: bool,
}

#[async_trait]
impl Tool for ReadFile {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let quote = self
            .quote
            .as_ref()
            .map_or(String::new(), |handle| format!("see handle {handle}\n"));
        let body = format!(
            "RESULT-{n}\n{quote}{}",
            "the quick brown fox jumps over the lazy dog\n".repeat(110)
        );
        Ok(ToolResult {
            ok: true,
            data: Some(json!({"content": body})),
            sources: vec![],
            warnings: vec![],
            truncated: false,
            limits: context.limits,
            model_data: None,
            summary: None,
            status: None,
            model_content: None,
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

struct Session {
    store: SqliteStore,
    host: AgentHost,
    service: AgentSessionService<SqliteStore>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    billed: Arc<Mutex<Vec<Billed>>>,
    outputs: Arc<InMemoryOutputStore>,
    /// Tool rounds the next turns ask for.
    rounds: Arc<AtomicUsize>,
}

async fn session(context: Value) -> Session {
    session_with(context, Setup::default()).await
}

async fn session_with(context: Value, setup: Setup) -> Session {
    let requests = Arc::new(Mutex::new(vec![]));
    let billed = Arc::new(Mutex::new(vec![]));
    let rounds = Arc::new(AtomicUsize::new(1));
    let outputs = Arc::new(InMemoryOutputStore::new(ManualClock::new(
        1_760_000_000_000,
    )));
    // A real output of this session, made by some other call: the thing a
    // careless result could quote.
    let foreign = if setup.quote_foreign_handle {
        let meta = OutputMeta {
            session: "s1".into(),
            task: "other-task".into(),
            call_id: "other-call".into(),
            tool: "other_tool".into(),
            mime: "text/plain".into(),
            exit_code: None,
        };
        Some(
            outputs
                .put(meta, b"FOREIGN OUTPUT".to_vec())
                .await
                .unwrap()
                .to_string(),
        )
    } else {
        None
    };
    let store_port: Arc<dyn OutputStore> = if setup.refuse_writes {
        Arc::new(Refusing(outputs.clone()))
    } else {
        outputs.clone()
    };
    let tool: Arc<dyn Tool> = Arc::new(ReadFile {
        definition: serde_json::from_value(json!({
            "name": "read_file", "version": "1", "effect": "read",
            "capability": "fs.read", "description": "read",
            "inputSchema": {"type": "object"},
        }))
        .unwrap(),
        calls: AtomicUsize::new(0),
        quote: foreign,
    });
    let provider = ToolHeavy {
        cache: CacheSimulatingProvider::new(
            Arc::new(Counter(AtomicU64::new(0))),
            3_600_000,
            1,
            |_| "session".into(),
        ),
        requests: requests.clone(),
        billed: billed.clone(),
        rounds: rounds.clone(),
        reasoning: setup
            .reasoning
            .then(|| format!("THINK {}", "r".repeat(400))),
    };
    let executor: Arc<dyn TaskExecutor<SqliteStore>> = Arc::new(
        AgentExecutor::new(Arc::new(provider), Arc::new(ToolRegistry::new())).with_options(
            AgentExecutorOptions {
                auto_compaction: true,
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
        context: Some(context),
        skills: None,
        turn_kind: None,
        execution_mode: None,
        metadata: None,
    };
    if setup.reasoning {
        // The frozen profile is host-owned metadata only the host path seeds.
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
        billed,
        outputs,
        rounds,
    }
}

impl Session {
    async fn turn(&self, text: String) -> String {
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
        self.host.run_once().await.unwrap();
        let task = self.store.get_task(&turn_id).await.unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Completed, "turn {turn_id}");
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
}

fn is_prefix(old: &[ChatMessage], new: &[ChatMessage]) -> bool {
    new.len() >= old.len() && old.iter().zip(new).all(|(a, b)| a == b)
}

#[tokio::test]
async fn sixty_tool_heavy_turns_break_the_cache_only_at_mask_points() {
    let s = session(json!({"windowTokens":40000,"reserveTokens":4000})).await;
    let mut breaks_per_turn = vec![];
    for turn in 0..TURNS {
        let id = s.turn(format!("question {turn}")).await;
        breaks_per_turn.push(s.cache_breaks(&id).await);
    }
    // One tool round and one answer per turn.
    let requests = s.requests.lock().unwrap().clone();
    let billed = s.billed.lock().unwrap().clone();
    assert_eq!(requests.len(), TURNS * 2);
    assert_eq!(billed.len(), TURNS * 2);

    // Only mask or compact breaks, and few of them: the point of batching.
    let broke: Vec<usize> = (0..TURNS)
        .filter(|turn| !breaks_per_turn[*turn].is_empty())
        .collect();
    assert!(
        !broke.is_empty(),
        "60 tool-heavy turns must fill 40k tokens"
    );
    assert!(broke.len() <= 12, "masking is rare, got {broke:?}");
    for data in breaks_per_turn.iter().flatten() {
        let reason = data["reason"].as_str().unwrap();
        assert!(matches!(reason, "mask" | "compact"), "unexpected {data}");
        assert!(data["tokens_after"].as_u64() < data["tokens_before"].as_u64());
    }

    // Every turn that did not break extends the previous turn's last request
    // byte for byte (a batch may run between a turn's two requests), and the
    // simulated provider cache confirms it.
    for turn in 1..TURNS {
        if broke.contains(&turn) {
            continue;
        }
        let (old, new) = (&requests[turn * 2 - 1], &requests[turn * 2]);
        assert!(
            is_prefix(&old.messages, &new.messages),
            "turn {turn} changed the prefix without a cache_break event"
        );
        let (before, now) = (billed[turn * 2 - 1], billed[turn * 2]);
        assert!(
            now.cached + 16 >= before.prompt,
            "turn {turn} read {} cached tokens of a {} token prefix",
            now.cached,
            before.prompt
        );
    }

    // Each batch left one durable record, and nothing was compacted.
    let masks = s.store.list_context_masks("s1").await.unwrap();
    assert_eq!(masks.len(), broke.len());
    assert!(
        s.store
            .list_context_summaries("s1")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        breaks_per_turn
            .iter()
            .flatten()
            .all(|d| d["reason"] == "mask")
    );
}

#[tokio::test]
async fn masked_results_stay_readable_through_their_handle() {
    let s = session(json!({"windowTokens":40000,"reserveTokens":4000})).await;
    for turn in 0..TURNS {
        s.turn(format!("question {turn}")).await;
    }
    let requests = s.requests.lock().unwrap().clone();
    let last = requests.last().unwrap();
    let masked: Vec<&ChatMessage> = last
        .messages
        .iter()
        .filter(|message| {
            message.role == "tool"
                && message
                    .content
                    .as_str()
                    .is_some_and(|text| text.starts_with("[result masked to save context · "))
        })
        .collect();
    assert!(masked.len() >= 10, "got {} masked results", masked.len());
    // The newest three turns (one tool result each) are specifically intact.
    let results: Vec<&ChatMessage> = last.messages.iter().filter(|m| m.role == "tool").collect();
    for newest in &results[results.len() - 3..] {
        let text = newest.content.to_string();
        assert!(!text.contains("result masked to save context"), "{text}");
        assert!(text.contains("RESULT-"), "{text}");
    }
    for message in masked {
        let body = message.content.as_str().unwrap();
        let handle = body
            .split("handle ")
            .nth(1)
            .and_then(|rest| rest.strip_suffix(']'))
            .expect("the body names its handle");
        let bytes: u64 = body
            .split(" · ")
            .nth(1)
            .and_then(|part| part.strip_suffix(" bytes"))
            .and_then(|count| count.parse().ok())
            .expect("the body names its size");
        let handle = OutputHandle::parse(handle).unwrap();
        let info = s.outputs.info(&handle).await.unwrap();
        assert_eq!(info.byte_len, bytes);
        assert_eq!(info.meta.session, "s1");
        assert_eq!(info.meta.tool, "read_file");
        let slice = s
            .outputs
            .read(
                &handle,
                ByteOrLineRange::Lines {
                    start_line: 1,
                    max_lines: 5,
                },
            )
            .await
            .unwrap();
        assert!(slice.text.contains("RESULT-"), "{}", slice.text);
        assert_eq!(slice.total_bytes, bytes);
    }
}

#[tokio::test]
async fn a_result_quoting_another_calls_handle_gets_its_own_output() {
    let s = session_with(
        json!({"windowTokens":40000,"reserveTokens":4000}),
        Setup {
            quote_foreign_handle: true,
            ..Setup::default()
        },
    )
    .await;
    for turn in 0..TURNS {
        s.turn(format!("question {turn}")).await;
    }
    let quoted = s
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .messages
        .iter()
        .filter_map(|m| {
            m.content
                .as_str()?
                .split("see handle ")
                .nth(1)
                .map(str::to_owned)
        })
        .find_map(|rest| OutputHandle::parse(rest.get(..36)?).ok())
        .expect("the tool result quotes a handle");
    let foreign = s.outputs.info(&quoted).await.unwrap();
    assert_eq!(foreign.meta.call_id, "other-call");
    let masks = s.store.list_context_masks("s1").await.unwrap();
    assert!(!masks.is_empty());
    for mask in masks
        .iter()
        .flat_map(|record| record["masks"].as_array().unwrap())
    {
        let handle = OutputHandle::parse(mask["handle"].as_str().unwrap()).unwrap();
        assert_ne!(handle, foreign.handle, "a quoted handle must not be reused");
        let info = s.outputs.info(&handle).await.unwrap();
        assert_eq!(info.meta.call_id, "call");
        assert_eq!(info.byte_len, mask["bytes"].as_u64().unwrap());
    }
}

#[tokio::test]
async fn when_the_store_refuses_every_write_the_run_compacts_instead() {
    let s = session_with(
        json!({"windowTokens":40000,"reserveTokens":4000}),
        Setup {
            refuse_writes: true,
            ..Setup::default()
        },
    )
    .await;
    let mut reasons = vec![];
    for turn in 0..TURNS {
        let id = s.turn(format!("question {turn}")).await;
        reasons.extend(
            s.cache_breaks(&id)
                .await
                .into_iter()
                .map(|data| data["reason"].as_str().unwrap().to_owned()),
        );
    }
    assert!(s.store.list_context_masks("s1").await.unwrap().is_empty());
    assert!(
        !s.store
            .list_context_summaries("s1")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(reasons.contains(&"compact".to_owned()), "{reasons:?}");
    assert!(!reasons.contains(&"mask".to_owned()), "{reasons:?}");
}

#[tokio::test]
async fn a_record_that_no_longer_matches_is_reported_not_applied() {
    let s = session(json!({"windowTokens":40000,"reserveTokens":4000})).await;
    s.turn("question 0".into()).await;
    s.store
        .save_context_mask(json!({
            "maskId":"stale","sessionId":"s1","coveredCallIds":["call"],
            "masks":[{"messageId":"gone","callId":"call","handle":"out_0123456789abcdef0123456789abcdef","bytes":9}],
            "images":[],"sourceHash":"not-the-hash","tokensBefore":2,"tokensAfter":1,
            "createdAt":"2026-11-15T00:00:00.000Z"
        }))
        .await
        .unwrap();
    let id = s.turn("question 1".into()).await;
    let breaks = s.cache_breaks(&id).await;
    assert_eq!(breaks.len(), 1, "{breaks:?}");
    assert_eq!(breaks[0]["reason"], "mask_invalidated");
    let warned = s
        .store
        .events_after_number(&id, None, 1000)
        .await
        .unwrap()
        .into_iter()
        .any(|event| {
            event.event["type"] == "run.warning"
                && event.event["data"]["code"] == "mask_invalidated"
        });
    assert!(warned);
    // Nothing was half-applied: the request still carries the full results.
    let requests = s.requests.lock().unwrap().clone();
    let last = requests.last().unwrap();
    assert!(last.messages.iter().all(|m| {
        !m.content
            .to_string()
            .contains("result masked to save context")
    }));
}

#[tokio::test]
async fn the_legacy_elision_opt_out_turns_masking_off() {
    let s =
        session(json!({"windowTokens":40000,"reserveTokens":4000,"toolResultElision":false})).await;
    for turn in 0..TURNS {
        s.turn(format!("question {turn}")).await;
    }
    assert!(s.store.list_context_masks("s1").await.unwrap().is_empty());
}

/// Tool rounds of the long turn: one request each plus the answer stays
/// inside the chat's request limit of 24.
const LONG_ROUNDS: usize = 22;

fn is_masked_result(message: &ChatMessage) -> bool {
    message.role == "tool"
        && message
            .content
            .as_str()
            .is_some_and(|text| text.starts_with("[result masked to save context · "))
}

impl Session {
    /// One autonomous turn of `LONG_ROUNDS` tool rounds, then a short turn,
    /// whose assembly is where a batch may run: both turns are inside the
    /// last three, so only the token tail can make a result maskable.
    async fn long_then_short(&self) -> (String, String) {
        self.rounds.store(LONG_ROUNDS, Ordering::SeqCst);
        let long = self.turn("work through the build".into()).await;
        self.rounds.store(1, Ordering::SeqCst);
        (long, self.turn("next".into()).await)
    }

    fn request(&self, at: usize) -> ChatRequest {
        self.requests.lock().unwrap()[at].clone()
    }
}

#[tokio::test]
async fn one_long_turn_is_masked_outside_the_recent_tail() {
    let s = session(json!({"windowTokens":37000,"reserveTokens":4000})).await;
    let (_, short) = s.long_then_short().await;
    let masks = s.store.list_context_masks("s1").await.unwrap();
    assert_eq!(masks.len(), 1, "one batch over the long turn");
    let breaks = s.cache_breaks(&short).await;
    assert_eq!(breaks.len(), 1, "{breaks:?}");
    assert_eq!(breaks[0]["reason"], "mask");
    assert!(
        breaks[0]["tokens_after"].as_u64() <= breaks[0]["tokens_before"].as_u64(),
        "{breaks:?}"
    );
    // The short turn's first request: the long turn's oldest results are
    // masked, its newest ones (the default 20_000-token tail) and its last
    // batch are whole, and every call still has its result.
    let view = s.request(LONG_ROUNDS + 1).messages;
    let results: Vec<&ChatMessage> = view.iter().filter(|m| m.role == "tool").collect();
    assert_eq!(results.len(), LONG_ROUNDS);
    let masked = results.iter().filter(|m| is_masked_result(m)).count();
    assert!(masked > 0 && masked < LONG_ROUNDS / 2, "masked {masked}");
    assert!(results[..masked].iter().all(|m| is_masked_result(m)));
    assert!(results[masked..].iter().all(|m| !is_masked_result(m)));
    for call in view.iter().flat_map(|m| m.tool_calls.iter()) {
        assert!(
            results
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some(&call.id)),
            "call {} lost its result",
            call.id
        );
    }
    assert!(
        s.store
            .list_context_summaries("s1")
            .await
            .unwrap()
            .is_empty()
    );
    // Re-assembly re-applies the stored batch: the next turn extends the
    // previous request byte for byte and runs no second batch.
    let sent = s.requests.lock().unwrap().len();
    let last_of_short = s.request(sent - 1);
    let third = s.turn("again".into()).await;
    assert!(s.cache_breaks(&third).await.is_empty());
    assert_eq!(s.store.list_context_masks("s1").await.unwrap().len(), 1);
    let first_of_third = s.request(LONG_ROUNDS + 3);
    assert!(is_prefix(&last_of_short.messages, &first_of_third.messages));
}

#[tokio::test]
async fn one_long_turn_under_the_trigger_is_not_masked() {
    let s = session(json!({"windowTokens":200000,"reserveTokens":4000})).await;
    let (_, short) = s.long_then_short().await;
    assert!(s.cache_breaks(&short).await.is_empty());
    assert!(s.store.list_context_masks("s1").await.unwrap().is_empty());
    let (long_last, short_first) = (s.request(LONG_ROUNDS), s.request(LONG_ROUNDS + 1));
    assert!(is_prefix(&long_last.messages, &short_first.messages));
    assert!(!short_first.messages.iter().any(is_masked_result));
}

fn has_reasoning(message: &ChatMessage) -> bool {
    message
        .metadata
        .as_ref()
        .is_some_and(|metadata| metadata.contains_key(agentkit_core::REASONING_METADATA_KEY))
}

#[tokio::test]
async fn a_send_back_profile_drops_old_reasoning_in_the_same_batch() {
    let setup = Setup {
        reasoning: true,
        ..Setup::default()
    };
    let s = session_with(json!({"windowTokens":37000,"reserveTokens":4000}), setup).await;
    let (long, short) = s.long_then_short().await;
    let masks = s.store.list_context_masks("s1").await.unwrap();
    assert_eq!(masks.len(), 1, "one batch over the long turn");
    let dropped = masks[0]["reasoning"].as_array().map_or(0, Vec::len);
    // The batch runs inside the long turn once its requests pass the trigger,
    // or at the short turn's assembly: one break either way.
    let mut breaks = s.cache_breaks(&long).await;
    breaks.extend(s.cache_breaks(&short).await);
    assert_eq!(breaks.len(), 1, "{breaks:?}");
    assert_eq!(breaks[0]["reason"], "mask");
    assert_eq!(breaks[0]["reasoning_dropped"], dropped);
    // The short turn's first request: the oldest calls lost their reasoning,
    // the newest ones and the last batch kept it.
    let view = s.request(LONG_ROUNDS + 1).messages;
    let calls: Vec<&ChatMessage> = view
        .iter()
        .filter(|m| m.role == "assistant" && !m.tool_calls.is_empty())
        .collect();
    assert_eq!(calls.len(), LONG_ROUNDS);
    assert!(dropped > 0 && dropped < LONG_ROUNDS, "dropped {dropped}");
    assert!(calls[..dropped].iter().all(|m| !has_reasoning(m)));
    assert!(calls[dropped..].iter().all(|m| has_reasoning(m)));
    // Reasoning went first, so fewer results were masked than without it.
    let masked = view.iter().filter(|m| is_masked_result(m)).count();
    assert!(masked <= dropped, "masked {masked}, dropped {dropped}");
    // Re-assembly re-applies the stored batch: no second batch, and the next
    // turn extends the previous request byte for byte.
    let sent = s.requests.lock().unwrap().len();
    let last_of_short = s.request(sent - 1);
    let third = s.turn("again".into()).await;
    assert!(s.cache_breaks(&third).await.is_empty());
    assert_eq!(s.store.list_context_masks("s1").await.unwrap().len(), 1);
    assert!(is_prefix(
        &last_of_short.messages,
        &s.request(LONG_ROUNDS + 3).messages
    ));
}
