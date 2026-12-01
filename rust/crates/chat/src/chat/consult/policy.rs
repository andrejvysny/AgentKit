//! The frozen `advisor` payload object (ADR 0042 §7) and the executor's
//! prompt block per profile.

use agentkit_core::ConsultTriggers;
use serde_json::Value;

pub const DEFAULT_MAX_USES_PER_TURN: u32 = 3;
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 2_048;
const MIN_OUTPUT_TOKENS: u64 = 1_024;
const MAX_OUTPUT_TOKENS: u64 = 16_384;
const MAX_USES_CEILING: u32 = 10;
const DEFAULT_CONTEXT_TOKENS: u64 = 200_000;

/// How the executor is told to use the advisor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvisorProfile {
    /// Timing and weighting guidance only.
    Standard,
    /// Standard plus: consult before the first state-changing call. Meant
    /// for coding with executors that under-call.
    Strict,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AdvisorPolicy {
    pub model: String,
    pub provider_id: Option<String>,
    pub provider_snapshot: Option<Value>,
    pub max_uses_per_turn: u32,
    pub max_output_tokens: u64,
    /// The advisor model's context window; a longer prompt is refused with
    /// `prompt_too_long` instead of being cut silently.
    pub context_tokens: u64,
    pub profile: AdvisorProfile,
    pub triggers: ConsultTriggers,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("advisor.model is required")]
    MissingModel,
    #[error("advisor.providerSnapshot.model must equal advisor.model")]
    SnapshotModelMismatch,
    #[error("advisor.profile must be \"standard\" or \"strict\"")]
    UnknownProfile,
    #[error("advisor must be an object")]
    NotAnObject,
}

impl AdvisorPolicy {
    /// The payload's `advisor` value. `None` (absent or null) means no
    /// advisor for this turn.
    pub fn from_payload(payload: &Value) -> Result<Option<Self>, PolicyError> {
        match payload.get("advisor") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Object(_)) => Self::parse(&payload["advisor"]).map(Some),
            Some(_) => Err(PolicyError::NotAnObject),
        }
    }

    fn parse(value: &Value) -> Result<Self, PolicyError> {
        let model = value["model"]
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or(PolicyError::MissingModel)?
            .to_owned();
        let provider_snapshot = value
            .get("providerSnapshot")
            .filter(|snapshot| snapshot.is_object())
            .cloned();
        if let Some(snapshot) = &provider_snapshot
            && snapshot["model"].as_str() != Some(model.as_str())
        {
            return Err(PolicyError::SnapshotModelMismatch);
        }
        let profile = match value["profile"].as_str() {
            None | Some("standard") => AdvisorProfile::Standard,
            Some("strict") => AdvisorProfile::Strict,
            Some(_) => return Err(PolicyError::UnknownProfile),
        };
        let number = |key: &str| value[key].as_u64();
        let triggers = &value["triggers"];
        Ok(Self {
            model,
            provider_id: value["providerId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            provider_snapshot,
            max_uses_per_turn: number("maxUsesPerTurn")
                .map_or(DEFAULT_MAX_USES_PER_TURN, |uses| {
                    u32::try_from(uses).unwrap_or(MAX_USES_CEILING)
                })
                .clamp(1, MAX_USES_CEILING),
            max_output_tokens: number("maxOutputTokens")
                .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS)
                .clamp(MIN_OUTPUT_TOKENS, MAX_OUTPUT_TOKENS),
            context_tokens: number("contextTokens")
                .filter(|tokens| *tokens >= 8_192)
                .unwrap_or(DEFAULT_CONTEXT_TOKENS),
            profile,
            triggers: ConsultTriggers {
                failure_streak: triggers["failureStreak"]
                    .as_u64()
                    .and_then(|streak| u32::try_from(streak).ok())
                    .map(|streak| streak.max(2)),
                before_finish: triggers["beforeFinish"].as_bool().unwrap_or(false),
                nudge_step: triggers["nudgeStep"]
                    .as_u64()
                    .and_then(|step| u32::try_from(step).ok())
                    .filter(|step| *step >= 1),
            },
        })
    }

    /// The soft length the advisor is asked to keep: about 80 % of what its
    /// output cap allows, at roughly 0.75 words per token, thinking aside.
    pub fn word_limit(&self) -> u64 {
        (self.max_output_tokens * 3 / 8).clamp(120, 600)
    }
}

