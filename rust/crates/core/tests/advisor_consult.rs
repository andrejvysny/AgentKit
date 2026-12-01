//! Advisor consult in the run loop (ADR 0042): the `advisor` call is answered
//! by the consultant with the executor's request as it stands, its usage is
//! reported with `role: "advisor"`, a failed consult never fails the run, and
//! the harness triggers fire under their conditions.
use agentkit_core::*;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// Answers request n with step n (text and calls), then with "done".
struct Script {
    steps: Vec<(String, Vec<ToolCall>)>,
    requests: Mutex<usize>,
    /// Each reply also checkpoints a provider-held continuation.
    continuation: bool,
}
#[async_trait]
impl ChatProvider for Script {
    fn id(&self) -> &str {
        "executor"
    }
    fn stream_chat(&self, _: ChatRequest, _: CancellationToken) -> ProviderStream {
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        let event = match self.steps.get(*requests - 1) {
            Some((content, calls)) => ProviderEvent::Completed {
                content: content.clone(),
                tool_calls: calls.clone(),
                finish_reason: if calls.is_empty() {
                    "stop"
                } else {
                    "tool_calls"
                }
                .into(),
            },
            None => ProviderEvent::Completed {
                content: "done".into(),
                tool_calls: vec![],
                finish_reason: "stop".into(),
            },
        };
        let mut events = vec![];
        if self.continuation {
            events.push(Ok(ProviderEvent::Continuation(
                json!({"responseId": *requests}),
            )));
        }
        events.push(Ok(event));
        Box::pin(futures_util::stream::iter(events))
    }
}

/// Records every request and answers with a fixed result.
struct Recorder {
    seen: Mutex<Vec<ConsultRequest>>,
    fail: Option<ConsultFailure>,
}
#[async_trait]
impl Consultant for Recorder {
    async fn consult(&self, request: ConsultRequest, _: CancellationToken) -> ConsultOutcome {
        self.seen.lock().unwrap().push(request);
        let usage = vec![
            json!({"callId":"adv-1","attempt":1,"model":"big","promptTokens":10,
            "completionTokens":5,"source":"response","finalForCall":true}),
        ];
        match &self.fail {
            Some(failure) => ConsultOutcome {
                result: Err(failure.clone()),
                usage,
            },
            None => ConsultOutcome {
                result: Ok(ConsultReply {
                    text: "Check the tests first.".into(),
                    advisor_model: "big".into(),
                    advisor_provider: "cloud".into(),
                    truncated: false,
                }),
                usage,
            },
        }
    }
}

struct Fixed {
    definition: ToolDefinition,
    ok: bool,
}
#[async_trait]
impl Tool for Fixed {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        Ok(ToolResult {
            ok: self.ok,
            data: Some(json!({"ok": self.ok})),
            sources: vec![],
            warnings: vec![],
            truncated: false,
            limits: context.limits,
            model_data: None,
            summary: (!self.ok).then(|| "it broke".to_owned()),
            status: None,
            model_content: None,
        })
    }
}

fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for (name, effect, ok) in [
        ("read_file", "read", true),
        ("edit_file", "write", true),
        ("run_tests", "write", false),
    ] {
        let definition = serde_json::from_value(json!({"name":name,"version":"1","effect":effect,
            "capability":"test","description":"d","inputSchema":{"type":"object"}}))
        .unwrap();
        registry
            .register(Arc::new(Fixed { definition, ok }))
            .unwrap();
    }
    registry.register(Arc::new(AdvisorTool::new())).unwrap();
    registry
}

fn call(id: &str, name: &str, args: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments_json: args.into(),
    }
}

struct Outcome {
    events: Vec<Value>,
    messages: Vec<ChatMessage>,
}
impl Outcome {
    fn of(&self, kind: &str) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|event| event["type"] == kind)
            .map(|event| &event["data"])
            .collect()
    }
    fn tool_text(&self, id: &str) -> String {
        self.messages
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some(id))
            .map(|message| message.content.as_str().unwrap_or_default().to_owned())
            .unwrap_or_default()
    }
}

