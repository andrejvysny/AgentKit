//! A reply cut at the output limit before it produced an answer or a tool
//! call gets one rescue pass with its tools, a nudge to act and a lowered
//! reasoning effort; a `stop` end and a turn without tools keep their older
//! handling.
use agentkit_chat::*;
use agentkit_core::{
    ChatProvider, ChatRequest, CoreError, ProviderEvent, ProviderStream, ReasoningEffort, Tool,
    ToolCall, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use agentkit_engine::{
    EngineResult, SubmitTask, SystemRuntime, TaskExecutor, VerificationHook, VerificationReport,
};
use agentkit_store::{MessageInput, SqliteStore, StoreError, TaskStatus};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

const NUDGE: &str = "Your last reply reached the output limit before it produced an answer or a tool call, so nothing from it was kept. Do not plan at length again. Take the next single concrete step now: make one tool call, or give the final answer if you already have it.";

#[derive(Clone)]
enum Reply {
    Call(&'static str),
    Text(&'static str, &'static str),
}
use Reply::{Call, Text};

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

/// Answers request n with reply n, then with a final answer.
struct Script {
    requests: Requests,
    replies: Vec<Reply>,
}
#[async_trait]
impl ChatProvider for Script {
    fn id(&self) -> &str {
        "test"
    }
    fn stream_chat(&self, input: ChatRequest, _: CancellationToken) -> ProviderStream {
        let mut requests = self.requests.lock().unwrap();
        let index = requests.len();
        requests.push(input);
        let event = match self
            .replies
            .get(index)
            .cloned()
            .unwrap_or(Text("done", "stop"))
        {
            Call(name) => ProviderEvent::Completed {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: format!("call{index}"),
                    name: name.into(),
                    arguments_json: "{}".into(),
                }],
                finish_reason: "tool_calls".into(),
            },
            Text(content, finish) => ProviderEvent::Completed {
                content: content.into(),
                tool_calls: vec![],
                finish_reason: finish.into(),
            },
        };
        Box::pin(futures::stream::iter([Ok(event)]))
    }
}

