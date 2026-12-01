//! Advisor consult for chat and session turns (ADR 0042). The host freezes
//! an `advisor` object into the turn payload; the executor then offers the
//! `advisor` tool, adds the prompt block of the chosen profile to the system
//! text, and answers each call with one tool-less inference on the advisor's
//! provider. The advisor's spend is authorized and recorded through the same
//! usage port as the executor's, under the advisor's own provider and model.

mod attach;
mod policy;
mod render;

pub(in crate::chat) use attach::{Turn, attach, consultant, triggers, with_prompt_block};

pub use policy::{
    AdvisorPolicy, AdvisorProfile, DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_MAX_USES_PER_TURN,
    PolicyError, executor_prompt_block,
};

use crate::{ExecutionContext, UsageAuthorizer};
use agentkit_core::{
    ADVISOR_TOOL, ChatMessage, ChatProvider, ChatRequest, ConsultFailure, ConsultOutcome,
    ConsultReply, ConsultRequest, Consultant, RunOptions, Terminal, ToolRegistry,
};
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// One consult may take this long, provider retries included.
const CONSULT_TIMEOUT: Duration = Duration::from_secs(180);

/// The turn's consultant: the advisor's provider and the frozen policy.
pub struct ChatConsultant {
    pub(crate) context: ExecutionContext,
    pub(crate) chat_id: String,
    pub(crate) provider: Arc<dyn ChatProvider>,
    pub(crate) policy: AdvisorPolicy,
    pub(crate) usage: Option<Arc<dyn UsageAuthorizer>>,
    pub(crate) usage_timeout_ms: u64,
    /// The turn's dispatch check; the consult sends the same transcript.
    pub(crate) guard: Arc<dyn agentkit_core::DispatchGuard>,
}

#[async_trait]
impl Consultant for ChatConsultant {
    async fn consult(
        &self,
        request: ConsultRequest,
        cancellation: CancellationToken,
    ) -> ConsultOutcome {
        let refused = |failure| ConsultOutcome {
            result: Err(failure),
            usage: vec![],
        };
        if consults_this_turn(&request) >= self.policy.max_uses_per_turn {
            return refused(ConsultFailure::MaxUsesExceeded);
        }
        let messages = render::advisor_messages(&request, self.policy.word_limit());
        let estimate = render::estimate_tokens(&messages);
        if estimate + self.policy.max_output_tokens > self.policy.context_tokens {
            return refused(ConsultFailure::PromptTooLong);
        }
        if let Err(failure) = self.authorize(&request, estimate).await {
            return refused(failure);
        }
        self.infer(&request, messages, cancellation).await
    }
}

impl ChatConsultant {
    async fn authorize(
        &self,
        request: &ConsultRequest,
        estimate: u64,
    ) -> Result<(), ConsultFailure> {
        let Some(usage) = &self.usage else {
            return Ok(());
        };
        let body = json!({
            "runId": request.run_id,
            "taskId": self.context.task.task_id,
            "chatId": self.chat_id,
            "providerId": self.provider.id(),
            "model": self.policy.model,
            "role": "advisor",
            "estimatedPromptTokens": estimate,
            "estimatedOutputTokens": self.policy.max_output_tokens,
        });
        super::hooks::bounded(
            usage.authorize(&request.run_id, &body),
            self.context.cancellation.clone(),
            self.usage_timeout_ms,
            "usage.authorize",
        )
        .await
        .map_err(|error| ConsultFailure::Unavailable(format!("usage not authorized: {error}")))
    }

    async fn infer(
        &self,
        request: &ConsultRequest,
        messages: Vec<ChatMessage>,
        cancellation: CancellationToken,
    ) -> ConsultOutcome {
        let run_id = format!("{}:advisor:{}", request.run_id, request.tool_call_id);
        let options = RunOptions {
            request: ChatRequest {
                run_id: run_id.clone(),
                model: self.policy.model.clone(),
                messages,
                max_output_tokens: Some(self.policy.max_output_tokens),
                runtime: Some(self.context.runtime.clone()),
                request_guard: Some(self.guard.clone()),
                ..ChatRequest::default()
            },
            run_id: Some(run_id),
            max_tool_iterations: 1,
            cancellation: cancellation.clone(),
            runtime: self.context.runtime.clone(),
            ..RunOptions::default()
        };
        let mut handle = agentkit_core::run_chat(
            options,
            self.provider.clone(),
            Arc::new(ToolRegistry::new()),
        );
        let collected = collect(&mut handle, CONSULT_TIMEOUT).await;
        let usage = collected
            .usage
            .into_iter()
            .map(|mut item| {
                item["providerId"] = self.provider.id().into();
                item
            })
            .collect::<Vec<_>>();
        if let Some(failure) = collected.failure {
            cancellation.cancel();
            handle.result.abort();
            return ConsultOutcome {
                result: Err(failure),
                usage,
            };
        }
        let result = match handle.result.await {
            Ok(result) if result.terminal == Terminal::Completed => {
                self.reply(&result.appended_messages, &collected.finish)
            }
            Ok(result) if result.terminal == Terminal::Cancelled => Err(ConsultFailure::Cancelled),
            Ok(_) => Err(classify(collected.error_code.as_deref())),
            Err(_) => Err(ConsultFailure::Unavailable("advisor run panicked".into())),
        };
        ConsultOutcome { result, usage }
    }