async fn run(
    steps: Vec<(&str, Vec<ToolCall>)>,
    consultant: Option<Arc<Recorder>>,
    triggers: ConsultTriggers,
) -> Outcome {
    let consultant = consultant.map(|consultant| consultant as Arc<dyn Consultant>);
    run_with(steps, consultant, triggers, None, false).await
}

async fn run_with(
    steps: Vec<(&str, Vec<ToolCall>)>,
    consultant: Option<Arc<dyn Consultant>>,
    triggers: ConsultTriggers,
    budget: Option<Arc<ExecutionBudget>>,
    continuation: bool,
) -> Outcome {
    let provider = Arc::new(Script {
        steps: steps
            .into_iter()
            .map(|(text, calls)| (text.to_owned(), calls))
            .collect(),
        requests: Mutex::new(0),
        continuation,
    });
    let handle = run_chat(
        RunOptions {
            request: ChatRequest {
                model: "small".into(),
                messages: vec![
                    ChatMessage::text("system", "be careful"),
                    ChatMessage::text("user", "fix the bug"),
                ],
                budget,
                ..Default::default()
            },
            max_tool_iterations: 8,
            consultant,
            consult_triggers: triggers,
            ..Default::default()
        },
        provider,
        Arc::new(registry()),
    );
    let events: Vec<Value> = handle
        .events
        .map(|event| serde_json::to_value(event).unwrap())
        .collect()
        .await;
    let result = handle.result.await.unwrap();
    Outcome {
        events,
        messages: result.appended_messages,
    }
}

fn recorder(fail: Option<ConsultFailure>) -> Arc<Recorder> {
    Arc::new(Recorder {
        seen: Mutex::new(vec![]),
        fail,
    })
}

#[tokio::test]
async fn consult_sees_the_request_and_earlier_results_of_its_step() {
    let consultant = recorder(None);
    let outcome = run(
        vec![(
            "",
            vec![
                call("r1", "read_file", "{}"),
                call("a1", "advisor", r#"{"question":"plan ok?"}"#),
            ],
        )],
        Some(consultant.clone()),
        ConsultTriggers::default(),
    )
    .await;
    let seen = consultant.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let request = &seen[0];
    assert_eq!(request.executor_model, "small");
    assert_eq!(request.question.as_deref(), Some("plan ok?"));
    assert_eq!(request.messages[0].content, "be careful");
    assert!(request.tools.iter().any(|tool| tool.name == "advisor"));
    // The read ran first and its result is in the snapshot.
    assert!(
        request
            .messages
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("r1"))
    );
    assert!(outcome.tool_text("a1").contains("Check the tests first."));
    let usage = outcome.of("run.usage");
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["role"], "advisor");
    assert_eq!(usage[0]["toolCallId"], "a1");
}

#[tokio::test]
async fn failed_consult_is_a_failed_result_and_the_run_continues() {
    let outcome = run(
        vec![("", vec![call("a1", "advisor", "{}")])],
        Some(recorder(Some(ConsultFailure::MaxUsesExceeded))),
        ConsultTriggers::default(),
    )
    .await;
    assert!(outcome.tool_text("a1").contains("max_uses_exceeded"));
    assert_eq!(outcome.of("run.completed")[0]["finishReason"], "stop");
    assert_eq!(
        outcome.of("run.tool.failed")[0]["errorCode"],
        "max_uses_exceeded"
    );
}

#[tokio::test]
async fn without_a_consultant_the_advisor_tool_refuses() {
    let outcome = run(
        vec![("", vec![call("a1", "advisor", "{}")])],
        None,
        ConsultTriggers::default(),
    )
    .await;
    assert!(outcome.tool_text("a1").contains("advisor_unavailable"));
}