const STANDARD_BLOCK: &str = "# Advisor\n\
You have an `advisor` tool backed by a stronger model. It takes no required parameters: it \
reads this whole conversation (your instructions, every tool call and result) and returns \
short guidance. An optional `question` says what you most want advice on.\n\n\
Call the advisor BEFORE substantive work: after a few orientation reads, but before writing, \
editing or committing to an interpretation. Also call it when you believe the task is done \
(after making the result durable), when you are stuck or errors repeat, and before changing \
approach. On tasks longer than a few steps, call it at least once before committing to an \
approach and once before declaring done. Simple questions and lookups need no advisor.\n\n\
Give the advice serious weight. If a step it suggests fails when you try it, or you have \
direct evidence that contradicts a specific claim (the file says X, the test shows Y), adapt. \
If your evidence and the advice conflict, call the advisor once more and say what you found, \
instead of silently switching.";

const STRICT_RULE: &str = "\n\nRule: your first write, edit or state-changing command of a \
task must come after an advisor call in this or an earlier step. Reading, listing and \
searching do not count.";

/// The system-prompt block that teaches the executor the advisor.
pub fn executor_prompt_block(profile: AdvisorProfile) -> String {
    match profile {
        AdvisorProfile::Standard => STANDARD_BLOCK.to_owned(),
        AdvisorProfile::Strict => format!("{STANDARD_BLOCK}{STRICT_RULE}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn absent_or_null_means_no_advisor() {
        assert_eq!(AdvisorPolicy::from_payload(&json!({})), Ok(None));
        assert_eq!(
            AdvisorPolicy::from_payload(&json!({"advisor": null})),
            Ok(None)
        );
        assert_eq!(
            AdvisorPolicy::from_payload(&json!({"advisor": "big"})),
            Err(PolicyError::NotAnObject)
        );
    }

    #[test]
    fn defaults_and_clamps() {
        let policy = AdvisorPolicy::from_payload(&json!({"advisor": {
            "model": "big", "maxUsesPerTurn": 99, "maxOutputTokens": 10,
            "triggers": {"failureStreak": 1, "beforeFinish": true, "nudgeStep": 0}
        }}))
        .unwrap()
        .unwrap();
        assert_eq!(policy.max_uses_per_turn, 10);
        assert_eq!(policy.max_output_tokens, 1_024);
        assert_eq!(policy.context_tokens, 200_000);
        assert_eq!(policy.profile, AdvisorProfile::Standard);
        assert_eq!(policy.triggers.failure_streak, Some(2));
        assert!(policy.triggers.before_finish);
        assert_eq!(policy.triggers.nudge_step, None);
        let plain = AdvisorPolicy::from_payload(&json!({"advisor": {"model": "big"}}))
            .unwrap()
            .unwrap();
        assert_eq!(plain.max_uses_per_turn, DEFAULT_MAX_USES_PER_TURN);
        assert_eq!(plain.max_output_tokens, DEFAULT_MAX_OUTPUT_TOKENS);
        assert_eq!(plain.triggers, ConsultTriggers::default());
    }

    #[test]
    fn invalid_objects_are_refused() {
        assert_eq!(
            AdvisorPolicy::from_payload(&json!({"advisor": {"model": " "}})),
            Err(PolicyError::MissingModel)
        );
        assert_eq!(
            AdvisorPolicy::from_payload(&json!({"advisor": {"model": "big",
                "providerSnapshot": {"model": "other"}}})),
            Err(PolicyError::SnapshotModelMismatch)
        );
        assert_eq!(
            AdvisorPolicy::from_payload(&json!({"advisor": {"model": "big", "profile": "loud"}})),
            Err(PolicyError::UnknownProfile)
        );
    }

    #[test]
    fn strict_adds_the_first_write_rule() {
        assert!(!executor_prompt_block(AdvisorProfile::Standard).contains("Rule:"));
        assert!(executor_prompt_block(AdvisorProfile::Strict).contains("Rule:"));
    }
}