    fn reply(
        &self,
        appended: &[ChatMessage],
        finish: &str,
    ) -> Result<ConsultReply, ConsultFailure> {
        let mut text = appended
            .iter()
            .rev()
            .find(|message| message.role == "assistant")
            .map(|message| super::hooks::message_text(&message.content))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if text.is_empty() {
            return Err(ConsultFailure::Unavailable(
                "the advisor returned no text".into(),
            ));
        }
        let truncated = matches!(finish, "length" | "incomplete");
        if truncated {
            text.push_str(&format!(
                "\n[Advisor output truncated at max_tokens={}.]",
                self.policy.max_output_tokens
            ));
        }
        Ok(ConsultReply {
            text,
            advisor_model: self.policy.model.clone(),
            advisor_provider: self.provider.id().to_owned(),
            truncated,
        })
    }
}

/// The registry with the `advisor` tool added. The registry is normally
/// this turn's own; a shared one is handed back unchanged as the error.
fn with_advisor_tool(
    mut registry: Arc<ToolRegistry>,
) -> Result<Arc<ToolRegistry>, Arc<ToolRegistry>> {
    if registry.get(ADVISOR_TOOL).is_some() {
        return Ok(registry);
    }
    match Arc::get_mut(&mut registry) {
        Some(owned) => match owned.register(Arc::new(agentkit_core::AdvisorTool::new())) {
            Ok(()) => Ok(registry),
            Err(_) => Err(registry),
        },
        None => Err(registry),
    }
}

/// Advisor consults of the current turn that already have a result,
/// counted by occurrence: a resumed attempt counts the consults its earlier
/// attempt finished, a consult made through `tool_call` counts, and a call
/// id a provider reuses in a later step counts again. The pending call has
/// no result yet, so it is not counted.
fn consults_this_turn(request: &ConsultRequest) -> u32 {
    let start = request.turn_start.unwrap_or_else(|| {
        request
            .messages
            .iter()
            .rposition(|message| message.role == "user")
            .unwrap_or(0)
    });
    let mut open: std::collections::HashMap<&str, bool> = std::collections::HashMap::new();
    let mut count = 0;
    for message in &request.messages[start.min(request.messages.len())..] {
        if message.role == "tool" {
            let answered = message
                .tool_call_id
                .as_deref()
                .and_then(|id| open.remove(id));
            if answered == Some(true) {
                count += 1;
            }
            continue;
        }
        for call in &message.tool_calls {
            open.insert(call.id.as_str(), is_advisor_call(call));
        }
    }
    count
}

/// A direct `advisor` call, or one made through the deferred `tool_call`.
fn is_advisor_call(call: &agentkit_core::ToolCall) -> bool {
    if call.name == ADVISOR_TOOL {
        return true;
    }
    call.name == agentkit_core::TOOL_CALL
        && serde_json::from_str::<Value>(&call.arguments_json)
            .is_ok_and(|args| args["name"] == ADVISOR_TOOL)
}

struct Collected {
    usage: Vec<Value>,
    finish: String,
    error_code: Option<String>,
    failure: Option<ConsultFailure>,
}

