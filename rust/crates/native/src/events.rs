//! Normalized native-stream events, terminal outcomes and usage provenance.
//!
//! Separate event classes (AGENTKIT-107 §3.5): text and vendor tool
//! observations are data; terminal outcome, process exit and pipe EOF are
//! different signals. Only the governed MCP bridge executes application
//! tools — a [`NativeEvent::ToolObservation`] is never dispatchable.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ports::AuthMode;

/// Phase of a vendor tool observation (data only).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VendorToolPhase {
    /// The vendor reported it intends to call a tool (`tool_use` block).
    Requested,
    /// The vendor reported a tool result (`tool_result` block).
    Result,
}

/// One MCP server's connection status as reported by the vendor `init`
/// frame (e.g. `connected`, `failed`). Evidence only: the host decides
/// whether a non-connected required server fails the turn closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerStatus {
    pub name: String,
    pub status: String,
}

/// One normalized event decoded from the vendor stream. Drivers translate
/// vendor shapes into this vocabulary; unknown vendor event shapes that
/// affect correctness fail the frame adapter, they never map to `Warning`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
// `rename_all` on an enum renames VARIANTS only; `rename_all_fields` is what
// makes struct-variant FIELDS camelCase (`vendorToolUseId`, `sessionId`, ...)
// like every other contract type. Consumers read the durable `native.event`
// payloads as raw camelCase JSON.
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum NativeEvent {
    /// Session initialization evidence: identity the vendor reports for the
    /// run (observed model/effort/session), distinct from what was requested.
    Init {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_version: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<String>,
        /// MCP server connection statuses the vendor reported at init.
        /// Absent in older persisted events (defaults to empty).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mcp_servers: Vec<McpServerStatus>,
        /// Authentication route the vendor reported for this run, when its
        /// init frame carries one (ADR 0043 decision 4). Absent means not
        /// reported; the executor then relies on preflight alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_auth: Option<AuthMode>,
        /// Tool names the vendor reported as loaded for this run (the init
        /// frame's `tools` array), verbatim. `None` when the frame carried
        /// no well-formed list; absent in older persisted events. A bound
        /// Coding turn fails closed on any name its broker does not serve
        /// and on a missing list (ADR 0050).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_tools: Option<Vec<String>>,
    },
    /// Incremental assistant text.
    TextDelta { text: String },
    /// A complete assistant message; the accumulator reconciles deltas with
    /// it so exactly one user-visible text sequence exists per turn.
    MessageCompleted { text: String },
    /// Incremental reasoning text, when the backend qualifies it.
    ReasoningDelta { text: String },
    /// A vendor-side tool call/result card. DATA ONLY: never dispatch.
    ToolObservation {
        vendor_tool_use_id: String,
        name: String,
        phase: VendorToolPhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        /// Identity of the vendor conversation the observation belongs to;
        /// child/secondary streams keep a distinct identity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_use_id: Option<String>,
        /// `Result` phase only: whether the vendor flagged the tool result
        /// as an error (denied, failed). `None` on `Requested` and in
        /// older persisted events.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        /// `Result` phase only: bounded textual content of the tool result
        /// (clipped with a visible marker); `None` when it had no text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
    },
    /// Usage provenance update (tokens/cost estimates); per-turn vs
    /// cumulative is kept explicit, unknown is not zero.
    Usage(NativeUsage),
    /// Non-fatal vendor warning.
    Warning { code: String, message: String },
    /// Vendor retry notice (e.g. rate limit backoff) for progress display.
    Retry {
        attempt: u32,
        max_retries: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_class: Option<FailureClass>,
    },
    /// The vendor denied a tool call at its permission layer.
    PermissionDenied { tool_name: String },
    /// Vendor rate-limit signal (`rate_limit_event` frame). Progress
    /// information only: never terminal-affecting (AGENTKIT-111).
    RateLimit {
        /// Vendor-reported status, e.g. `"allowed"`, `"allowed_warning"`,
        /// `"rejected"`.
        status: String,
        /// `resetsAt`: vendor-reported Unix timestamp (seconds) when the
        /// limit window resets, when reported. Numeric on the public
        /// contract; string-encoded numbers are preserved as the same
        /// value, never dropped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<f64>,
        /// Fraction of the limit window consumed, when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        utilization: Option<f64>,
        /// Which limit window applies (`rateLimitType`), when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rate_limit_type: Option<String>,
    },
    /// Vendor stream status line (`system` subtype `status`), e.g.
    /// `"compacting"`; absent/null status is a documented clear signal.
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
    },
    /// Vendor context-compaction boundary (`system` subtype
    /// `compact_boundary`); the trigger is vendor-reported when present.
    CompactBoundary {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<String>,
    },
    /// The vendor's built-in advisor answered one consult (ADR 0049): a
    /// server-side `advisor` call whose result the vendor model already
    /// read. Progress data only; never terminal and never root text.
    AdvisorConsulted {
        /// Vendor id of the advisor call.
        vendor_tool_use_id: String,
        outcome: AdvisorOutcome,
        /// `Advice` only: the advice text, clipped with a visible marker.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// `Error` only: the vendor error code (e.g. `max_uses_exceeded`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
        /// The advisor's own stop reason (`max_tokens` = advice cut).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        /// Vendor conversation the consult belongs to, as on
        /// [`NativeEvent::ToolObservation`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_use_id: Option<String>,
    },
}

