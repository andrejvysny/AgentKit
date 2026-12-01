//! Advisor consult (ADR 0042): the executor model asks a stronger model for
//! advice mid-turn. The run loop intercepts the `advisor` tool, hands the
//! [`Consultant`] the request exactly as the executor sees it (system
//! blocks, tool definitions and every message so far, results of earlier
//! calls of the same step included) and turns the answer into an ordinary
//! tool result. A failed consult never fails the turn: the executor gets a
//! failure result with a stable code and continues without advice.

use crate::{
    ChatMessage, CoreError, ExecutionBudget, Tool, ToolCall, ToolContext, ToolDefinition,
    ToolResult,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The model-facing tool name. Fixed: Claude models know it, and the
/// prompt profiles name it.
pub const ADVISOR_TOOL: &str = "advisor";
/// The tool's capability; no permission class claims it.
pub const CONSULT_CAPABILITY: &str = "advisory.consult";
/// Longest `question` the executor may attach.
pub const MAX_QUESTION_CHARS: usize = 500;

pub fn advisor_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: ADVISOR_TOOL.into(),
        version: "1".into(),
        effect: "read".into(),
        capability: CONSULT_CAPABILITY.into(),
        description: "Consult a stronger advisor model. It reads this whole conversation \
                      (instructions, tool calls and results so far) and returns short \
                      guidance. Call it before committing to an approach, when stuck or \
                      errors repeat, before changing approach, and before declaring the \
                      task done. `question` is optional: the advisor already sees everything."
            .into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "maxLength": MAX_QUESTION_CHARS,
                    "description": "Optional: what you most want advice on."
                }
            },
            "additionalProperties": false
        }),
        output_schema: None,
        timeout_ms: None,
        examples: vec![
            json!({}),
            json!({"question": "Is my plan for the migration safe?"}),
        ],
    }
}

/// What the consultant sees: the executor's request as sent, plus the
/// in-flight step.
#[derive(Clone, Debug)]
pub struct ConsultRequest {
    pub run_id: String,
    pub tool_call_id: String,
    /// The executor's model.
    pub executor_model: String,
    /// The executor's messages, leading system blocks included.
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    pub question: Option<String>,
    /// Index in `messages` of the current turn's user message, when known.
    pub turn_start: Option<usize>,
    pub step: u32,
}

/// Why a consult produced no advice. The code is what the executor and the
/// host see; it mirrors the Anthropic advisor tool's error codes where one
/// exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsultFailure {
    MaxUsesExceeded,
    PromptTooLong,
    ConsentRequired,
    RateLimited,
    Overloaded,
    TimedOut,
    Cancelled,
    Unavailable(String),
}

impl ConsultFailure {
    pub fn code(&self) -> &'static str {
        match self {
            Self::MaxUsesExceeded => "max_uses_exceeded",
            Self::PromptTooLong => "prompt_too_long",
            Self::ConsentRequired => "advisor_consent_required",
            Self::RateLimited => "too_many_requests",
            Self::Overloaded => "overloaded",
            Self::TimedOut => "execution_time_exceeded",
            Self::Cancelled => "cancelled",
            Self::Unavailable(_) => "unavailable",
        }
    }

    fn message(&self) -> String {
        let text = match self {
            Self::MaxUsesExceeded => "The advisor was already consulted the maximum number of \
                                      times this turn. Continue without advice."
                .to_owned(),
            Self::PromptTooLong => "The conversation is too long for the advisor. Continue \
                                    without advice."
                .to_owned(),
            Self::ConsentRequired => "The advisor needs the owner's consent for this \
                                      workspace. Continue without advice."
                .to_owned(),
            Self::RateLimited | Self::Overloaded => {
                "The advisor is busy. Continue without advice.".to_owned()
            }
            Self::TimedOut => {
                "The advisor did not answer in time. Continue without advice.".to_owned()
            }
            Self::Cancelled => "The consult was cancelled.".to_owned(),
            Self::Unavailable(detail) => {
                format!("The advisor is unavailable ({detail}). Continue without advice.")
            }
        };
        format!("advisor_{}: {text}", self.code())
    }
}

#[derive(Clone, Debug)]
pub struct ConsultReply {
    pub text: String,
    pub advisor_model: String,
    pub advisor_provider: String,
    /// The advisor's output reached its cap.
    pub truncated: bool,
}

/// One consult's result plus the usage it spent, reported even on failure.
/// Each usage item is a `run.usage` payload of the advisor's provider call.
#[derive(Clone, Debug)]
pub struct ConsultOutcome {
    pub result: Result<ConsultReply, ConsultFailure>,
    pub usage: Vec<Value>,
}

#[async_trait]
pub trait Consultant: Send + Sync {
    async fn consult(
        &self,
        request: ConsultRequest,
        cancellation: CancellationToken,
    ) -> ConsultOutcome;
}

/// The `question` argument, trimmed and cut to [`MAX_QUESTION_CHARS`].
pub fn consult_question(call: &ToolCall) -> Option<String> {
    let arguments: Value = serde_json::from_str(&call.arguments_json).ok()?;
    let question = arguments["question"].as_str()?.trim();
    (!question.is_empty()).then(|| question.chars().take(MAX_QUESTION_CHARS).collect())
}