async fn collect(handle: &mut agentkit_core::RunHandle, timeout: Duration) -> Collected {
    let mut collected = Collected {
        usage: vec![],
        finish: String::new(),
        error_code: None,
        failure: None,
    };
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let event = match tokio::time::timeout_at(deadline, handle.events.next()).await {
            Ok(Some(event)) => event,
            Ok(None) => break,
            Err(_) => {
                collected.failure = Some(ConsultFailure::TimedOut);
                break;
            }
        };
        let Ok(value) = serde_json::to_value(event) else {
            continue;
        };
        match value["type"].as_str() {
            Some("run.usage") => collected.usage.push(value["data"].clone()),
            Some("run.completed") => {
                collected.finish = value["data"]["finishReason"]
                    .as_str()
                    .unwrap_or_default()
                    .into();
            }
            Some("run.failed") => {
                collected.error_code = value["data"]["errorCode"].as_str().map(str::to_owned);
            }
            _ => {}
        }
    }
    collected
}

/// A provider failure as the executor's failure code.
fn classify(code: Option<&str>) -> ConsultFailure {
    let code = code.unwrap_or("provider_error");
    let lower = code.to_ascii_lowercase();
    if lower.contains("rate") || lower.contains("429") || lower.contains("too_many") {
        ConsultFailure::RateLimited
    } else if lower.contains("overload") || lower.contains("529") || lower.contains("unavailable") {
        ConsultFailure::Overloaded
    } else if lower.contains("context") || lower.contains("too_long") || lower.contains("length") {
        ConsultFailure::PromptTooLong
    } else if lower.contains("timeout") {
        ConsultFailure::TimedOut
    } else {
        ConsultFailure::Unavailable(code.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentkit_core::ToolCall;

    fn advisor_call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: ADVISOR_TOOL.into(),
            arguments_json: "{}".into(),
        }
    }

    #[test]
    fn only_answered_consults_of_this_turn_count() {
        let mut earlier = ChatMessage::text("assistant", "");
        earlier.tool_calls = vec![advisor_call("old")];
        let mut old_result = ChatMessage::text("tool", "advice");
        old_result.tool_call_id = Some("old".into());
        let mut step = ChatMessage::text("assistant", "");
        step.tool_calls = vec![advisor_call("a1"), advisor_call("now")];
        let mut a1 = ChatMessage::text("tool", "advice");
        a1.tool_call_id = Some("a1".into());
        let request = ConsultRequest {
            run_id: "r".into(),
            tool_call_id: "now".into(),
            executor_model: "m".into(),
            messages: vec![
                ChatMessage::text("user", "first turn"),
                earlier,
                old_result,
                ChatMessage::text("user", "second turn"),
                step,
                a1,
            ],
            tools: vec![],
            question: None,
            turn_start: None,
            step: 1,
        };
        assert_eq!(consults_this_turn(&request), 1);
    }

    fn answered(id: &str) -> ChatMessage {
        let mut result = ChatMessage::text("tool", "advice");
        result.tool_call_id = Some(id.into());
        result
    }

    fn step(calls: Vec<ToolCall>) -> ChatMessage {
        let mut message = ChatMessage::text("assistant", "");
        message.tool_calls = calls;
        message
    }

    #[test]
    fn wrapped_consults_and_reused_ids_count_by_occurrence() {
        let wrapped = ToolCall {
            id: "w".into(),
            name: agentkit_core::TOOL_CALL.into(),
            arguments_json: r#"{"name":"advisor","arguments":{}}"#.into(),
        };
        let other = ToolCall {
            id: "x".into(),
            name: agentkit_core::TOOL_CALL.into(),
            arguments_json: r#"{"name":"read_file","arguments":{}}"#.into(),
        };
        // A local model that names every call `call_0`.
        let request = ConsultRequest {
            run_id: "r".into(),
            tool_call_id: "call_0".into(),
            executor_model: "m".into(),
            messages: vec![
                ChatMessage::text("user", "go"),
                step(vec![advisor_call("call_0")]),
                answered("call_0"),
                step(vec![wrapped, other]),
                answered("w"),
                answered("x"),
                step(vec![advisor_call("call_0")]),
                answered("call_0"),
                step(vec![advisor_call("call_0")]),
            ],
            tools: vec![],
            question: None,
            turn_start: None,
            step: 4,
        };
        assert_eq!(consults_this_turn(&request), 3);
    }

    #[test]
    fn provider_failures_map_to_stable_codes() {
        assert_eq!(classify(Some("rate_limited")), ConsultFailure::RateLimited);
        assert_eq!(
            classify(Some("provider_overloaded")),
            ConsultFailure::Overloaded
        );
        assert_eq!(
            classify(Some("context_length_exceeded")),
            ConsultFailure::PromptTooLong
        );
        assert_eq!(
            classify(Some("auth_failed")),
            ConsultFailure::Unavailable("auth_failed".into())
        );
    }
}