struct Echo(ToolDefinition);
#[async_trait]
impl Tool for Echo {
    fn definition(&self) -> &ToolDefinition {
        &self.0
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        Ok(ToolResult {
            ok: true,
            data: Some(json!({"ok": true})),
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

fn registry(with_tools: bool) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    if with_tools {
        let definition = serde_json::from_value(json!({"name":"echo","version":"1",
            "effect":"read","capability":"test","description":"d",
            "inputSchema":{"type":"object"}}))
        .unwrap();
        registry.register(Arc::new(Echo(definition))).unwrap();
    }
    registry
}

/// Reports one deficiency once, then a pass, so the turn runs one
/// correction pass after the rescue.
struct OneCorrection(Mutex<Vec<VerificationReport>>);
#[async_trait]
impl VerificationHook<SqliteStore> for OneCorrection {
    async fn verify(&self, _: ExecutionContext) -> EngineResult<VerificationReport, StoreError> {
        panic!("typed pass verifier expected")
    }
    async fn verify_pass(
        &self,
        _: VerificationInput,
    ) -> EngineResult<VerificationReport, StoreError> {
        Ok(self.0.lock().unwrap().remove(0))
    }
}

struct Turn {
    host: AgentHost,
    requests: Requests,
}
impl Turn {
    async fn new(replies: Vec<Reply>, options: AgentExecutorOptions, tools: bool) -> Self {
        let store = SqliteStore::memory(64).unwrap();
        store.create_chat("chat", None, json!({}), 0).await.unwrap();
        let requests = Requests::default();
        let provider = Script {
            requests: requests.clone(),
            replies,
        };
        let executor: Arc<dyn TaskExecutor<SqliteStore>> = Arc::new(
            AgentExecutor::new(Arc::new(provider), Arc::new(registry(tools))).with_options(options),
        );
        let host = AgentHost::new(
            store,
            HashMap::from([("chat.turn".into(), executor)]),
            Arc::new(SystemRuntime),
            HostOptions::default(),
        )
        .unwrap();
        Self { host, requests }
    }
    async fn run_with(replies: Vec<Reply>, options: AgentExecutorOptions, tools: bool) -> Self {
        let turn = Self::new(replies, options, tools).await;
        turn.host
            .submit_chat(SubmitChat {
                task_id: "run".into(),
                chat_id: "chat".into(),
                model: "model".into(),
                content: "original request".into(),
                parent_message_id: None,
            })
            .await
            .unwrap();
        turn.host.run_once().await.unwrap();
        turn
    }
    async fn run(replies: Vec<Reply>) -> Self {
        Self::run_with(replies, AgentExecutorOptions::default(), true).await
    }
    fn request(&self, index: usize) -> ChatRequest {
        self.requests.lock().unwrap()[index].clone()
    }
    fn requests(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
    async fn warnings(&self, code: &str) -> Vec<Value> {
        let events = self.host.store().events("run", None, 1000).await.unwrap();
        events
            .into_iter()
            .filter(|event| event.event["type"] == "run.warning")
            .map(|event| event.event["data"].clone())
            .filter(|data| data["code"] == code)
            .collect()
    }
    async fn reasons(&self) -> Vec<Value> {
        let boundaries = self.warnings("retry_pass").await;
        boundaries
            .into_iter()
            .map(|data| data["reason"].clone())
            .collect()
    }
    async fn failure_codes(&self) -> Vec<Value> {
        let events = self.host.store().events("run", None, 1000).await.unwrap();
        events
            .into_iter()
            .filter(|event| event.event["type"] == "run.failed")
            .map(|event| event.event["data"]["errorCode"].clone())
            .collect()
    }
    async fn admissions(&self) -> Vec<Value> {
        let events = self.host.store().events("run", None, 1000).await.unwrap();
        events
            .into_iter()
            .filter(|event| event.event["type"] == "run.context.admitted")
            .map(|event| event.event["data"].clone())
            .collect()
    }
    async fn status(&self) -> TaskStatus {
        let task = self.host.store().get_task("run").await.unwrap().unwrap();
        task.status
    }
    async fn answer(&self) -> String {
        let messages = self.host.store().messages("chat", false).await.unwrap();
        let anchor = messages.iter().find(|m| m.id == "run_assistant").unwrap();
        anchor.content.as_str().unwrap_or_default().to_owned()
    }
}

#[tokio::test]
async fn a_length_cut_without_calls_is_rescued_with_tools() {
    let turn = Turn::run(vec![
        Text("", "length"),
        Call("echo"),
        Text("answer", "stop"),
    ])
    .await;
    assert_eq!(turn.status().await, TaskStatus::Completed);
    assert_eq!(turn.requests(), 3);
    assert_eq!(turn.reasons().await, vec![json!("length_rescue")]);
    assert_eq!(turn.warnings("retry_pass").await[0]["pass"], 2);
    let rescue = turn.request(1);
    assert!(!rescue.tools.is_empty(), "the rescue keeps its tools");
    assert_eq!(rescue.messages.last().unwrap().role, "user");
    assert_eq!(rescue.messages.last().unwrap().content, NUDGE);
    assert_eq!(turn.answer().await, "answer");
    assert!(turn.warnings("empty_response").await.is_empty());
    assert!(turn.warnings("tool_less_retry").await.is_empty());
}

#[tokio::test]
async fn a_length_cut_after_tools_is_rescued_with_its_history() {
    let turn = Turn::run(vec![
        Call("echo"),
        Text("", "length"),
        Text("answer", "stop"),
    ])
    .await;
    assert_eq!(turn.status().await, TaskStatus::Completed);
    assert_eq!(turn.requests(), 3);
    assert_eq!(turn.reasons().await, vec![json!("length_rescue")]);
    let rescue = turn.request(2);
    assert!(!rescue.tools.is_empty());
    assert_eq!(rescue.messages.last().unwrap().content, NUDGE);
    let called = rescue.messages.iter().any(|message| {
        message.role == "assistant" && message.tool_calls.iter().any(|call| call.id == "call0")
    });
    assert!(called, "the rescue sees the earlier tool call");
    let answered = rescue
        .messages
        .iter()
        .any(|message| message.role == "tool" && message.tool_call_id.as_deref() == Some("call0"));
    assert!(answered, "the rescue sees the earlier tool result");
    assert_eq!(turn.answer().await, "answer");
    assert!(turn.warnings("empty_response").await.is_empty());
}

#[tokio::test]
async fn a_rescue_cut_again_settles_as_output_exhausted() {
    let turn = Turn::run(vec![Text("", "length"), Text("", "length")]).await;
    assert_eq!(turn.status().await, TaskStatus::Failed);
    assert_eq!(turn.requests(), 2, "exactly one rescue");
    assert_eq!(turn.reasons().await, vec![json!("length_rescue")]);
    assert!(turn.warnings("empty_response").await.is_empty());
    assert!(turn.warnings("tool_less_retry").await.is_empty());
    assert_eq!(turn.failure_codes().await, vec![json!("output_exhausted")]);
    let task = turn.host.store().get_task("run").await.unwrap().unwrap();
    assert!(
        task.error
            .as_deref()
            .is_some_and(|error| error.starts_with("output_exhausted: ")),
        "{:?}",
        task.error
    );
    assert_eq!(task.attempt_count, 1, "never replayed");
}

#[tokio::test]
async fn an_exhausted_rescue_keeps_the_turns_tool_work() {
    let turn = Turn::run(vec![Call("echo"), Text("", "length"), Text("", "length")]).await;
    assert_eq!(turn.status().await, TaskStatus::Failed);
    assert_eq!(turn.failure_codes().await, vec![json!("output_exhausted")]);
    let boundary = &turn.warnings("retry_pass").await[0];
    assert_eq!(boundary["reason"], "length_rescue");
    assert_eq!(boundary["keepsToolWork"], true);
    let messages = turn.host.store().messages("chat", false).await.unwrap();
    let results = messages
        .iter()
        .filter(|message| {
            message.role == "tool" && message.tool_call_id.as_deref() == Some("call0")
        })
        .count();
    assert_eq!(
        results, 1,
        "the tool result before the rescue stays stored, once"
    );
}

#[tokio::test]
async fn a_rescue_that_ran_tools_is_not_output_exhausted() {
    let turn = Turn::run(vec![Text("", "length"), Call("echo"), Text("", "length")]).await;
    assert_eq!(turn.status().await, TaskStatus::Completed);
    assert_eq!(turn.requests(), 3, "exactly one rescue");
    assert_eq!(turn.reasons().await, vec![json!("length_rescue")]);
    assert!(turn.failure_codes().await.is_empty());
    assert_eq!(turn.warnings("empty_response").await.len(), 1);
}

fn capped(rescue_ceiling: Option<u64>) -> AgentExecutorOptions {
    AgentExecutorOptions {
        max_output_tokens: Some(1_000),
        length_rescue_max_output_tokens: rescue_ceiling,
        ..Default::default()
    }
}

#[tokio::test]
async fn an_authorized_ceiling_raises_only_the_rescue_pass() {
    let replies = vec![Text("", "length"), Call("echo"), Text("answer", "stop")];
    let turn = Turn::run_with(replies, capped(Some(24_000)), true).await;
    assert_eq!(turn.status().await, TaskStatus::Completed);
    let limits: Vec<_> = (0..turn.requests())
        .map(|index| turn.request(index).max_output_tokens)
        .collect();
    assert_eq!(limits, vec![Some(1_000), Some(24_000), Some(24_000)]);
    assert_eq!(turn.answer().await, "answer");
}

#[tokio::test]
async fn without_a_ceiling_the_rescue_keeps_the_initial_allowance() {
    let turn = Turn::run_with(
        vec![Text("", "length"), Text("answer", "stop")],
        capped(None),
        true,
    )
    .await;
    assert_eq!(turn.request(1).max_output_tokens, Some(1_000));
}

#[tokio::test]
async fn the_raise_stays_inside_the_window() {
    let turn = Turn::run_with(
        vec![Text("", "length"), Text("answer", "stop")],
        capped(Some(10_000_000)),
        true,
    )
    .await;
    let raised = turn.request(1).max_output_tokens.unwrap();
    let admission = turn.admissions().await;
    let window = admission[1]["windowTokens"].as_u64().unwrap();
    let prompt = admission[1]["estimatedInputTokens"].as_u64().unwrap();
    assert!(
        raised > 1_000 && raised + prompt < window,
        "{raised} {window}"
    );
    assert_eq!(admission[1]["authorizedOutputTokens"], 10_000_000);
    assert_eq!(admission[1]["initialOutputTokens"], 1_000);
    assert!(admission[0].get("authorizedOutputTokens").is_none());
}

#[tokio::test]
async fn a_rescue_after_tools_that_stops_empty_is_not_asked_again() {
    let turn = Turn::run(vec![Call("echo"), Text("", "length"), Text("", "stop")]).await;
    assert_eq!(turn.status().await, TaskStatus::Completed);
    assert_eq!(turn.requests(), 3);
    assert_eq!(turn.reasons().await, vec![json!("length_rescue")]);
    assert_eq!(turn.warnings("empty_response").await.len(), 1);
}

#[tokio::test]
async fn an_empty_stop_without_calls_keeps_the_tool_less_reask() {
    let turn = Turn::run(vec![Text("", "stop")]).await;
    assert_eq!(turn.requests(), 2);
    assert_eq!(turn.reasons().await, vec![json!("empty_response")]);
    assert_eq!(turn.warnings("tool_less_retry").await.len(), 1);
    assert!(turn.request(1).tools.is_empty());
}

#[tokio::test]
async fn a_length_cut_without_tools_keeps_the_plain_reask() {
    let options = AgentExecutorOptions::default();
    let turn = Turn::run_with(vec![Text("", "length")], options, false).await;
    assert_eq!(turn.requests(), 2);
    assert_eq!(turn.reasons().await, vec![json!("empty_response")]);
    assert!(turn.warnings("tool_less_retry").await.is_empty());
    assert_ne!(turn.request(1).messages.last().unwrap().content, NUDGE);
}

#[tokio::test]
async fn no_rescue_without_a_step_left() {
    let options = AgentExecutorOptions {
        max_tool_iterations: 2,
        ..Default::default()
    };
    let turn = Turn::run_with(vec![Call("echo"), Text("", "length")], options, true).await;
    assert_eq!(turn.requests(), 2);
    assert!(turn.reasons().await.is_empty());
    assert_eq!(turn.warnings("empty_response").await.len(), 1);
    let options = AgentExecutorOptions {
        max_tool_iterations: 1,
        ..Default::default()
    };
    // Without calls the turn still gets the older tool-less re-ask.
    let turn = Turn::run_with(vec![Text("", "length")], options, true).await;
    assert_eq!(turn.reasons().await, vec![json!("empty_response")]);
}

/// `submit_chat` carries no effort: submit the turn as the host would with
/// one.
async fn submit_with_effort(turn: &Turn, effort: &str) {
    let task = SubmitTask {
        task_id: "run".into(),
        kind: "chat.turn".into(),
        scope_id: "chat".into(),
        payload: json!({"chatId":"chat","model":"model","content":"original request",
            "userMessageId":"run_user","assistantMessageId":"run_assistant",
            "parentMessageId":null,"reasoningEffort":effort}),
        priority: 0,
        now: 0,
        available_at: None,
        depends_on: vec![],
        parent_task_id: None,
        exclusive_scope: true,
    };
    let user = MessageInput {
        id: Some("run_user".into()),
        chat_id: "chat".into(),
        role: "user".into(),
        content: "original request".into(),
        ..Default::default()
    };
    let placeholder = MessageInput {
        id: Some("run_assistant".into()),
        chat_id: "chat".into(),
        run_id: Some("run".into()),
        role: "assistant".into(),
        parent_message_id: Some("run_user".into()),
        metadata: json!({"placeholder":true}),
        ..Default::default()
    };
    let store = turn.host.store();
    store
        .submit_turn(task, vec![user, placeholder])
        .await
        .unwrap();
    turn.host.run_once().await.unwrap();
}

#[tokio::test]
async fn the_rescue_lowers_reasoning_and_later_passes_restore_it() {
    let report = |status: &str, deficiencies: Vec<String>| VerificationReport {
        status: status.into(),
        deficiencies,
    };
    let verifier = OneCorrection(Mutex::new(vec![
        report("partial", vec!["defect".into()]),
        report("pass", vec![]),
    ]));
    let options = AgentExecutorOptions {
        verification: Some(Arc::new(verifier)),
        correction: Some(CorrectionConfig::default()),
        ..Default::default()
    };
    let replies = vec![
        Text("", "length"),
        Call("echo"),
        Text("answer", "stop"),
        Text("corrected", "stop"),
    ];
    let turn = Turn::new(replies, options, true).await;
    submit_with_effort(&turn, "high").await;
    assert_eq!(turn.status().await, TaskStatus::Completed);
    assert_eq!(
        turn.reasons().await,
        vec![json!("length_rescue"), json!("correction")]
    );
    let efforts: Vec<_> = (0..turn.requests())
        .map(|index| turn.request(index).reasoning_effort)
        .collect();
    let (high, low) = (Some(ReasoningEffort::High), Some(ReasoningEffort::Low));
    assert_eq!(efforts, vec![high, low, low, high]);
    assert_eq!(turn.answer().await, "corrected");
}

#[tokio::test]
async fn an_absent_effort_without_a_profile_is_not_invented() {
    let turn = Turn::run(vec![Text("", "length"), Text("answer", "stop")]).await;
    assert_eq!(turn.reasons().await, vec![json!("length_rescue")]);
    assert_eq!(turn.request(1).reasoning_effort, None);
}

#[tokio::test]
async fn a_low_effort_is_kept() {
    let turn = Turn::new(
        vec![Text("", "length")],
        AgentExecutorOptions::default(),
        true,
    )
    .await;
    submit_with_effort(&turn, "minimal").await;
    assert_eq!(turn.reasons().await, vec![json!("length_rescue")]);
    let minimal = Some(ReasoningEffort::Minimal);
    assert_eq!(turn.request(1).reasoning_effort, minimal);
}

#[tokio::test]
async fn no_rescue_when_the_budget_cannot_pay_for_it() {
    let no_retry = agentkit_core::BudgetLimits {
        retries: Some(0),
        ..Default::default()
    };
    let no_request = agentkit_core::BudgetLimits {
        provider_requests: Some(2),
        ..Default::default()
    };
    for limits in [no_retry, no_request] {
        let options = AgentExecutorOptions {
            execution_budgets: limits,
            ..Default::default()
        };
        let turn = Turn::run_with(vec![Call("echo"), Text("", "length")], options, true).await;
        // As before the rescue existed: completed, with the empty notice.
        assert_eq!(turn.status().await, TaskStatus::Completed);
        assert_eq!(turn.requests(), 2);
        assert!(turn.reasons().await.is_empty());
        assert_eq!(turn.warnings("empty_response").await.len(), 1);
    }
}