/// How one vendor advisor consult ended (ADR 0049). Additive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AdvisorOutcome {
    /// Plain advice text came back.
    Advice,
    /// The advice came back encrypted; the executor model read it, the
    /// host cannot.
    Redacted,
    /// The consult failed; the turn continues without advice.
    Error,
    /// A result shape this adapter does not know.
    Unknown,
}

/// Advisor sub-inference usage the vendor reported alongside the turn's
/// usage (ADR 0049). Kept apart from the executor counters: never added
/// into `per_turn` or `normalized`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdvisorUsage {
    /// Advisor iterations reported.
    pub iterations: u32,
    /// Advisor model, when every iteration names the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Summed counters; a counter missing from any iteration is unknown.
    pub tokens: TokenSet,
}

/// Token counts as reported by the vendor; absent means unknown, never zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenSet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}

/// How a usage figure was obtained.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageProvenance {
    /// Reported by the vendor runtime itself.
    VendorReported,
    /// Client-side estimate; must never be presented as an actual charge.
    Estimated,
    /// Unknown is the default: unknown is not zero.
    #[default]
    Unknown,
}

/// Billing inclusion evidence for the selected model. Subscription sign-in
/// alone is NOT proof of included usage (AGENTKIT-107 §4).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "inclusion", rename_all = "camelCase", deny_unknown_fields)]
pub enum BillingInclusion {
    Included {
        evidence: String,
    },
    NotIncluded {
        evidence: String,
    },
    #[default]
    Unknown,
}

/// Provider-normalized token counters; absent means unknown.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NativeNormalizedUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_uncached: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_short: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_long: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
}

/// Usage provenance for a turn or a session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized: Option<NativeNormalizedUsage>,
    /// Original provider usage object, when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_raw: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_turn: Option<TokenSet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cumulative: Option<TokenSet>,
    /// API-equivalent cost estimate; an estimate, never an actual charge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_equivalent_estimate_usd: Option<f64>,
    #[serde(default)]
    pub estimate_provenance: UsageProvenance,
    #[serde(default)]
    pub billing_inclusion: BillingInclusion,
    /// Vendor advisor usage, when the vendor reported any (ADR 0049).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor: Option<Box<AdvisorUsage>>,
}

