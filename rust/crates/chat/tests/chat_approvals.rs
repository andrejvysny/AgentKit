//! Approvals in a plain chat (no session descriptor), answered the way a host
//! answers them: `answer_human_request` as the owner. An approved call runs
//! once on resume, a denial reaches the model as a denial, a changed call is
//! refused on the record, and none of them reads as `tool_result_missing`.

use agentkit_chat::*;
use agentkit_core::{
    ChatMessage, ChatProvider, ChatRequest, CoreError, ProviderEvent, ProviderStream, Tool,
    ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use agentkit_engine::{SystemRuntime, TaskExecutor, VerificationHook, VerificationReport};
use agentkit_governance::{
    ApprovalAsk, GovernanceResult, ToolGuard, ToolGuardContext, ToolGuardVerdict, args_sha256,
};
use agentkit_sessions::*;
use agentkit_store::{
    AgentInputKind, AgentInputQuery, AgentInputRecord, AgentInputStatus, CreateAgentInput,
    SqliteStore, TaskStatus,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

const CHAT: &str = "chat";
const TURN: &str = "t1";

/// What the model does for a request after the first.
#[derive(Clone, Copy)]
enum Step {
    /// A text reply ending `stop`; `""` is an empty reply.
    Reply(&'static str),
    /// One call to this tool.
    Call(&'static str),
    /// An empty reply cut at the output limit (`length`).
    Cut,
}

/// Calls `forget` once, then answers request n + 1 with `script[n - 1]`,
/// and with "done" once the script runs out.
struct Scripted {
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    script: Vec<Step>,
}

#[async_trait]
impl ChatProvider for Scripted {
    fn id(&self) -> &str {
        "test"
    }
    fn stream_chat(&self, input: ChatRequest, _: CancellationToken) -> ProviderStream {
        let index = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(input);
            requests.len() - 1
        };
        let step = match index {
            0 => Step::Call("forget"),
            _ => self
                .script
                .get(index - 1)
                .copied()
                .unwrap_or(Step::Reply("done")),
        };
        let (content, calls) = match step {
            Step::Reply(text) => (text, vec![]),
            Step::Cut => ("", vec![]),
            Step::Call(name) => (
                "",
                vec![agentkit_core::ToolCall {
                    id: format!("call-{}", index + 1),
                    name: name.into(),
                    arguments_json: "{\"id\":\"m1\"}".into(),
                }],
            ),
        };
        Box::pin(futures::stream::iter(vec![Ok(ProviderEvent::Completed {
            content: content.into(),
            finish_reason: match step {
                Step::Cut => "length",
                _ if calls.is_empty() => "stop",
                _ => "tool_calls",
            }
            .into(),
            tool_calls: calls,
        })]))
    }
}

/// Passes every turn and records the tool-call count it was shown.
struct Verify {
    seen: Mutex<Vec<usize>>,
}

#[async_trait]
impl VerificationHook<SqliteStore> for Verify {
    async fn verify(
        &self,
        _: ExecutionContext,
    ) -> agentkit_engine::EngineResult<VerificationReport, agentkit_store::StoreError> {
        panic!("typed pass verifier expected")
    }
    async fn verify_pass(
        &self,
        input: VerificationInput,
    ) -> agentkit_engine::EngineResult<VerificationReport, agentkit_store::StoreError> {
        self.seen.lock().unwrap().push(input.tool_call_count);
        Ok(VerificationReport {
            status: "pass".into(),
            deficiencies: vec![],
        })
    }
}

struct Forget {
    definition: ToolDefinition,
    hits: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for Forget {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult {
            ok: true,
            data: Some(json!({"forgotten": "m1"})),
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

/// Every `forget` call needs the owner.
struct AskGuard;

#[async_trait]
impl ToolGuard for AskGuard {
    async fn can_execute(&self, context: &ToolGuardContext) -> GovernanceResult<ToolGuardVerdict> {
        if context.tool.name != "forget" {
            return Ok(ToolGuardVerdict::Allowed);
        }
        Ok(ToolGuardVerdict::AwaitingHuman(ApprovalAsk {
            reason: "approval_required: forget".into(),
            preview: None,
            requested_mode: None,
            uncertainty_generation: None,
        }))
    }
}

struct Fixture {
    store: SqliteStore,
    host: AgentHost,
    hits: Arc<AtomicUsize>,
    /// Runs of `echo`, which needs no approval.
    echo_hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
}

/// Counts its runs in `hits`; `forget` needs the owner, `echo` does not.
fn counting_tool(name: &str, hits: &Arc<AtomicUsize>) -> Arc<Forget> {
    let definition: ToolDefinition = serde_json::from_value(json!({
        "name": name, "version": "1", "effect": "write",
        "capability": "memory.write", "description": "forget a memory",
        "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}},
    }))
    .unwrap();
    Arc::new(Forget {
        definition,
        hits: hits.clone(),
    })
}

async fn parked() -> Fixture {
    parked_with(vec![], None).await
}

async fn parked_with(
    script: Vec<Step>,
    verification: Option<Arc<dyn VerificationHook<SqliteStore>>>,
) -> Fixture {
    let store = SqliteStore::memory(64).unwrap();
    store.create_chat(CHAT, None, json!({}), 0).await.unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let echo_hits = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(vec![]));
    let mut tools = ToolRegistry::new();
    tools.register(counting_tool("forget", &hits)).unwrap();
    tools.register(counting_tool("echo", &echo_hits)).unwrap();
    let executor: Arc<dyn TaskExecutor<SqliteStore>> = Arc::new(
        AgentExecutor::new(
            Arc::new(Scripted {
                requests: requests.clone(),
                script,
            }),
            Arc::new(tools),
        )
        .with_options(AgentExecutorOptions {
            tool_guards: vec![Arc::new(AskGuard)],
            verification,
            ..Default::default()
        }),
    );
    let host = AgentHost::new(
        store.clone(),
        HashMap::from([(CHAT_TURN_TASK_KIND.to_owned(), executor)]),
        Arc::new(SystemRuntime),
        HostOptions::default(),
    )
    .unwrap();
    host.submit_chat(SubmitChat {
        task_id: TURN.into(),
        chat_id: CHAT.into(),
        model: "model".into(),
        content: json!("forget m1"),
        parent_message_id: None,
    })
    .await
    .unwrap();
    host.run_once().await.unwrap();
    let fixture = Fixture {
        store,
        host,
        hits,
        echo_hits,
        requests,
    };
    assert_eq!(fixture.status().await, TaskStatus::WaitingApproval);
    assert_eq!(fixture.hits.load(Ordering::SeqCst), 0, "parked, not run");
    fixture
}

impl Fixture {
    async fn status(&self) -> TaskStatus {
        self.store.get_task(TURN).await.unwrap().unwrap().status
    }

    async fn pending(&self) -> Vec<AgentInputRecord> {
        self.store
            .list_inputs(AgentInputQuery {
                session_id: CHAT.into(),
                kinds: Some(vec![AgentInputKind::HumanRequest]),
                statuses: Some(vec![AgentInputStatus::Pending]),
                target_task_id: Some(TURN.into()),
            })
            .await
            .unwrap()
    }

    /// The owner's answer, through the same store transaction a host uses.
    async fn answer(&self, request_id: &str, decision: &str) {
        let response = json!({ "decision": decision });
        let outcome = self
            .store
            .answer_human_request(AnswerHumanRequest {
                request_id: request_id.into(),
                answer_id: format!("ans:{request_id}"),
                response_hash: args_sha256(&response),
                response,
                now: now_ms(),
                message_id: format!("msg:{request_id}"),
                plan_tool_names: vec![],
                policy_denial: None,
                granted_mode: None,
                actor: AnswerActor::Owner,
            })
            .await
            .unwrap();
        assert!(outcome.enqueue.is_some(), "the answer requeues the turn");
    }

    async fn resume(&self) {
        self.host.run_once().await.unwrap();
        assert_eq!(self.status().await, TaskStatus::Completed);
    }

    /// The `call-1` result the model received on resume.
    fn result_seen_by_model(&self) -> Value {
        let requests = self.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "one request before the park, one after");
        let tools: Vec<&ChatMessage> = requests[1]
            .messages
            .iter()
            .filter(|message| {
                message.role == "tool" && message.tool_call_id.as_deref() == Some("call-1")
            })
            .collect();
        assert_eq!(tools.len(), 1, "exactly one result for the call: {tools:?}");
        assert!(!tools[0].is_synthetic_missing(), "{:?}", tools[0].content);
        match &tools[0].content {
            Value::String(text) => serde_json::from_str(text).unwrap(),
            value => value.clone(),
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn error_code(result: &Value) -> Option<&str> {
    result["data"]["errorCode"].as_str()
}

#[tokio::test]
async fn an_approved_call_in_a_plain_chat_runs_once_on_resume() {
    let f = parked().await;
    let request = f.pending().await.into_iter().next().expect("one ask");
    assert_eq!(request.content["kind"], "approval");
    f.answer(&request.input_id, "approve").await;
    f.resume().await;
    assert_eq!(f.hits.load(Ordering::SeqCst), 1, "the approved call ran");
    let result = f.result_seen_by_model();
    assert_eq!(error_code(&result), None, "{result}");
    assert!(result.to_string().contains("forgotten"), "{result}");
}

#[tokio::test]
async fn a_denied_call_in_a_plain_chat_reaches_the_model_as_a_denial() {
    let f = parked().await;
    let request = f.pending().await.into_iter().next().expect("one ask");
    f.answer(&request.input_id, "deny").await;
    f.resume().await;
    assert_eq!(f.hits.load(Ordering::SeqCst), 0, "a denied call never runs");
    let result = f.result_seen_by_model();
    assert_eq!(error_code(&result), Some("approval_denied"), "{result}");
}

/// The call's terminal tool events in the run's durable log, as
/// `(kind, errorCode)`.
async fn tool_outcomes(f: &Fixture) -> Vec<(String, Option<String>)> {
    f.store
        .events(TURN, None, 10_000)
        .await
        .unwrap()
        .iter()
        .filter(|event| {
            let kind = event.event["type"].as_str().unwrap_or_default();
            (kind == "run.tool.succeeded" || kind == "run.tool.failed")
                && event.event["data"]["toolCallId"] == "call-1"
        })
        .map(|event| {
            (
                event.event["type"].as_str().unwrap_or_default().to_owned(),
                event.event["data"]["errorCode"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

/// H1.1c: a host renders tool results from the durable run events. A denial
/// is written as a tool record by the answer, so without an event the call
/// showed no result at all.
#[tokio::test]
async fn a_denied_call_has_one_failed_tool_event() {
    let f = parked().await;
    let request = f.pending().await.into_iter().next().expect("one ask");
    f.answer(&request.input_id, "deny").await;
    f.resume().await;
    assert_eq!(
        tool_outcomes(&f).await,
        vec![(
            "run.tool.failed".to_owned(),
            Some("approval_denied".to_owned())
        )]
    );
}

#[tokio::test]
async fn an_approved_call_has_one_succeeded_tool_event() {
    let f = parked().await;
    let request = f.pending().await.into_iter().next().expect("one ask");
    f.answer(&request.input_id, "approve").await;
    f.resume().await;
    assert_eq!(
        tool_outcomes(&f).await,
        vec![("run.tool.succeeded".to_owned(), None)]
    );
}

#[tokio::test]
async fn an_approval_for_other_arguments_never_runs_the_call() {
    let f = parked().await;
    // A second ask for the same call that approves DIFFERENT arguments.
    let changed = json!({"id": "m2"});
    f.store
        .create_input(
            CreateAgentInput {
                input_id: "hreq-mismatch".into(),
                session_id: CHAT.into(),
                kind: AgentInputKind::HumanRequest,
                content: json!({
                    "kind": "approval",
                    "toolName": "forget",
                    "argsSha256": args_sha256(&changed),
                    "prompt": "forget the other memory?",
                }),
                content_hash: args_sha256(&changed),
                target_task_id: Some(TURN.into()),
                on_settled: None,
                attempt_id: Some("attempt-1".into()),
                tool_call_id: Some("call-1".into()),
                expires_at: None,
            },
            now_ms(),
        )
        .await
        .unwrap();
    f.answer("hreq-mismatch", "approve").await;
    f.resume().await;
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        0,
        "a changed call never runs"
    );
    let result = f.result_seen_by_model();
    assert_eq!(error_code(&result), Some("approval_mismatch"), "{result}");
}

impl Fixture {
    async fn warnings(&self, code: &str) -> Vec<Value> {
        self.store
            .events(TURN, None, 10_000)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event["type"] == "run.warning")
            .map(|event| event.event["data"].clone())
            .filter(|data| data["code"] == code)
            .collect()
    }

    /// Every tool result any request carried, as text.
    fn tool_results_seen(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .flat_map(|request| request.messages.iter())
            .filter(|message| message.role == "tool")
            .map(|message| message.content.to_string())
            .collect()
    }

    async fn approve_and_resume(&self) {
        let request = self.pending().await.into_iter().next().expect("one ask");
        self.answer(&request.input_id, "approve").await;
        self.resume().await;
    }
}

/// The approved call came from the parked attempt; the resumed attempt's
/// reply is empty. The turn used a tool, so it is nudged with its tools, and
/// the approved call is never dispatched again.
#[tokio::test]
async fn an_empty_reply_after_a_resumed_call_is_nudged_with_tools() {
    let f = parked_with(vec![Step::Reply("")], None).await;
    f.approve_and_resume().await;
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        1,
        "the approved call ran once"
    );
    let boundaries = f.warnings("retry_pass").await;
    assert_eq!(boundaries.len(), 1, "{boundaries:?}");
    assert_eq!(boundaries[0]["reason"], "empty_after_tools");
    assert!(f.warnings("tool_less_retry").await.is_empty());
    assert!(f.warnings("empty_response").await.is_empty());
    assert_eq!(
        tool_outcomes(&f).await,
        vec![("run.tool.succeeded".to_owned(), None)]
    );
    let results = f.tool_results_seen();
    assert!(
        results
            .iter()
            .all(|result| !result.contains("not registered")),
        "{results:?}"
    );
    let requests = f.requests.lock().unwrap();
    assert_eq!(requests.len(), 3, "park, resumed reply, nudge");
    assert!(!requests[2].tools.is_empty(), "the nudge keeps its tools");
    // The nudge shows the approved call's real result, once: not the
    // stand-in the resumed history was seeded with.
    let results: Vec<&ChatMessage> = requests[2]
        .messages
        .iter()
        .filter(|message| {
            message.role == "tool" && message.tool_call_id.as_deref() == Some("call-1")
        })
        .collect();
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(
        !results[0].is_synthetic_missing(),
        "{:?}",
        results[0].content
    );
}

/// The resumed reply is cut at the output limit: the rescue pass shows the
/// approved call's real result once, directly after the call.
#[tokio::test]
async fn a_rescue_after_a_resumed_call_shows_its_real_result_once() {
    let f = parked_with(vec![Step::Cut], None).await;
    f.approve_and_resume().await;
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);
    let boundaries = f.warnings("retry_pass").await;
    assert_eq!(boundaries.len(), 1, "{boundaries:?}");
    assert_eq!(boundaries[0]["reason"], "length_rescue");
    let requests = f.requests.lock().unwrap();
    assert_eq!(requests.len(), 3, "park, cut reply, rescue");
    let messages = &requests[2].messages;
    let results: Vec<usize> = (0..messages.len())
        .filter(|at| {
            messages[*at].role == "tool" && messages[*at].tool_call_id.as_deref() == Some("call-1")
        })
        .collect();
    assert_eq!(results.len(), 1, "{messages:?}");
    let result = &messages[results[0]];
    assert!(!result.is_synthetic_missing(), "{:?}", result.content);
    let call = &messages[results[0] - 1];
    assert_eq!(call.tool_calls[0].id, "call-1", "{messages:?}");
}

/// The nudge pass makes a call of its own and answers: the approved call
/// still ran exactly once.
#[tokio::test]
async fn a_resumed_call_runs_once_when_the_nudge_calls_another_tool() {
    let f = parked_with(vec![Step::Reply(""), Step::Call("echo")], None).await;
    f.approve_and_resume().await;
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        1,
        "the approved call ran once"
    );
    assert_eq!(f.echo_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        tool_outcomes(&f).await,
        vec![("run.tool.succeeded".to_owned(), None)]
    );
    assert_eq!(f.requests.lock().unwrap().len(), 4);
}

/// The turn's only call came from the resume: verification still judges a
/// turn that used tools.
#[tokio::test]
async fn verification_runs_for_a_turn_whose_only_call_was_resumed() {
    let verifier = Arc::new(Verify {
        seen: Mutex::new(vec![]),
    });
    let f = parked_with(vec![], Some(verifier.clone())).await;
    f.approve_and_resume().await;
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);
    assert_eq!(*verifier.seen.lock().unwrap(), [1]);
}

/// A denial is a result already in the history, not a resumed call: the
/// turn still counts it, so an empty reply after it is nudged with tools.
#[tokio::test]
async fn an_empty_reply_after_a_denied_call_is_nudged_with_tools() {
    let f = parked_with(vec![Step::Reply("")], None).await;
    let request = f.pending().await.into_iter().next().expect("one ask");
    f.answer(&request.input_id, "deny").await;
    f.resume().await;
    assert_eq!(f.hits.load(Ordering::SeqCst), 0, "a denied call never runs");
    let boundaries = f.warnings("retry_pass").await;
    assert_eq!(boundaries.len(), 1, "{boundaries:?}");
    assert_eq!(boundaries[0]["reason"], "empty_after_tools");
    assert!(f.warnings("tool_less_retry").await.is_empty());
}
