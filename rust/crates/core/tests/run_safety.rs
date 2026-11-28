use agentkit_core::*;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
struct Calls;
#[async_trait]
impl ChatProvider for Calls {
    fn id(&self) -> &str {
        "test"
    }
    fn stream_chat(&self, _: ChatRequest, _: CancellationToken) -> ProviderStream {
        Box::pin(futures_util::stream::iter(vec![
            Ok(ProviderEvent::Started),
            Ok(ProviderEvent::Completed {
                content: String::new(),
                tool_calls: (0..3)
                    .map(|index| ToolCall {
                        id: format!("call{index}"),
                        name: "write".into(),
                        arguments_json: "{}".into(),
                    })
                    .collect(),
                finish_reason: "tool_calls".into(),
            }),
        ]))
    }
}
struct Write {
    definition: ToolDefinition,
    count: Arc<AtomicUsize>,
    cancel: bool,
}
#[async_trait]
impl Tool for Write {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        self.count.fetch_add(1, Ordering::SeqCst);
        if self.cancel {
            context.cancellation.cancel();
        }
        Ok(ToolResult {
            ok: true,
            data: Some(json!({"applied":true})),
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
fn registry(count: Arc<AtomicUsize>, cancel: bool) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(Write {count,cancel,definition:serde_json::from_value(json!({"name":"write","version":"1","effect":"write","capability":"test","description":"Write","inputSchema":{"type":"object"}})).unwrap()})).unwrap();
    Arc::new(registry)
}
struct RejectRunning;
#[async_trait]
impl RunEventSink for RejectRunning {
    async fn append(&self, event: &agentkit_contracts::AiRunEvent) -> Result<(), CoreError> {
        if event.event_type() == "run.tool.running" {
            Err(CoreError::new("store_error", "durable append failed"))
        } else {
            Ok(())
        }
    }
}
#[tokio::test]
async fn failed_durable_append_stops_before_tool_side_effect() {
    let count = Arc::new(AtomicUsize::new(0));
    let handle = run_chat(
        RunOptions {
            event_sink: Some(Arc::new(RejectRunning)),
            ..Default::default()
        },
        Arc::new(Calls),
        registry(count.clone(), false),
    );
    let _: Vec<_> = handle.events.collect().await;
    assert_eq!(handle.result.await.unwrap().terminal, Terminal::Failed);
    assert_eq!(count.load(Ordering::SeqCst), 0);
}
struct CancelAfterSuccess {
    token: CancellationToken,
}
#[async_trait]
impl RunEventSink for CancelAfterSuccess {
    async fn append(&self, event: &agentkit_contracts::AiRunEvent) -> Result<(), CoreError> {
        if event.event_type() == "run.tool.succeeded" {
            self.token.cancel();
        }
        Ok(())
    }
}
#[tokio::test]
async fn cancellation_during_persisted_success_keeps_result_and_stops_next_tool() {
    let count = Arc::new(AtomicUsize::new(0));
    let token = CancellationToken::new();
    let options = RunOptions {
        cancellation: token.clone(),
        event_sink: Some(Arc::new(CancelAfterSuccess { token })),
        ..Default::default()
    };
    let handle = run_chat(options, Arc::new(Calls), registry(count.clone(), false));
    let events: Vec<_> = handle.events.collect().await;
    let result = handle.result.await.unwrap();
    assert_eq!(result.terminal, Terminal::Cancelled);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "run.tool.succeeded")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "run.tool.failed")
            .count(),
        2
    );
    assert_eq!(result.appended_messages.len(), 4);
}
#[tokio::test]
async fn noncooperative_provider_is_bounded_by_first_byte_deadline() {
    struct Hanging;
    #[async_trait]
    impl ChatProvider for Hanging {
        fn id(&self) -> &str {
            "hang"
        }
        fn stream_chat(&self, _: ChatRequest, _: CancellationToken) -> ProviderStream {
            Box::pin(futures_util::stream::pending())
        }
    }
    let budget = ExecutionBudget::new(
        BudgetLimits {
            first_byte_ms: Some(5),
            ..Default::default()
        },
        Arc::new(SystemRuntime),
        None,
    )
    .unwrap();
    let options = RunOptions {
        request: ChatRequest {
            budget: Some(Arc::new(budget)),
            ..Default::default()
        },
        ..Default::default()
    };
    let handle = run_chat(options, Arc::new(Hanging), Arc::new(ToolRegistry::new()));
    let events: Vec<_> = handle.events.collect().await;
    assert_eq!(
        serde_json::to_value(events.last().unwrap()).unwrap()["data"]["errorCode"],
        "execution_timeout"
    );
    assert_eq!(handle.result.await.unwrap().terminal, Terminal::Failed);
}