/// The tool result a consult becomes.
pub fn consult_result(outcome: &ConsultOutcome, limits: crate::ToolLimits) -> ToolResult {
    match &outcome.result {
        Ok(reply) => ToolResult {
            ok: true,
            data: Some(json!({
                "advice": reply.text,
                "advisorModel": reply.advisor_model,
                "advisorProvider": reply.advisor_provider,
                "truncated": reply.truncated,
            })),
            model_data: Some(Value::String(reply.text.clone())),
            sources: vec![],
            warnings: vec![],
            truncated: reply.truncated,
            limits,
            summary: Some(format!("Advice from {}", reply.advisor_model)),
            status: None,
            model_content: None,
        },
        Err(failure) => {
            let text = crate::failure_catalog::render(&crate::failure_catalog::failure(
                failure.code(),
                &failure.message(),
                None,
            ));
            ToolResult {
                ok: false,
                data: Some(json!({
                    "failure": {"code": failure.code(), "message": failure.message()},
                    "message": text,
                })),
                model_data: Some(Value::String(text)),
                sources: vec![],
                warnings: vec![],
                truncated: false,
                limits,
                summary: Some(failure.message()),
                status: Some("unavailable".into()),
                model_content: None,
            }
        }
    }
}

/// The registry entry for `advisor`. The run loop intercepts the call when
/// a consultant is configured; reached directly, it refuses.
pub struct AdvisorTool {
    definition: ToolDefinition,
}

impl AdvisorTool {
    pub fn new() -> Self {
        Self {
            definition: advisor_tool_definition(),
        }
    }
}

impl Default for AdvisorTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for AdvisorTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    async fn execute(&self, context: ToolContext, _input: Value) -> Result<ToolResult, CoreError> {
        let outcome = ConsultOutcome {
            result: Err(ConsultFailure::Unavailable(
                "no advisor is configured for this run".into(),
            )),
            usage: vec![],
        };
        Ok(consult_result(&outcome, context.limits))
    }
}

/// Harness-fired consults (ADR 0042 §6), for executors that under-call.
/// All off by default; a host turns them on for weak models.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConsultTriggers {
    /// After this many consecutive failed tool results with no consult in
    /// between, the run consults on its own before the next model call.
    pub failure_streak: Option<u32>,
    /// When the model gives its final answer after a write that no consult
    /// followed, the run consults once and lets the model answer again.
    pub before_finish: bool,
    /// Results of this step carry a reminder when the turn has not consulted
    /// yet (1-based model step).
    pub nudge_step: Option<u32>,
}

pub(crate) const NUDGE_LINE: &str = "Reminder: you have not consulted the advisor in this \
     turn. Call the `advisor` tool before committing to an approach.";
pub(crate) const FAILURE_QUESTION: &str = "Several tool calls in a row failed. What is going \
     wrong, and what should I do differently?";
pub(crate) const FINISH_QUESTION: &str = "I am about to give my final answer. Check the work \
     for mistakes, missing verification or unmet requirements.";

/// Per-run bookkeeping for the triggers.
#[derive(Debug, Default)]
pub(crate) struct ConsultTracker {
    pub consulted: bool,
    pub writes_since_consult: bool,
    pub failure_streak: u32,
    pub forced_failure: bool,
    pub forced_finish: bool,
    pub nudged: bool,
    pub forced_count: u32,
    /// Id of the latest harness-issued call; its consult keeps
    /// [`FORCED_RESERVE_MS`] of the deadline for the model call after it.
    pub forced_id: Option<String>,
}

impl ConsultTracker {
    /// Record one finished call.
    pub fn observe(&mut self, name: &str, effect: Option<&str>, succeeded: bool) {
        if name == ADVISOR_TOOL {
            self.consulted = true;
            self.writes_since_consult = false;
            self.failure_streak = 0;
            return;
        }
        if succeeded {
            self.failure_streak = 0;
            if effect.is_some_and(|effect| effect != "read") {
                self.writes_since_consult = true;
            }
        } else {
            self.failure_streak = self.failure_streak.saturating_add(1);
        }
    }

    pub fn wants_failure_consult(&self, triggers: &ConsultTriggers) -> bool {
        !self.forced_failure
            && triggers
                .failure_streak
                .is_some_and(|streak| self.failure_streak >= streak.max(2))
    }

    pub fn wants_finish_consult(&self, triggers: &ConsultTriggers) -> bool {
        triggers.before_finish && !self.forced_finish && self.writes_since_consult
    }

    pub fn wants_nudge(&self, triggers: &ConsultTriggers, step: u32) -> bool {
        !self.nudged && !self.consulted && triggers.nudge_step.is_some_and(|at| step >= at)
    }

    /// A harness-issued call of the advisor tool. `id` must be unique in
    /// the conversation (the runtime mints it), not only in this run.
    pub fn forced_call(&mut self, id: String, question: &str) -> ToolCall {
        self.forced_count += 1;
        self.forced_id = Some(id.clone());
        ToolCall {
            id,
            name: ADVISOR_TOOL.into(),
            arguments_json: json!({ "question": question }).to_string(),
        }
    }
}