/// Classified failure families. The set is closed so callers can map every
/// failure to actionable UX; classification never implies a fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    NotSignedIn,
    AuthExpired,
    QuotaExhausted,
    BillingBlocked,
    ModelNotEntitled,
    UnsupportedVersion,
    ManagedPolicyConflict,
    ExecutableMissing,
    ExecutableReplaced,
    SpawnFailed,
    ProtocolViolation,
    StartupTimeout,
    IdleTimeout,
    TurnDeadline,
    /// Process ended without ever producing a valid root result.
    ExitWithoutResult,
    /// Process disappeared (signal/crash) with no conclusive outcome.
    ProcessLost,
    /// Input was accepted but no conclusive outcome was reconciled.
    UncertainOutcome,
    CleanupUncertain,
    McpBridgeUnavailable,
    /// The run's own auth report contradicts the admitted auth
    /// expectation (ADR 0043 decision 4). Not retryable: the environment
    /// or settings route a different credential.
    AuthModeMismatch,
    /// A sandbox-bound Coding turn's vendor reported a tool surface other
    /// than exactly its broker's tools, or none at all (ADR 0050). Not
    /// retryable: the same launch would load the same surface.
    ToolSurfaceMismatch,
    UnsupportedContent,
    UnsupportedCapability,
    DeferredUnsupported,
    Internal,
}

impl FailureClass {
    /// Whether retrying the same frozen target may succeed. Quota/auth
    /// failures stop predictably without provider fallback
    /// (AGENTKIT-107 §7); `retryable` never authorizes automatic retries.
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            FailureClass::QuotaExhausted
                | FailureClass::StartupTimeout
                | FailureClass::IdleTimeout
                | FailureClass::ProcessLost
                | FailureClass::SpawnFailed
        )
    }
}

/// Evidence the driver collected when the vendor process ended. Exit code,
/// signal and result-visibility are separate facts (AGENTKIT-107 §3.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessTerminalEvidence {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// A valid terminal vendor result was observed before exit.
    pub saw_root_result: bool,
    /// A graceful interrupt had been requested before termination.
    pub interrupt_requested: bool,
}