#[tokio::test]
async fn a_failure_streak_forces_one_consult() {
    let consultant = recorder(None);
    let failing = |id: &str| ("", vec![call(id, "run_tests", "{}")]);
    run(
        vec![failing("t1"), failing("t2"), failing("t3"), failing("t4")],
        Some(consultant.clone()),
        ConsultTriggers {
            failure_streak: Some(2),
            ..Default::default()
        },
    )
    .await;
    let seen = consultant.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "forced once per run");
    assert!(seen[0].tool_call_id.starts_with("advisor_h"));
}

#[tokio::test]
async fn a_final_answer_after_a_write_is_reviewed_once() {
    let consultant = recorder(None);
    let outcome = run(
        vec![
            ("", vec![call("e1", "edit_file", "{}")]),
            ("all fixed", vec![]),
            ("all fixed, verified", vec![]),
        ],
        Some(consultant.clone()),
        ConsultTriggers {
            before_finish: true,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(consultant.seen.lock().unwrap().len(), 1);
    let last = outcome
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .unwrap();
    assert_eq!(last.content, "all fixed, verified");
}

#[tokio::test]
async fn the_nudge_rides_on_one_result_until_the_turn_consults() {
    let outcome = run(
        vec![
            ("", vec![call("r1", "read_file", "{}")]),
            ("", vec![call("r2", "read_file", "{}")]),
            ("", vec![call("r3", "read_file", "{}")]),
        ],
        Some(recorder(None)),
        ConsultTriggers {
            nudge_step: Some(2),
            ..Default::default()
        },
    )
    .await;
    assert!(!outcome.tool_text("r1").contains("Reminder"));
    assert!(outcome.tool_text("r2").contains("Reminder"));
    assert!(!outcome.tool_text("r3").contains("Reminder"));
}

#[tokio::test]
async fn triggers_are_inert_without_a_consultant() {
    let outcome = run(
        vec![
            ("", vec![call("e1", "edit_file", "{}")]),
            ("done early", vec![]),
        ],
        None,
        ConsultTriggers {
            before_finish: true,
            nudge_step: Some(1),
            failure_streak: Some(2),
        },
    )
    .await;
    assert!(!outcome.tool_text("e1").contains("Reminder"));
    assert_eq!(outcome.of("run.completed")[0]["finishReason"], "stop");
}

#[test]
fn the_advisor_is_never_deferred() {
    let mut definitions: Vec<ToolDefinition> = (0..30)
        .map(|index| {
            serde_json::from_value(
                json!({"name":format!("tool_{index}"),"version":"1","effect":"read",
                "capability":"test","description":"d","inputSchema":{"type":"object"}}),
            )
            .unwrap()
        })
        .collect();
    definitions.push(advisor_tool_definition());
    let classification = Classification {
        direct: DirectSet::names(["tool_0"]),
        max_definitions: 3,
        visible_bound: Some(4),
        ..Default::default()
    };
    let split = classification.split(&definitions);
    assert!(split.direct.iter().any(|tool| tool.name == "advisor"));
    assert!(!split.deferred.iter().any(|tool| tool.name == "advisor"));
}

#[tokio::test]
async fn repeated_failed_consults_never_end_the_run() {
    let consult = |id: &str| ("", vec![call(id, "advisor", "{}")]);
    let outcome = run(
        vec![consult("a1"), consult("a2"), consult("a3"), consult("a4")],
        Some(recorder(Some(ConsultFailure::Overloaded))),
        ConsultTriggers::default(),
    )
    .await;
    assert!(
        !outcome
            .of("run.warning")
            .iter()
            .any(|warning| warning["code"] == "repeated_failure")
    );
    assert_eq!(outcome.of("run.completed")[0]["finishReason"], "stop");
    assert!(outcome.tool_text("a4").contains("overloaded"));
}

#[tokio::test]
async fn a_consult_spends_the_attempts_tool_budget() {
    let consultant = recorder(None);
    let limits = BudgetLimits {
        tool_calls: Some(1),
        ..Default::default()
    };
    let budget = Arc::new(ExecutionBudget::new(limits, Arc::new(SystemRuntime), None).unwrap());
    run_with(
        vec![
            ("", vec![call("a1", "advisor", "{}")]),
            ("", vec![call("a2", "advisor", "{}")]),
        ],
        Some(consultant.clone()),
        ConsultTriggers::default(),
        Some(budget.clone()),
        false,
    )
    .await;
    // The second call finds the budget spent and never reaches the advisor.
    assert_eq!(consultant.seen.lock().unwrap().len(), 1);
    assert_eq!(budget.snapshot().tool_calls, 1);
}

#[tokio::test]
async fn a_provider_held_continuation_skips_the_review_before_finish() {
    let consultant = recorder(None);
    let outcome = run_with(
        vec![
            ("", vec![call("e1", "edit_file", "{}")]),
            ("all fixed", vec![]),
        ],
        Some(consultant.clone()),
        ConsultTriggers {
            before_finish: true,
            ..Default::default()
        },
        None,
        true,
    )
    .await;
    // Rewriting the checkpointed answer would fail the next request.
    assert!(consultant.seen.lock().unwrap().is_empty());
    let last = outcome
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .unwrap();
    assert_eq!(last.content, "all fixed");
    assert!(last.tool_calls.is_empty());
}

/// Answers only once cancelled, with the usage its provider flushed.
struct Slow;
#[async_trait]
impl Consultant for Slow {
    async fn consult(&self, _: ConsultRequest, cancellation: CancellationToken) -> ConsultOutcome {
        cancellation.cancelled().await;
        ConsultOutcome {
            result: Err(ConsultFailure::Cancelled),
            usage: vec![json!({"callId":"adv-1","attempt":1,"model":"big",
                "promptTokens":10,"completionTokens":2,"source":"stream","finalForCall":true})],
        }
    }
}

#[tokio::test]
async fn a_consult_cut_by_the_deadline_still_reports_its_usage() {
    let limits = BudgetLimits {
        overall_ms: Some(300),
        ..Default::default()
    };
    let budget = Arc::new(ExecutionBudget::new(limits, Arc::new(SystemRuntime), None).unwrap());
    let outcome = run_with(
        vec![("", vec![call("a1", "advisor", "{}")])],
        Some(Arc::new(Slow)),
        ConsultTriggers::default(),
        Some(budget),
        false,
    )
    .await;
    let usage = outcome.of("run.usage");
    assert!(
        usage
            .iter()
            .any(|usage| usage["role"] == "advisor" && usage["toolCallId"] == "a1"),
        "{usage:?}"
    );
    assert!(
        outcome.tool_text("a1").contains("execution_time_exceeded"),
        "{}",
        outcome.tool_text("a1")
    );
}

#[tokio::test]
async fn a_review_the_budget_cannot_pay_for_is_skipped() {
    let consultant = recorder(None);
    // Two requests are spent; the review and the revised answer would need
    // two more, so the finished answer stands.
    let limits = BudgetLimits {
        provider_requests: Some(3),
        ..Default::default()
    };
    let budget = Arc::new(ExecutionBudget::new(limits, Arc::new(SystemRuntime), None).unwrap());
    let outcome = run_with(
        vec![
            ("", vec![call("e1", "edit_file", "{}")]),
            ("all fixed", vec![]),
        ],
        Some(consultant.clone()),
        ConsultTriggers {
            before_finish: true,
            ..Default::default()
        },
        Some(budget),
        false,
    )
    .await;
    assert!(consultant.seen.lock().unwrap().is_empty());
    assert!(outcome.of("run.failed").is_empty());
    assert_eq!(outcome.of("run.completed")[0]["finishReason"], "stop");
    let last = outcome
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .unwrap();
    assert_eq!(last.content, "all fixed");
}