/// Time a harness-fired consult leaves for the model call that follows it,
/// so the review cannot use up what the revised answer needs.
pub(crate) const FORCED_RESERVE_MS: u64 = 60_000;
/// After the deadline cancels a consult, how long it may take to return the
/// usage it already spent.
const DRAIN_MS: u64 = 5_000;

/// Whether the attempt can pay for a harness-fired consult and the model
/// call after it. An exhausted counter fails the whole attempt, so a
/// trigger the budget cannot cover is skipped: it would otherwise turn a
/// finished answer into a failed turn.
pub(crate) fn affords_forced(budget: Option<&ExecutionBudget>) -> bool {
    let Some(budget) = budget else {
        return true;
    };
    let used = budget.snapshot();
    let fits = |used: u64, limit: Option<u64>, need: u64| {
        limit.is_none_or(|limit| used.saturating_add(need) <= limit)
    };
    fits(used.provider_requests, budget.limits.provider_requests, 2)
        && fits(used.tool_calls, budget.limits.tool_calls, 1)
        && budget
            .remaining_ms()
            .is_none_or(|ms| ms >= 2 * FORCED_RESERVE_MS)
}

/// Run one consult within `deadline_ms`. At the deadline the consult is
/// cancelled and still awaited briefly, so usage it already spent (a
/// provider's cleanup flush) is reported rather than lost.
pub(crate) async fn within(
    consult: impl Future<Output = ConsultOutcome>,
    cancellation: &CancellationToken,
    deadline_ms: Option<u64>,
) -> ConsultOutcome {
    let Some(ms) = deadline_ms else {
        return consult.await;
    };
    tokio::pin!(consult);
    if let Ok(outcome) = tokio::time::timeout(Duration::from_millis(ms), &mut consult).await {
        return outcome;
    }
    cancellation.cancel();
    let usage = tokio::time::timeout(Duration::from_millis(DRAIN_MS), &mut consult)
        .await
        .map(|outcome| outcome.usage)
        .unwrap_or_default();
    ConsultOutcome {
        result: Err(ConsultFailure::TimedOut),
        usage,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(arguments: &str) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: ADVISOR_TOOL.into(),
            arguments_json: arguments.into(),
        }
    }

    #[test]
    fn tracker_fires_each_trigger_once_under_its_condition() {
        let triggers = ConsultTriggers {
            failure_streak: Some(3),
            before_finish: true,
            nudge_step: Some(2),
        };
        let mut tracker = ConsultTracker::default();
        assert!(!tracker.wants_nudge(&triggers, 1));
        assert!(tracker.wants_nudge(&triggers, 2));
        for _ in 0..2 {
            tracker.observe("bash", Some("write"), false);
        }
        assert!(!tracker.wants_failure_consult(&triggers));
        tracker.observe("bash", Some("write"), false);
        assert!(tracker.wants_failure_consult(&triggers));
        tracker.observe("edit", Some("write"), true);
        assert!(tracker.wants_finish_consult(&triggers));
        tracker.observe(ADVISOR_TOOL, Some("read"), true);
        assert!(!tracker.wants_finish_consult(&triggers));
        assert!(!tracker.wants_nudge(&triggers, 5));
        let call = tracker.forced_call("advisor_h_test".into(), FINISH_QUESTION);
        assert_eq!(call.name, ADVISOR_TOOL);
        assert_eq!(consult_question(&call).as_deref(), Some(FINISH_QUESTION));
    }

    #[test]
    fn question_is_optional_trimmed_and_capped() {
        assert_eq!(consult_question(&call("{}")), None);
        assert_eq!(consult_question(&call("not json")), None);
        assert_eq!(consult_question(&call(r#"{"question":"   "}"#)), None);
        assert_eq!(
            consult_question(&call(r#"{"question":"  why? "}"#)).as_deref(),
            Some("why?")
        );
        let long = format!(r#"{{"question":"{}"}}"#, "x".repeat(900));
        assert_eq!(
            consult_question(&call(&long)).map(|q| q.chars().count()),
            Some(MAX_QUESTION_CHARS)
        );
    }

    #[test]
    fn failure_becomes_a_failed_result_with_a_stable_code() {
        let outcome = ConsultOutcome {
            result: Err(ConsultFailure::MaxUsesExceeded),
            usage: vec![],
        };
        let result = consult_result(&outcome, crate::ToolLimits::default());
        assert!(!result.ok);
        assert_eq!(
            result.data.as_ref().unwrap()["failure"]["code"],
            "max_uses_exceeded"
        );
    }

    #[test]
    fn reply_becomes_plain_text_for_the_model() {
        let outcome = ConsultOutcome {
            result: Ok(ConsultReply {
                text: "Read the test first.".into(),
                advisor_model: "big".into(),
                advisor_provider: "p".into(),
                truncated: false,
            }),
            usage: vec![],
        };
        let result = consult_result(&outcome, crate::ToolLimits::default());
        assert!(result.ok);
        assert_eq!(
            result.model_data,
            Some(Value::String("Read the test first.".into()))
        );
    }
}