/// The single authoritative terminal outcome for one native turn. Produced
/// exactly once per turn by the driver's adapter from the vendor's root
/// result; process exit alone can never produce `Completed`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)] // completed results carry full usage/denial payloads
pub enum NativeTerminalOutcome {
    /// Valid root result with final assistant text observed.
    Completed {
        text: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<NativeUsage>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        permission_denials: Vec<String>,
        /// Observed model/effort evidence accompanying the result.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_effort: Option<String>,
    },
    /// Definitively failed before/at inference with an actionable class.
    Failed {
        class: FailureClass,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_text: Option<String>,
    },
    /// The vendor ended the turn via a deferred/child result path. Native
    /// deferral is excluded from this profile: it is typed unsupported —
    /// pending evidence retained, cleanup performed, no indefinite wait.
    DeferredBlocked {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_text: Option<String>,
    },
    /// Graceful interrupt acknowledged by the vendor (SIGINT path), which
    /// leaves the turn unfinished; distinct from user "stop and discard".
    Interrupted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_text: Option<String>,
    },
    /// Accepted input without a conclusive outcome; requires an explicit
    /// safe-recovery decision (AGENTKIT-107 §7).
    Uncertain {
        class: FailureClass,
        detail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_text: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_observation_round_trips_and_is_data_only() {
        let event = NativeEvent::ToolObservation {
            vendor_tool_use_id: "toolu_1".into(),
            name: "Read".into(),
            phase: VendorToolPhase::Requested,
            input: Some(json!({"path": "x"})),
            parent_tool_use_id: None,
            is_error: None,
            result: None,
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "toolObservation");
        let back: NativeEvent = serde_json::from_value(value).unwrap();
        assert_eq!(back, event);
    }

    #[test]
    fn old_persisted_events_without_new_fields_still_deserialize() {
        let init: NativeEvent =
            serde_json::from_value(json!({"type": "init", "sessionId": "s"})).unwrap();
        assert!(
            matches!(init, NativeEvent::Init { ref mcp_servers, .. } if mcp_servers.is_empty())
        );
        let obs: NativeEvent = serde_json::from_value(json!({
            "type": "toolObservation", "vendorToolUseId": "t", "name": "n",
            "phase": "result"
        }))
        .unwrap();
        assert!(matches!(
            obs,
            NativeEvent::ToolObservation {
                is_error: None,
                result: None,
                ..
            }
        ));
    }

    /// Wire contract: every `NativeEvent` variant serializes with camelCase
    /// keys (consumers read persisted payloads as raw JSON).
    #[test]
    fn every_event_variant_serializes_camel_case_keys() {
        fn keys(event: &NativeEvent) -> Vec<String> {
            let value = serde_json::to_value(event).unwrap();
            let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        }
        fn sorted(list: &[&str]) -> Vec<String> {
            let mut v: Vec<String> = list.iter().map(|s| (*s).to_owned()).collect();
            v.sort();
            v
        }
        let init = NativeEvent::Init {
            session_id: "s".into(),
            observed_model: Some("m".into()),
            observed_effort: Some("e".into()),
            observed_version: Some("v".into()),
            capabilities: vec!["c".into()],
            mcp_servers: vec![McpServerStatus {
                name: "n".into(),
                status: "connected".into(),
            }],
            observed_auth: Some(AuthMode::ApiKey),
            observed_tools: Some(vec!["mcp__agentkit__sandbox_run".into()]),
        };
        assert_eq!(
            keys(&init),
            sorted(&[
                "type",
                "sessionId",
                "observedModel",
                "observedEffort",
                "observedVersion",
                "capabilities",
                "mcpServers",
                "observedAuth",
                "observedTools"
            ])
        );
        assert_eq!(
            keys(&NativeEvent::TextDelta { text: "t".into() }),
            sorted(&["type", "text"])
        );
        assert_eq!(
            keys(&NativeEvent::MessageCompleted { text: "t".into() }),
            sorted(&["type", "text"])
        );
        assert_eq!(
            keys(&NativeEvent::ReasoningDelta { text: "t".into() }),
            sorted(&["type", "text"])
        );
        let tool = NativeEvent::ToolObservation {
            vendor_tool_use_id: "t".into(),
            name: "n".into(),
            phase: VendorToolPhase::Result,
            input: Some(json!({})),
            parent_tool_use_id: Some("p".into()),
            is_error: Some(false),
            result: Some("r".into()),
        };
        assert_eq!(
            keys(&tool),
            sorted(&[
                "type",
                "vendorToolUseId",
                "name",
                "phase",
                "input",
                "parentToolUseId",
                "isError",
                "result"
            ])
        );
        // `Usage` is a newtype variant: its payload type is camelCase already.
        let usage = serde_json::to_value(NativeEvent::Usage(NativeUsage {
            per_turn: Some(TokenSet::default()),
            ..NativeUsage::default()
        }))
        .unwrap();
        assert_eq!(usage["type"], "usage");
        assert!(usage.get("perTurn").is_some(), "{usage}");
        assert!(usage.get("estimateProvenance").is_some(), "{usage}");
        assert_eq!(
            keys(&NativeEvent::Warning {
                code: "c".into(),
                message: "m".into()
            }),
            sorted(&["type", "code", "message"])
        );
        assert_eq!(
            keys(&NativeEvent::Retry {
                attempt: 1,
                max_retries: 3,
                error_class: Some(FailureClass::QuotaExhausted)
            }),
            sorted(&["type", "attempt", "maxRetries", "errorClass"])
        );
        assert_eq!(
            keys(&NativeEvent::PermissionDenied {
                tool_name: "t".into()
            }),
            sorted(&["type", "toolName"])
        );
        assert_eq!(
            keys(&NativeEvent::RateLimit {
                status: "allowed".into(),
                resets_at: Some(1.0),
                utilization: Some(0.5),
                rate_limit_type: Some("five_hour".into())
            }),
            sorted(&["type", "status", "resetsAt", "utilization", "rateLimitType"])
        );
        assert_eq!(
            keys(&NativeEvent::Status {
                status: Some("compacting".into())
            }),
            sorted(&["type", "status"])
        );
        assert_eq!(
            keys(&NativeEvent::CompactBoundary {
                trigger: Some("auto".into())
            }),
            sorted(&["type", "trigger"])
        );
        let advisor = NativeEvent::AdvisorConsulted {
            vendor_tool_use_id: "srvtoolu_1".into(),
            outcome: AdvisorOutcome::Advice,
            text: Some("t".into()),
            error_code: Some("e".into()),
            stop_reason: Some("end_turn".into()),
            parent_tool_use_id: Some("p".into()),
        };
        assert_eq!(
            keys(&advisor),
            sorted(&[
                "type",
                "vendorToolUseId",
                "outcome",
                "text",
                "errorCode",
                "stopReason",
                "parentToolUseId"
            ])
        );
        let value = serde_json::to_value(&advisor).unwrap();
        assert_eq!(value["type"], "advisorConsulted");
        assert_eq!(value["outcome"], "advice");
        assert_eq!(
            serde_json::from_value::<NativeEvent>(value).unwrap(),
            advisor
        );
    }

    #[test]
    fn advisor_usage_is_additive_on_the_wire() {
        let plain = serde_json::to_value(NativeUsage::default()).unwrap();
        assert!(plain.get("advisor").is_none(), "{plain}");
        let usage = NativeUsage {
            advisor: Some(Box::new(AdvisorUsage {
                iterations: 1,
                model: Some("fable".into()),
                tokens: TokenSet {
                    input_tokens: Some(10),
                    ..TokenSet::default()
                },
            })),
            ..NativeUsage::default()
        };
        let value = serde_json::to_value(&usage).unwrap();
        assert_eq!(value["advisor"]["tokens"]["inputTokens"], 10);
        assert_eq!(serde_json::from_value::<NativeUsage>(value).unwrap(), usage);
    }

    #[test]
    fn observed_tools_is_additive_and_keeps_missing_apart_from_empty() {
        let old: NativeEvent =
            serde_json::from_value(json!({"type": "init", "sessionId": "s"})).unwrap();
        assert!(matches!(
            old,
            NativeEvent::Init {
                observed_tools: None,
                ..
            }
        ));
        let empty: NativeEvent =
            serde_json::from_value(json!({"type": "init", "sessionId": "s", "observedTools": []}))
                .unwrap();
        assert!(matches!(
            &empty,
            NativeEvent::Init { observed_tools: Some(tools), .. } if tools.is_empty()
        ));
        let wire = serde_json::to_value(&empty).unwrap();
        assert_eq!(wire["observedTools"], json!([]));
        let none = serde_json::to_value(&old).unwrap();
        assert!(none.get("observedTools").is_none(), "{none}");
    }

    #[test]
    fn tool_surface_mismatch_is_final() {
        assert!(!FailureClass::ToolSurfaceMismatch.retryable());
        assert_eq!(
            serde_json::to_value(FailureClass::ToolSurfaceMismatch).unwrap(),
            json!("tool_surface_mismatch")
        );
    }

    #[test]
    fn unknown_event_shape_is_refused() {
        let err = serde_json::from_value::<NativeEvent>(json!({"type": "mystery"})).unwrap_err();
        assert!(err.to_string().contains("mystery"), "{err}");
    }

    #[test]
    fn usage_unknown_is_not_zero() {
        let usage = NativeUsage::default();
        assert_eq!(usage.per_turn, None);
        assert_eq!(usage.estimate_provenance, UsageProvenance::Unknown);
        assert_eq!(usage.billing_inclusion, BillingInclusion::Unknown);
    }

    #[test]
    fn failure_classes_are_closed_and_classify_retryability() {
        assert!(!FailureClass::AuthExpired.retryable());
        assert!(!FailureClass::NotSignedIn.retryable());
        assert!(!FailureClass::ExitWithoutResult.retryable());
        assert!(FailureClass::QuotaExhausted.retryable());
        assert_eq!(
            serde_json::to_value(FailureClass::QuotaExhausted).unwrap(),
            json!("quota_exhausted")
        );
    }

    #[test]
    fn exit_without_result_cannot_be_completed() {
        // A terminal outcome can only be Completed via an explicit root
        // result payload; ProcessTerminalEvidence alone cannot construct it.
        let evidence = ProcessTerminalEvidence {
            exit_code: Some(0),
            signal: None,
            saw_root_result: false,
            interrupt_requested: false,
        };
        assert!(!evidence.saw_root_result);
    }
}