struct CancelRunning {
    token: CancellationToken,
}
#[async_trait]
impl RunEventSink for CancelRunning {
    async fn append(&self, event: &agentkit_contracts::AiRunEvent) -> Result<(), CoreError> {
        if event.event_type() == "run.tool.running" {
            self.token.cancel();
        }
        Ok(())
    }
}
#[tokio::test]
async fn cancellation_during_running_event_persistence_prevents_tool_dispatch() {
    let count = Arc::new(AtomicUsize::new(0));
    let token = CancellationToken::new();
    let options = RunOptions {
        cancellation: token.clone(),
        event_sink: Some(Arc::new(CancelRunning { token })),
        ..Default::default()
    };
    let handle = run_chat(options, Arc::new(Calls), registry(count.clone(), false));
    let _: Vec<_> = handle.events.collect().await;
    assert_eq!(handle.result.await.unwrap().terminal, Terminal::Cancelled);
    assert_eq!(count.load(Ordering::SeqCst), 0);
}
struct FailedCheckpoint;
#[async_trait]
impl BudgetCheckpoint for FailedCheckpoint {
    async fn checkpoint(&self, _: BudgetSnapshot) -> Result<(), CoreError> {
        Err(CoreError::new("checkpoint_failed", "checkpoint failed"))
    }
}
#[tokio::test]
async fn checkpoint_failure_prevents_provider_and_tool_dispatch() {
    struct CountProvider(Arc<AtomicUsize>);
    #[async_trait]
    impl ChatProvider for CountProvider {
        fn id(&self) -> &str {
            "test"
        }
        fn stream_chat(&self, _: ChatRequest, _: CancellationToken) -> ProviderStream {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(futures_util::stream::empty())
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let budget = ExecutionBudget::new(BudgetLimits::default(), Arc::new(SystemRuntime), None)
        .unwrap()
        .with_checkpoint(Arc::new(FailedCheckpoint));
    let handle = run_chat(
        RunOptions {
            request: ChatRequest {
                budget: Some(Arc::new(budget)),
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(CountProvider(calls.clone())),
        Arc::new(ToolRegistry::new()),
    );
    let _: Vec<_> = handle.events.collect().await;
    assert_eq!(handle.result.await.unwrap().terminal, Terminal::Failed);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

struct BillingProvider;
#[async_trait]
impl ChatProvider for BillingProvider {
    fn supports_usage_cleanup(&self) -> bool {
        true
    }
    fn id(&self) -> &str {
        "billing"
    }
    fn stream_chat(&self, _: ChatRequest, cancellation: CancellationToken) -> ProviderStream {
        Box::pin(async_stream::try_stream! {
            yield ProviderEvent::Started;yield ProviderEvent::Delta("partial".into());
            cancellation.cancelled().await;
            yield ProviderEvent::Usage(json!({"callId":"billed","attempt":1,"step":0,"model":"m","source":"stream","finalForCall":false,"totalTokens":7}));
            Err(CoreError::new("cancelled","aborted"))?;
        })
    }
}
struct CancelDelta(CancellationToken);
#[async_trait]
impl RunEventSink for CancelDelta {
    async fn append(&self, event: &agentkit_contracts::AiRunEvent) -> Result<(), CoreError> {
        if event.event_type() == "run.message.delta" {
            self.0.cancel();
        }
        Ok(())
    }
}
#[tokio::test]
async fn cancellation_and_timeout_preserve_already_observed_usage_without_waiting_for_cleanup() {
    for cancelled in [true, false] {
        let token = CancellationToken::new();
        let budget = ExecutionBudget::new(
            BudgetLimits {
                stream_idle_ms: Some(5),
                ..Default::default()
            },
            Arc::new(SystemRuntime),
            None,
        )
        .unwrap();
        let options = RunOptions {
            cancellation: token.clone(),
            event_sink: if cancelled {
                Some(Arc::new(CancelDelta(token)) as Arc<dyn RunEventSink>)
            } else {
                None
            },
            request: ChatRequest {
                budget: Some(Arc::new(budget)),
                ..Default::default()
            },
            ..Default::default()
        };
        let handle = run_chat(
            options,
            Arc::new(BillingProvider),
            Arc::new(ToolRegistry::new()),
        );
        let events = handle.events.collect::<Vec<_>>().await;
        let result = handle.result.await.unwrap();
        assert!(events.iter().any(|event| event.event_type() == "run.usage"));
        assert_eq!(
            result.terminal,
            if cancelled {
                Terminal::Cancelled
            } else {
                Terminal::Failed
            }
        );
        assert!(result.appended_messages.is_empty());
    }
}

struct FailedToolCheckpoint;
#[async_trait]
impl BudgetCheckpoint for FailedToolCheckpoint {
    async fn checkpoint(&self, state: BudgetSnapshot) -> Result<(), CoreError> {
        if state.tool_calls > 0 {
            Err(CoreError::new("checkpoint_failed", "checkpoint failed"))
        } else {
            Ok(())
        }
    }
}
#[tokio::test]
async fn failed_tool_reservation_never_dispatches_tool_or_next_call() {
    let count = Arc::new(AtomicUsize::new(0));
    let budget = ExecutionBudget::new(BudgetLimits::default(), Arc::new(SystemRuntime), None)
        .unwrap()
        .with_checkpoint(Arc::new(FailedToolCheckpoint));
    let handle = run_chat(
        RunOptions {
            request: ChatRequest {
                budget: Some(Arc::new(budget)),
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(Calls),
        registry(count.clone(), false),
    );
    let events = handle.events.collect::<Vec<_>>().await;
    assert_eq!(handle.result.await.unwrap().terminal, Terminal::Failed);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "run.tool.running")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "run.tool.failed")
            .count(),
        3
    );
}
struct Interrupting {
    definition: ToolDefinition,
    token: CancellationToken,
}
#[async_trait]
impl Tool for Interrupting {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        self.token.cancel();
        Ok(ToolResult {
            ok: true,
            data: Some(json!({"applied":true})),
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
#[tokio::test]
async fn interruption_after_a_tool_ran_still_records_its_outcome() {
    let token = CancellationToken::new();
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(Interrupting {token: token.clone(),definition:serde_json::from_value(json!({"name":"write","version":"1","effect":"write","capability":"test","description":"Write","inputSchema":{"type":"object"}})).unwrap()})).unwrap();
    let options = RunOptions {
        interruption: Some(token),
        ..Default::default()
    };
    let handle = run_chat(options, Arc::new(Calls), Arc::new(registry));
    let events: Vec<_> = handle.events.collect().await;
    let result = handle.result.await.unwrap();
    assert_eq!(result.terminal, Terminal::Completed);
    // The executed call's outcome is durable; the two that never ran are not
    // fabricated (the resumed attempt replays them).
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "run.tool.succeeded")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type() == "run.tool.failed")
            .count(),
        0
    );
    assert!(
        result
            .appended_messages
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("call0"))
    );
}
#[tokio::test]
async fn stream_ending_without_completion_is_incomplete_even_without_a_budget() {
    struct Truncated;
    #[async_trait]
    impl ChatProvider for Truncated {
        fn id(&self) -> &str {
            "truncated"
        }
        fn stream_chat(&self, _: ChatRequest, _: CancellationToken) -> ProviderStream {
            Box::pin(futures_util::stream::iter(vec![
                Ok(ProviderEvent::Started),
                Ok(ProviderEvent::Delta("partial".into())),
            ]))
        }
    }
    let handle = run_chat(
        RunOptions::default(),
        Arc::new(Truncated),
        Arc::new(ToolRegistry::new()),
    );
    let events: Vec<_> = handle.events.collect().await;
    assert_eq!(handle.result.await.unwrap().terminal, Terminal::Failed);
    assert!(events.iter().any(|event| {
        event.event_type() == "run.failed"
            && serde_json::to_string(event)
                .unwrap()
                .contains("incomplete_stream")
    }));
}
/// Answers every request with "done" and keeps what it was sent.
struct Answers(std::sync::Mutex<Vec<ChatRequest>>);
#[async_trait]
impl ChatProvider for Answers {
    fn id(&self) -> &str {
        "answers"
    }
    fn stream_chat(&self, input: ChatRequest, _: CancellationToken) -> ProviderStream {
        self.0.lock().unwrap().push(input);
        Box::pin(futures_util::stream::iter(vec![Ok(
            ProviderEvent::Completed {
                content: "done".into(),
                tool_calls: vec![],
                finish_reason: "stop".into(),
            },
        )]))
    }
}
/// The seeded history answers the parked call with a stand-in; the resumed
/// run replaces it with the real result, which is the run's own message.
#[tokio::test]
async fn a_resumed_call_appends_its_real_result_in_place_of_the_stand_in() {
    let call = ToolCall {
        id: "call0".into(),
        name: "write".into(),
        arguments_json: "{}".into(),
    };
    let mut parked = ChatMessage::text("assistant", "");
    parked.tool_calls = vec![call.clone()];
    let missing = json!({"ok":false,"status":"error","summary":"missing","warnings":[],
        "truncated":false,"data":{"errorCode":TOOL_RESULT_MISSING_CODE,"errorMessage":"missing"}});
    let mut stand_in = ChatMessage::text("tool", &missing.to_string());
    stand_in.tool_call_id = Some(call.id.clone());
    assert!(stand_in.is_synthetic_missing());
    let mut options = RunOptions {
        resume_calls: vec![call],
        ..Default::default()
    };
    options.request.messages = vec![ChatMessage::text("user", "go"), parked, stand_in];
    let provider = Arc::new(Answers(Default::default()));
    let count = Arc::new(AtomicUsize::new(0));
    let handle = run_chat(options, provider.clone(), registry(count.clone(), false));
    let _: Vec<_> = handle.events.collect().await;
    let result = handle.result.await.unwrap();
    assert_eq!(result.terminal, Terminal::Completed);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let appended = &result.appended_messages;
    assert_eq!(appended.len(), 2, "{appended:?}");
    assert_eq!(appended[0].tool_call_id.as_deref(), Some("call0"));
    assert!(!appended[0].is_synthetic_missing(), "{:?}", appended[0]);
    assert_eq!(appended[1].content, json!("done"));
    // The model saw the real result once, right after the call.
    let requests = provider.0.lock().unwrap();
    let sent = &requests[0].messages;
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[2].tool_call_id.as_deref(), Some("call0"));
    assert!(!sent[2].is_synthetic_missing());
}
