use super::calibration::PromptObservation;
use crate::{ChatError, ChatResult, ExecutionContext};
use agentkit_core::{
    ChatMessage, ChatRequest, CoreError, ModelFacts, ProfileQuery, ToolLane, resolve_profile,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

const FRAMING_HEADROOM: u64 = 256;
const RECOVERY_PROFILE: &str = "qwen4-35b-a3b-openrouter";

#[derive(Clone)]
pub(crate) struct ContextBudget {
    pub(super) window: u64,
    source: &'static str,
    pub(super) reserve: u64,
    explicit_reserve: bool,
    /// The session's calibration factor for this model (roadmap 2.5): the
    /// estimate E is `rho * chars / 4`. 1 until a request has been observed.
    pub(super) rho: f64,
    /// An output ceiling the turn authorized for its current pass (the
    /// length rescue). Shared by the clones of this turn's budget.
    pub(super) output_raise: Arc<OutputRaise>,
}

/// The ceiling a length rescue authorizes for the requests of its pass.
/// Zero means none: requests keep the turn's initial output allowance.
#[derive(Default)]
pub(crate) struct OutputRaise(AtomicU64);

impl OutputRaise {
    /// Authorizes `ceiling` until the returned guard drops. The guard resets
    /// the raise also when the pass's future is dropped (cancelled), so no
    /// later request of the turn inherits it.
    pub(crate) fn authorize(self: &Arc<Self>, ceiling: Option<u64>) -> OutputRaiseGuard {
        self.0.store(ceiling.unwrap_or(0), Ordering::SeqCst);
        OutputRaiseGuard(Arc::clone(self))
    }
    fn ceiling(&self) -> Option<u64> {
        Some(self.0.load(Ordering::SeqCst)).filter(|ceiling| *ceiling > 0)
    }
}

/// Clears an [`OutputRaise`] when dropped.
#[must_use = "the raise is cleared when the guard drops"]
pub(crate) struct OutputRaiseGuard(Arc<OutputRaise>);

impl Drop for OutputRaiseGuard {
    fn drop(&mut self) {
        self.0.0.store(0, Ordering::SeqCst);
    }
}

/// A native connection snapshot binds model metadata independently of live catalogs.
fn frozen_provider_window(payload: &Value, model: &str) -> ChatResult<Option<u64>> {
    let snapshot = &payload["providerSnapshot"];
    if snapshot["model"].as_str() != Some(model) {
        return Ok(None);
    }
    let window = snapshot["connection"]["config"]["models"]
        .as_array()
        .and_then(|models| models.iter().find(|row| row["id"].as_str() == Some(model)))
        .and_then(|row| row.get("context_window_tokens"))
        .filter(|value| !value.is_null());
    window
        .map(|value| {
            value
                .as_u64()
                .filter(|value| *value > 0 && *value <= 9_007_199_254_740_991)
                .ok_or_else(|| ChatError::InvalidProviderContextWindow)
        })
        .transpose()
}

/// The chat's session descriptor with THIS turn's staged `sessionContext`
/// snapshot overlaid — the single place the task payload is allowed to
/// replace the live descriptor, shared by the budget and the context
/// assembly so a turn can never plan against a snapshot the other half
/// rejected. A snapshot outside the descriptor grammar fails with the
/// stable `session_context_invalid` refusal (an explicit null removes the
/// context, exactly as the staged absence means).
pub(crate) async fn effective_session_descriptor(
    context: &ExecutionContext,
    chat_id: &str,
) -> ChatResult<Option<Value>> {
    if let Some(snapshot) = context.task.payload.get("sessionDescriptor") {
        let metadata = json!({"agentkit.session": snapshot});
        return crate::read_session_descriptor(&metadata)
            .map(Some)
            .ok_or_else(|| ChatError::SessionContextInvalid);
    }
    let descriptor = context
        .store
        .get_chat(chat_id)
        .await?
        .and_then(|chat| crate::read_session_descriptor(&chat.metadata));
    let descriptor = match descriptor {
        Some(descriptor) => descriptor,
        None if context.task.payload.get("sessionContext").is_some() => {
            json!({"version":1,"profile":{"id":"frozen"},"createdAt":"1970-01-01T00:00:00.000Z"})
        }
        None => return Ok(None),
    };
    agentkit_sessions::context_window::with_snapshot(
        descriptor,
        context.task.payload.get("sessionContext"),
    )
    .map(Some)
    .ok_or_else(|| ChatError::SessionContextInvalid)
}

/// What the provider-facing history is assembled from (ADR 0017 part 1):
/// the anchored-history policy and the masking thresholds for THIS turn,
/// both resolved exactly once from the staged snapshot.
pub(crate) struct ContextAssembly {
    pub(crate) policy: super::history::HistoryPolicy,
    pub(crate) masking: super::masking::MaskSettings,
    /// The session's `context.autoCompaction` switch, else the profile's
    /// `contextPolicy.autoCompaction`; absent both, the executor's
    /// `auto_compaction` option decides.
    pub(crate) auto_compaction: Option<bool>,
}

/// The frozen session defaults (`turn-runner.ts`): the policy defaults to
/// `transcript` — the native executor always replayed the active-path
/// transcript. Masking (ADR 0034) is on for sessions with its own defaults;
/// it only acts past 80% of the budget. A chat that is not a session
/// assembles as it always did: full replay, no masking.
///
/// `policy` is the turn's profile `contextPolicy`: it fills masking
/// `enabled` and `autoCompaction` only where the descriptor leaves them unset.
pub(crate) async fn resolve_context_assembly(
    context: &ExecutionContext,
    chat_id: &str,
    policy: Option<&agentkit_sessions::ContextPolicy>,
) -> ChatResult<ContextAssembly> {
    let descriptor = effective_session_descriptor(context, chat_id).await?;
    let options = descriptor
        .as_ref()
        .and_then(|descriptor| descriptor.get("context"));
    let masking_options = options.and_then(|context| context.get("masking"));
    let mut masking = super::masking::MaskSettings::resolve(masking_options);
    let masking_set = masking_options
        .and_then(|masking| masking.get("enabled"))
        .is_some_and(Value::is_boolean);
    if !masking_set && let Some(enabled) = policy.and_then(|policy| policy.masking) {
        masking.enabled = enabled;
    }
    Ok(ContextAssembly {
        policy: match options
            .and_then(|context| context.get("policy"))
            .and_then(Value::as_str)
        {
            Some("final_answers") => super::history::HistoryPolicy::FinalAnswers,
            // The descriptor grammar admits only `final_answers`/`transcript`;
            // absent (or a non-session chat) is the frozen default.
            _ => super::history::HistoryPolicy::Transcript,
        },
        masking,
        auto_compaction: options
            .and_then(|context| context.get("autoCompaction"))
            .and_then(Value::as_bool)
            .or_else(|| policy.and_then(|policy| policy.auto_compaction)),
    })
}

impl ContextBudget {
    pub(crate) async fn resolve(
        context: &ExecutionContext,
        chat_id: &str,
        provider: &str,
        model: &str,
    ) -> ChatResult<Option<Self>> {
        let descriptor = effective_session_descriptor(context, chat_id)
            .await?
            .unwrap_or_else(|| json!({}));
        let (window, source) =
            if let Some(snapshot) = context.task.payload.get("contextWindowTokens") {
                (
                    snapshot
                        .as_u64()
                        .filter(|value| *value > 0 && *value <= 9_007_199_254_740_991)
                        .ok_or_else(|| ChatError::InvalidContextWindowSnapshot)?,
                    // A frozen per-turn override is part of the admitted descriptor authority.
                    "descriptor",
                )
            } else if descriptor["context"]["windowTokens"].as_u64().is_none()
                && let Some(window) = frozen_provider_window(&context.task.payload, model)?
            {
                (window, "model")
            } else {
                agentkit_sessions::context_window::resolve(
                    &context.store,
                    &descriptor,
                    Some(provider),
                    Some(model),
                )
                .await?
            };
        let explicit_reserve = descriptor["context"]["reserveTokens"]
            .as_u64()
            .filter(|n| *n > 0);
        let reserve = explicit_reserve.unwrap_or(16384).min(window / 2);
        let rho = context
            .store
            .get_chat(chat_id)
            .await?
            .map_or(1.0, |chat| super::calibration::read(&chat.metadata, model));
        Ok(Some(Self {
            window,
            source,
            reserve,
            explicit_reserve: explicit_reserve.is_some(),
            rho,
            output_raise: Arc::default(),
        }))
    }

    /// B: the window less the reply reserve and the tool definitions, the
    /// room the messages may fill, in uncalibrated `chars / 4` tokens.
    /// The calibrated estimate `E = rho * chars / 4` against that room is the
    /// same test as `chars / 4` against the room divided by `rho`, so the
    /// factor is applied here, once, to `W - R - T_tools`, and every threshold
    /// built on B (masking, compaction) is calibrated with it.
    pub(crate) fn message_budget(&self, tools: &[agentkit_core::ToolDefinition]) -> u64 {
        let tool_tokens = if tools.is_empty() {
            0
        } else {
            chars(&serde_json::to_string(tools).unwrap_or_default()).div_ceil(4)
        };
        self.room_after(tool_tokens)
    }

    fn room_after(&self, tool_tokens: u64) -> u64 {
        let room = self
            .window
            .saturating_sub(self.reserve)
            .saturating_sub(tool_tokens);
        if self.rho == 1.0 {
            room
        } else {
            (room as f64 / self.rho).floor() as u64
        }
    }

    /// The raw estimate of a request: its messages and tool definitions at
    /// `chars / 4`, what calibration compares the provider's count against.
    pub(crate) fn estimate(input: &ChatRequest) -> u64 {
        let messages = input
            .selected_content
            .iter()
            .chain(input.messages.iter())
            .map(message_tokens)
            .sum::<u64>();
        let tools = if input.tools.is_empty() {
            0
        } else {
            chars(&serde_json::to_string(&input.tools).unwrap_or_default()).div_ceil(4)
        };
        messages.saturating_add(tools)
    }

    fn recovery_profile(
        input: &ChatRequest,
        implicit_limit: bool,
        lane: ToolLane,
        provider: &str,
    ) -> bool {
        implicit_limit
            && lane == ToolLane::ChatCompletions
            && input
                .profile
                .as_ref()
                .is_some_and(|profile| profile.id == RECOVERY_PROFILE)
            && resolve_profile(&ProfileQuery {
                provider,
                model: &input.model,
                facts: ModelFacts::default(),
                user_profile: None,
            })
            .is_ok_and(|profile| profile.id == RECOVERY_PROFILE)
    }

    /// Start relief before a large new result reaches the remaining window.
    /// The normal admission check still decides whether any dispatch fits.
    pub(super) fn relief_pressure(
        &self,
        input: &ChatRequest,
        implicit_limit: bool,
        lane: ToolLane,
        provider: &str,
        observed: Option<PromptObservation>,
    ) -> bool {
        if self.explicit_reserve || !Self::recovery_profile(input, implicit_limit, lane, provider) {
            return false;
        }
        let estimated = Self::estimate(input);
        observed
            .filter(|sample| sample.usable_for(estimated))
            .is_some_and(|sample| {
                let reserve = input
                    .profile
                    .as_ref()
                    .map_or(self.reserve, |profile| profile.limits.max_output as u64);
                sample
                    .estimate(estimated)
                    .saturating_add(reserve)
                    .saturating_add(FRAMING_HEADROOM)
                    .saturating_add(1024)
                    > self.window
            })
    }

    pub(crate) fn admit(
        &self,
        input: &mut ChatRequest,
        request_id: String,
        implicit_limit: bool,
        lane: ToolLane,
        provider: &str,
        observed: Option<PromptObservation>,
    ) -> Result<Value, CoreError> {
        if input
            .max_output_tokens
            .is_some_and(|value| value == 0 || value > 9_007_199_254_740_991)
        {
            return Err(CoreError::new(
                "invalid_max_output_tokens",
                "maxOutputTokens must be a positive safe integer.",
            ));
        }
        let messages = input
            .selected_content
            .iter()
            .chain(input.messages.iter())
            .map(message_tokens)
            .sum::<u64>();
        let tools = if input.tools.is_empty() {
            0
        } else {
            let serialized = serde_json::to_string(&input.tools).map_err(|_| {
                CoreError::new("context_invalid", "Cannot estimate tool definitions.")
            })?;
            chars(&serialized).div_ceil(4)
        };
        let estimated = messages.saturating_add(tools);
        let mut reserve = self.reserve;
        let mut extra = 0;
        let qualified = Self::recovery_profile(input, implicit_limit, lane, provider);
        let observed = observed.filter(|sample| qualified && sample.usable_for(estimated));
        let observed_estimate = observed.map(|sample| sample.estimate(estimated));
        let observed_overflow = observed_estimate.is_some_and(|tokens| {
            tokens
                .saturating_add(FRAMING_HEADROOM)
                .saturating_add(self.reserve)
                > self.window
        });
        if qualified
            && (estimated > self.window.saturating_sub(reserve) || observed_overflow)
            && let Some(sample) = observed
            && let Some((profile_reserve, margin)) =
                self.profile_reply_budget(input, estimated, sample)
        {
            reserve = profile_reserve;
            extra = margin;
        }
        if reserve == self.reserve && observed_overflow {
            return Err(CoreError::new(
                "context_overflow",
                &format!(
                    "The usage-adjusted prompt estimate of about {} tokens has insufficient reply room in the {}-token window. Shorten the request or compact the session.",
                    observed_estimate.unwrap_or(estimated),
                    self.window
                ),
            ));
        }
        let budget = self.window as i128 - reserve as i128 - tools as i128 - extra as i128;
        let available = self.window.saturating_sub(estimated).saturating_sub(extra);
        let allowance = input
            .max_output_tokens
            .unwrap_or(reserve)
            .min(reserve)
            .min(available);
        if i128::from(messages) > budget || allowance == 0 {
            return Err(CoreError::new(
                "context_overflow",
                &format!(
                    "The current request needs about {messages} message tokens but only {budget} fit in the {}-token window after the reply reserve, tool definitions and run content. Shorten the request or compact the session.",
                    self.window
                ),
            ));
        }
        let forwards_limit = input.max_output_tokens.is_some() || implicit_limit;
        // The raise must fit what the server will count, not the raw
        // chars/4 estimate: charge calibration and any observed usage.
        let calibrated = ((estimated as f64) * self.rho.max(1.0)).ceil() as u64;
        let prompt = calibrated.max(observed_estimate.unwrap_or(0));
        let room = self.window.saturating_sub(prompt).saturating_sub(extra);
        let raised = forwards_limit
            .then(|| self.raised_output(input, allowance, room))
            .flatten();
        let output = raised.unwrap_or(allowance);
        if forwards_limit {
            input.max_output_tokens = Some(output);
        }
        let mut admission = json!({"requestId": request_id, "windowTokens": self.window, "windowSource": self.source,
            "reserveTokens": reserve, "toolTokens": tools, "extraTokens": extra,
            "estimatedInputTokens": estimated, "budgetTokens": budget as i64,
            // Extra key (the event data keeps unknown keys): how the request
            // divides across prompt segments, for the host's context details.
            "composition": composition(input)});
        if forwards_limit {
            admission["maxOutputTokens"] = output.into();
        }
        if let (Some(_), Some(ceiling)) = (raised, self.output_raise.ceiling()) {
            admission["initialOutputTokens"] = allowance.into();
            admission["authorizedOutputTokens"] = ceiling.into();
        }
        if reserve != self.reserve {
            admission["requestedReserveTokens"] = self.reserve.into();
            admission["replyBudgetReason"] = "profile_output_ceiling".into();
            admission["observedPromptTokens"] = observed.map(|sample| sample.actual).into();
        }
        Ok(admission)
    }

    /// The output a length rescue may ask for above the initial allowance:
    /// up to its authorized ceiling, the model profile's output limit when
    /// the request has a profile that states one, and the window left
    /// (`room`) after the calibrated prompt and framing. Without a known
    /// profile limit the raise is bounded by the host's ceiling and the
    /// window only. `None` when nothing is authorized or no more fits. Only a
    /// request that forwards a limit is raised: without one the cut was the
    /// provider's own default.
    fn raised_output(&self, input: &ChatRequest, allowance: u64, room: u64) -> Option<u64> {
        let ceiling = self.output_raise.ceiling()?;
        let model_limit = input
            .profile
            .as_ref()
            .map(|profile| profile.limits.max_output)
            .filter(|limit| *limit >= 1.0 && limit.fract() == 0.0)
            .map_or(u64::MAX, |limit| limit as u64);
        let raised = ceiling
            .min(model_limit)
            .min(room.saturating_sub(FRAMING_HEADROOM));
        (raised > allowance).then_some(raised)
    }

    /// Keep a complete near-limit request by honoring the smaller model-profile
    /// output ceiling when the generic reply reserve would refuse admission.
    /// Keep explicit session reserves authoritative. Charge undercount
    /// calibration and wire framing headroom before admitting the request.
    fn profile_reply_budget(
        &self,
        input: &ChatRequest,
        estimated: u64,
        observed: PromptObservation,
    ) -> Option<(u64, u64)> {
        if self.explicit_reserve {
            return None;
        }
        let profile = input.profile.as_ref()?;
        let ceiling = profile.limits.max_output;
        if !(1.0..(self.reserve as f64)).contains(&ceiling) || ceiling.fract() != 0.0 {
            return None;
        }
        let reserve = ceiling as u64;
        // An explicitly requested cap or provider default above this limit
        // keeps the existing overflow behavior instead of silently shrinking.
        if input
            .max_output_tokens
            .is_some_and(|output| output > reserve)
        {
            return None;
        }
        let calibrated = (estimated as f64 * self.rho.max(1.0)).ceil() as u64;
        // The estimate excludes Chat Completions message framing and template
        // overhead; keep additional room even with no calibration samples.
        let margin = calibrated
            .max(observed.estimate(estimated))
            .saturating_sub(estimated)
            .saturating_add(FRAMING_HEADROOM);
        (estimated.saturating_add(margin).saturating_add(reserve) <= self.window)
            .then_some((reserve, margin))
    }
}

/// Where a request's tokens go, by prompt segment, at `chars / 4`. The host
/// scales these against the provider's own count; they say how the request is
/// divided, not how big it is. Tagged system blocks are the system prompt
/// (S2), project rules (S3) and core memory (S4); selected content that is not
/// tagged is managed instructions and skills; everything else is the
/// conversation.
pub(crate) fn composition(input: &ChatRequest) -> Value {
    let mut system = 0u64;
    let mut rules = 0u64;
    let mut memory = 0u64;
    let mut selected = 0u64;
    let mut messages = 0u64;
    let mut place = |message: &ChatMessage, rest: &mut u64| {
        let tokens = message_tokens(message);
        match agentkit_core::segment_of(message) {
            Some(agentkit_core::Segment::System) => system += tokens,
            Some(agentkit_core::Segment::Rules) => rules += tokens,
            Some(agentkit_core::Segment::Memory) => memory += tokens,
            _ => *rest += tokens,
        }
    };
    for message in &input.selected_content {
        place(message, &mut selected);
    }
    for message in &input.messages {
        place(message, &mut messages);
    }
    let tool_tokens = |tool: &agentkit_core::ToolDefinition| {
        chars(&serde_json::to_string(tool).unwrap_or_default()).div_ceil(4)
    };
    let is_mcp = |tool: &&agentkit_core::ToolDefinition| {
        tool.name.starts_with("mcp.") || tool.name.starts_with("mcp__")
    };
    let tools: u64 = input.tools.iter().map(tool_tokens).sum();
    let mcp: Vec<&agentkit_core::ToolDefinition> = input.tools.iter().filter(is_mcp).collect();
    json!({
        "tools": {
            "tokens": tools,
            "count": input.tools.len(),
            "mcpTokens": mcp.iter().copied().map(tool_tokens).sum::<u64>(),
            "mcpCount": mcp.len(),
        },
        "system": system,
        "rules": rules,
        "memory": memory,
        "selected": selected,
        "messages": messages,
        "estimatedInputTokens": tools + system + rules + memory + selected + messages,
    })
}

fn chars(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}
pub(super) fn message_tokens(message: &ChatMessage) -> u64 {
    let content = match &message.content {
        Value::String(text) => chars(text),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part["type"].as_str() {
                Some("text") => part["text"].as_str().map(chars).unwrap_or(0),
                Some("image") => 4800,
                _ => part["data"].as_str().map(chars).unwrap_or(0),
            })
            .sum(),
        other => chars(&other.to_string()),
    };
    // Reasoning a profile sends back rides on the assistant message's
    // metadata and is part of the request, so it counts.
    let reasoning = message
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(agentkit_core::REASONING_METADATA_KEY))
        .and_then(Value::as_str)
        .map_or(0, chars);
    (content
        + reasoning
        + message
            .tool_calls
            .iter()
            .map(|call| chars(&call.name) + chars(&call.arguments_json))
            .sum::<u64>())
    .div_ceil(4)
}

#[cfg(test)]
mod tests;
