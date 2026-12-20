//! A reply cut at the output limit before it produced an answer or a tool
//! call gets one rescue pass: its tools, its history, a nudge to act instead
//! of plan, less reasoning and, when the host authorized one, a higher output
//! ceiling. A plain repeat is mostly cut again. A rescue cut again settles
//! the turn as `output_exhausted`.
use super::empty_after_tools::turn_user;
use super::{ChatError, ChatResult, ChatSession, Pass};
use agentkit_contracts::AiModelEffortChannel;
use agentkit_core::{ChatRequest, ReasoningEffort, Terminal};
use agentkit_engine::ExecutionFailure;

/// The failure code of a turn whose length rescue was cut at the output
/// limit again, before it produced an answer.
pub(super) const OUTPUT_EXHAUSTED: &str = "output_exhausted";

const RESCUE_NUDGE: &str = "Your last reply reached the output limit before it produced an answer or a tool call, so nothing from it was kept. Do not plan at length again. Take the next single concrete step now: make one tool call, or give the final answer if you already have it.";

impl ChatSession {
    /// A turn without tools keeps the plain re-ask: the nudge asks for a
    /// tool call it could not make. No step is invented past the turn's
    /// allowance.
    pub(super) fn length_rescue_due(&self, pass: &Pass) -> bool {
        pass.terminal == Terminal::Completed
            && !pass.suspended
            && pass.final_empty
            && pass.finish_reason.as_deref() == Some("length")
            && !self.registry.is_empty()
            && !self.context.cancellation.is_cancelled()
            && !self.context.interruption.is_cancelled()
            && self
                .options
                .max_tool_iterations
                .saturating_sub(pass.iterations)
                >= 1
            && self.rescue_affordable()
    }

    /// The rescue spends a `retries` slot (its boundary) and at least one
    /// provider request. A turn whose budget has no room for both ends as it
    /// would without the rescue, not with `execution_budget_exhausted`.
    fn rescue_affordable(&self) -> bool {
        let Some(budget) = &self.base.request.budget else {
            return true;
        };
        let used = budget.snapshot();
        let room = |limit: Option<u64>, used: u64| limit.is_none_or(|limit| used < limit);
        budget.check().is_ok()
            && room(budget.limits.retries, used.retries)
            && room(budget.limits.provider_requests, used.provider_requests)
    }

    pub(super) async fn length_rescue(&mut self, pass: Pass, passes: u32) -> ChatResult<Pass> {
        self.boundary(
            passes,
            "length_rescue",
            "The model's reply reached the output limit without an answer or a tool call; asking it to take one concrete step.",
        )
        .await?;
        let messages = self.followup(&pass, RESCUE_NUDGE, None).await?;
        let steps = self
            .options
            .max_tool_iterations
            .saturating_sub(pass.iterations);
        // As in the after-tools re-ask: the nudge is a user message, and the
        // quoted-call guard must still see the turn's earlier reads.
        let turn_start = turn_user(&self.base.request.messages);
        // The cut reply committed already; only the rescue's own terminal
        // may finalize the turn once a durable interrupt parks it.
        self.answer_committed = false;
        let registry = self.registry.clone();
        let effort = self.base.request.reasoning_effort;
        self.base.request.reasoning_effort = rescue_effort(&self.base.request);
        // The guard resets the raise when the pass ends, and also when this
        // future is dropped mid-pass.
        let raise = self.provider.budget.as_ref().map(|budget| {
            budget
                .output_raise
                .authorize(self.options.length_rescue_max_output_tokens)
        });
        let next = self
            .run_pass_from(messages, registry, steps, turn_start)
            .await;
        // Only this pass thinks less and may write more; verification passes
        // keep the turn's own settings.
        self.base.request.reasoning_effort = effort;
        drop(raise);
        let mut next = next?;
        if self.output_exhausted(&next) {
            return Err(ChatError::Failure(exhausted_failure()));
        }
        next.tool_calls += pass.tool_calls;
        Ok(next)
    }
}

impl ChatSession {
    /// The rescue pass ended like the pass it rescued: cut at the output
    /// limit before it produced an answer or a tool call. `pass` is the
    /// rescue pass alone, before the rescued pass's calls are added: a rescue
    /// that ran tools settles as before (`empty_response`). A stop or an
    /// interrupt is not this outcome either.
    fn output_exhausted(&self, pass: &Pass) -> bool {
        pass.terminal == Terminal::Completed
            && !pass.suspended
            && pass.final_empty
            && pass.tool_calls == 0
            && pass.finish_reason.as_deref() == Some("length")
            && !self.context.cancellation.is_cancelled()
            && !self.context.interruption.is_cancelled()
    }
}

/// Not retryable: the turn's tool calls ran, and a replay would run them
/// again. The task error reads `output_exhausted: <message>`.
fn exhausted_failure() -> ExecutionFailure {
    ExecutionFailure {
        code: Some(OUTPUT_EXHAUSTED.into()),
        retryable: Some(false),
        ..ExecutionFailure::new(
            "The model reached its output limit again after the length rescue, before it produced an answer or a tool call.",
        )
    }
}

/// Low, the least effort that still thinks. Kept as is when thinking is
/// already off or low. With a profile, only a level it maps and has a channel
/// for: an unmapped one is sent as nothing, which may think more. Without a
/// profile the level goes verbatim on the wire, so an absent one stays absent:
/// a model that takes no effort field rejects the request outright.
fn rescue_effort(request: &ChatRequest) -> Option<ReasoningEffort> {
    let asked = request.reasoning_effort;
    if request.reasoning_off
        || matches!(asked, Some(ReasoningEffort::Minimal | ReasoningEffort::Low))
    {
        return asked;
    }
    let sendable = match &request.profile {
        Some(profile) => {
            profile.reasoning.effort_channel != AiModelEffortChannel::None
                && profile.reasoning.effort_map.low.as_ref().is_some()
        }
        None => asked.is_some(),
    };
    if sendable {
        Some(ReasoningEffort::Low)
    } else {
        asked
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ReasoningEffort::{High, Low, Minimal};
    use agentkit_core::{GENERIC_PROFILE_ID, OPENAI_PROFILE_ID, builtin_profile};
    use std::sync::Arc;

    fn request(profile: Option<&str>, effort: Option<ReasoningEffort>) -> ChatRequest {
        ChatRequest {
            profile: profile.map(|id| Arc::new(builtin_profile(id).unwrap())),
            reasoning_effort: effort,
            ..ChatRequest::default()
        }
    }

    #[test]
    fn a_profile_that_maps_low_gets_low_even_when_absent() {
        assert_eq!(
            rescue_effort(&request(Some(OPENAI_PROFILE_ID), None)),
            Some(Low)
        );
        let high = request(Some(OPENAI_PROFILE_ID), Some(High));
        assert_eq!(rescue_effort(&high), Some(Low));
    }

    #[test]
    fn a_profile_without_an_effort_channel_keeps_the_asked_level() {
        assert_eq!(
            rescue_effort(&request(Some(GENERIC_PROFILE_ID), None)),
            None
        );
        let high = request(Some(GENERIC_PROFILE_ID), Some(High));
        assert_eq!(rescue_effort(&high), Some(High));
    }

    #[test]
    fn thinking_off_or_already_low_is_kept() {
        let mut off = request(None, Some(High));
        off.reasoning_off = true;
        assert_eq!(rescue_effort(&off), Some(High));
        assert_eq!(rescue_effort(&request(None, Some(Minimal))), Some(Minimal));
        assert_eq!(rescue_effort(&request(None, None)), None);
    }
}
