//! Version-qualified capability policy (AGENTKIT-107 §3.6, AGENTKIT-108).
//!
//! Unknown flags, event shapes, input types and model/effort semantics are
//! never advertised as supported. Support requires a qualified backend
//! version and evidence; anything else is [`CapabilityState::Unsupported`]
//! or [`CapabilityState::Unknown`] and admission refuses or degrades
//! honestly.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::target::{CodingPolicy, ExecutionTarget, NativeExecutionTarget, NativeProfile};

/// Stable, well-known capability flag names for this delivery. Drivers may
/// add names; readers must ignore names they do not know.
pub fn well_known_flags() -> &'static [&'static str] {
    &[
        "plain-chat",
        "owned-mcp-chat",
        "text-input",
        "extracted-text-input",
        "image-input",
        "file-input",
        "exact-resume",
        "vendor-fork",
        "seeded-new-session",
        "tool-observations",
        "live-interactions",
        "partial-deltas",
        "usage-tokens",
        "usage-cost-estimate",
        "interrupt-graceful",
        "permission-prompts-none",
        "safe-mode",
        "strict-mcp-config",
        "generation",
        "json-schema-output",
        "coding",
        "advisor-model",
        "sandboxed-coding",
    ]
}

/// Support state of one capability, version-qualified.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase", deny_unknown_fields)]
pub enum CapabilityState {
    /// Qualified on a concrete backend version with recorded evidence.
    Supported {
        qualified_version: String,
        /// Short human-readable evidence reference (documentation section,
        /// qualification run id). Never a secret.
        evidence: String,
    },
    /// The version floor is met, so the driver ADMITS the capability, but
    /// no live qualification run has been recorded for it (review §3:
    /// minimum feature compatibility is not tested readiness). UI wording
    /// must be "compatible, not yet qualified" — never "tested".
    Capable { reason: String },
    /// Explicitly not supported for this delivery (out of scope or proven
    /// unsuitable), e.g. native subagents, bare mode, file input.
    Unsupported { reason: String },
    /// Not observed on this version. Behaves like `Unsupported` at admission
    /// but is reported separately so UI can say "unknown" instead of "no".
    Unknown,
}

impl CapabilityState {
    pub fn is_supported(&self) -> bool {
        matches!(self, CapabilityState::Supported { .. })
    }

    /// Admission semantics: recorded qualification OR a met version floor.
    pub fn is_capable(&self) -> bool {
        matches!(
            self,
            CapabilityState::Supported { .. } | CapabilityState::Capable { .. }
        )
    }
}

/// A backend's full capability matrix at one matrix revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapabilityMatrix {
    pub backend: String,
    /// Matrix definition revision owned by the driver.
    pub matrix_version: u32,
    /// Map of qualified backend version ranges → flags. Key is the driver's
    /// version range text (e.g. `"2.1.259+"`) so qualification is explicit.
    pub versions: BTreeMap<String, BTreeMap<String, CapabilityState>>,
}

/// The frozen view of a matrix for one concrete backend version, embedded in
/// a [`NativeExecutionTarget`]. Absent flags mean [`CapabilityState::Unknown`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapabilitySnapshot {
    pub backend: String,
    pub matrix_version: u32,
    /// Backend version this snapshot was qualified against.
    pub qualified_version: String,
    pub flags: BTreeMap<String, CapabilityState>,
}

impl CapabilitySnapshot {
    pub fn state(&self, flag: &str) -> CapabilityState {
        self.flags
            .get(flag)
            .cloned()
            .unwrap_or(CapabilityState::Unknown)
    }

    pub fn supports(&self, flag: &str) -> bool {
        self.state(flag).is_capable()
    }
}

/// A single admission-time capability violation. `code` is stable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapabilityViolation {
    pub code: &'static str,
    pub detail: String,
}

/// Validate an execution target against its embedded capability snapshot
/// BEFORE any process spawn (AGENTKIT-108 acceptance). Returns every
/// violation at once so callers can present actionable errors. Legacy
/// [`ModelLoopTarget`]s always pass — their behavior is unchanged.
pub fn validate_execution_target(target: &ExecutionTarget) -> Result<(), Vec<CapabilityViolation>> {
    let ExecutionTarget::Native(native) = target else {
        return Ok(());
    };
    validate_native_target(native)
}

fn validate_native_target(native: &NativeExecutionTarget) -> Result<(), Vec<CapabilityViolation>> {
    let mut violations = Vec::new();
    let snap = &native.capabilities;

    if native.schema_version != crate::target::EXECUTION_TARGET_SCHEMA_VERSION {
        violations.push(CapabilityViolation {
            code: "unsupported_schema_version",
            detail: format!(
                "execution target schema {} is not understood",
                native.schema_version
            ),
        });
    }
    if native.backend.trim().is_empty() {
        violations.push(CapabilityViolation {
            code: "backend_missing",
            detail: "native backend identity is empty".into(),
        });
    }
    if native.executable.trim().is_empty() {
        violations.push(CapabilityViolation {
            code: "executable_missing",
            detail: "no executable reference frozen on the target".into(),
        });
    }
    if let Some(class) = native.feature_class
        && !class.fits(native.profile)
    {
        violations.push(CapabilityViolation {
            code: "feature_class_profile_mismatch",
            detail: format!(
                "feature class {class:?} cannot run on profile {:?}",
                native.profile
            ),
        });
    }
    if native.config_identity.trim().is_empty() {
        violations.push(CapabilityViolation {
            code: "config_identity_missing",
            detail: "frozen configuration identity is empty".into(),
        });
    }
    if snap.backend != native.backend {
        violations.push(CapabilityViolation {
            code: "capability_backend_mismatch",
            detail: format!(
                "capability snapshot is for {} but target selects {}",
                snap.backend, native.backend
            ),
        });
    }

    // Profile requirements.
    let profile_flag = match native.profile {
        NativeProfile::PlainChat => "plain-chat",
        NativeProfile::OwnedMcpChat => "owned-mcp-chat",
        NativeProfile::Generation => "generation",
        NativeProfile::Coding => "coding",
    };
    match (native.profile, &native.coding) {
        (NativeProfile::Coding, None) => violations.push(CapabilityViolation {
            code: "coding_policy_missing",
            detail: "a Coding target must freeze its coding policy".into(),
        }),
        (NativeProfile::Coding, Some(policy)) if policy.is_bound() => {
            validate_bound_coding(native, policy, &mut violations);
        }
        (NativeProfile::Coding, Some(policy)) => {
            if !std::path::Path::new(&policy.workspace).is_absolute() {
                violations.push(CapabilityViolation {
                    code: "coding_workspace_invalid",
                    detail: "the granted workspace must be an absolute path".into(),
                });
            }
            if policy.tools.is_empty() {
                violations.push(CapabilityViolation {
                    code: "coding_tools_empty",
                    detail: "a Coding target needs at least one built-in tool".into(),
                });
            }
        }
        (_, Some(_)) => violations.push(CapabilityViolation {
            code: "coding_policy_unexpected",
            detail: "only a Coding target carries a coding policy".into(),
        }),
        (_, None) => {}
    }
    require(native, profile_flag, &mut violations);
    require(native, "text-input", &mut violations);
    require(native, "extracted-text-input", &mut violations);
    if let Some(model) = native.advisor_model.as_deref() {
        validate_advisor(native, model, &mut violations);
    }

    // Content modalities must be backed by capability evidence both ways:
    // policy enabling a modality requires support, and unsupported
    // modalities must not be enabled by the policy.
    if native.content.images && !snap.supports("image-input") {
        violations.push(CapabilityViolation {
            code: "content_modality_unsupported",
            detail: "image input requested without qualified capability".into(),
        });
    }
    if native.content.files && !snap.supports("file-input") {
        violations.push(CapabilityViolation {
            code: "content_modality_unsupported",
            detail: "file input requested without qualified capability".into(),
        });
    }
    if !native.content.text {
        violations.push(CapabilityViolation {
            code: "content_policy_invalid",
            detail: "text input is mandatory for this delivery".into(),
        });
    }
    if native.content.policy_version != crate::target::CONTENT_POLICY_VERSION {
        violations.push(CapabilityViolation {
            code: "unsupported_schema_version",
            detail: format!("content policy version {}", native.content.policy_version),
        });
    }

    // Out-of-scope features must never appear as supported on this
    // surface (AGENTKIT-107 §1): native sub-agents/coding tools, Codex,
    // the native permission-prompt tool, and deferred coding tools are
    // refused even if a future version were to advertise them.
    for forbidden in [
        "native-subagents",
        "codex",
        "native-coding-tools",
        "live-permission-prompt",
        "deferred-tools",
    ] {
        if snap.supports(forbidden) {
            violations.push(CapabilityViolation {
                code: "out_of_scope_capability",
                detail: format!(
                    "capability {forbidden} is outside this delivery and cannot be advertised"
                ),
            });
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// A Coding policy bound to a sandbox workspace (ADR 0055 section 1): the
/// workspace is a guest folder, no built-in tool or rule is frozen, the
/// binding identity has its digest shape, and the version-qualified
/// `sandboxed-coding` flag is present.
fn validate_bound_coding(
    native: &NativeExecutionTarget,
    policy: &CodingPolicy,
    violations: &mut Vec<CapabilityViolation>,
) {
    if !crate::target::is_valid_guest_workspace(&policy.workspace) {
        violations.push(CapabilityViolation {
            code: "coding_workspace_invalid",
            detail: format!(
                "a bound workspace must be a guest folder under {} with no '.' or '..' segment",
                crate::target::GUEST_WORKSPACE_ROOT
            ),
        });
    }
    if !policy.tools.is_empty() {
        violations.push(CapabilityViolation {
            code: "coding_sandbox_tools_present",
            detail: "a bound Coding target loads no built-in tool; its tools come from the sandbox broker".into(),
        });
    }
    if !policy.deny.is_empty() {
        violations.push(CapabilityViolation {
            code: "coding_sandbox_rule_present",
            detail: "a bound Coding target carries no built-in deny rule; none would be in force"
                .into(),
        });
    }
    let identity = policy
        .sandbox
        .as_ref()
        .map_or("", |s| s.binding_identity.as_str());
    if !crate::target::is_valid_binding_identity(identity) {
        violations.push(CapabilityViolation {
            code: "coding_sandbox_binding_invalid",
            detail: "the binding identity must be 64 lowercase hex characters".into(),
        });
    }
    // Qualified only: a met version floor (`Capable`) never admits a bound
    // turn, because its safety rests on live checks (ADR 0055 acceptance 5).
    if let CapabilityState::Capable { reason } = native.capabilities.state("sandboxed-coding") {
        violations.push(CapabilityViolation {
            code: "capability_unsupported",
            detail: format!("sandboxed-coding is compatible but not qualified: {reason}"),
        });
    } else {
        require(native, "sandboxed-coding", violations);
    }
}

/// The vendor advisor (ADR 0049): a valid model id, a profile that runs
/// an agentic turn, and the `advisor-model` capability.
fn validate_advisor(
    native: &NativeExecutionTarget,
    model: &str,
    violations: &mut Vec<CapabilityViolation>,
) {
    if native.profile == NativeProfile::Generation {
        violations.push(CapabilityViolation {
            code: "advisor_profile_unsupported",
            detail: "the Generation profile cannot use the vendor advisor".into(),
        });
    }
    if !crate::target::is_valid_advisor_model(model) {
        violations.push(CapabilityViolation {
            code: "advisor_model_invalid",
            detail: format!("advisor model {model:?} is not an accepted model id"),
        });
    }
    require(native, "advisor-model", violations);
}

fn require(native: &NativeExecutionTarget, flag: &str, violations: &mut Vec<CapabilityViolation>) {
    match native.capabilities.state(flag) {
        CapabilityState::Supported { .. } => {}
        // Floor met but not live-qualified: admitted (review §3 splits
        // compatibility from tested readiness; admission is the former).
        CapabilityState::Capable { .. } => {}
        CapabilityState::Unsupported { reason } => violations.push(CapabilityViolation {
            code: "capability_unsupported",
            detail: format!("{flag} unsupported: {reason}"),
        }),
        CapabilityState::Unknown => violations.push(CapabilityViolation {
            code: "capability_unknown",
            detail: format!(
                "{flag} is not qualified for backend version {:?}",
                native.backend_version
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::{AuthExpectation, ContentPolicy, EXECUTION_TARGET_SCHEMA_VERSION};

    fn supported() -> CapabilityState {
        CapabilityState::Supported {
            qualified_version: "2.1.310".into(),
            evidence: "docs/qualification".into(),
        }
    }

    fn unsupported() -> CapabilityState {
        CapabilityState::Unsupported {
            reason: "out of scope".into(),
        }
    }

    fn matrix(image: CapabilityState, mcp: CapabilityState) -> CapabilitySnapshot {
        let mut flags = BTreeMap::new();
        flags.insert("plain-chat".into(), supported());
        flags.insert("owned-mcp-chat".into(), mcp);
        flags.insert("text-input".into(), supported());
        flags.insert("extracted-text-input".into(), supported());
        flags.insert("image-input".into(), image);
        CapabilitySnapshot {
            backend: "claude-code".into(),
            matrix_version: 1,
            qualified_version: "2.1.310".into(),
            flags,
        }
    }

    fn target(profile: NativeProfile, snap: CapabilitySnapshot) -> NativeExecutionTarget {
        NativeExecutionTarget {
            schema_version: EXECUTION_TARGET_SCHEMA_VERSION,
            backend: "claude-code".into(),
            backend_version: Some("2.1.310".into()),
            profile,
            executable: "/bin/claude".into(),
            requested_model: None,
            requested_effort: None,
            auth_expectation: AuthExpectation::SubscriptionLogin,
            capabilities: snap,
            config_identity: "cfg".into(),
            system_prompt_revision: None,
            content: ContentPolicy::default(),
            feature_class: None,
            coding: None,
            advisor_model: None,
            reasoning_summaries: false,
        }
    }

    fn codes(t: NativeExecutionTarget) -> Vec<&'static str> {
        validate_execution_target(&ExecutionTarget::Native(t))
            .err()
            .unwrap_or_default()
            .into_iter()
            .map(|v| v.code)
            .collect()
    }

    #[test]
    fn advisor_model_requires_capability_valid_id_and_agentic_profile() {
        let capable = CapabilityState::Capable {
            reason: "floor met".into(),
        };
        let mut snap = matrix(unsupported(), supported());
        snap.flags.insert("generation".into(), supported());
        snap.flags.insert("advisor-model".into(), capable);
        let mut t = target(NativeProfile::PlainChat, snap.clone());
        t.advisor_model = Some("fable".into());
        assert_eq!(codes(t.clone()), Vec::<&str>::new());
        t.profile = NativeProfile::OwnedMcpChat;
        assert_eq!(codes(t.clone()), Vec::<&str>::new());

        t.profile = NativeProfile::Generation;
        assert_eq!(codes(t.clone()), vec!["advisor_profile_unsupported"]);

        t.profile = NativeProfile::PlainChat;
        t.advisor_model = Some("Fable; rm".into());
        assert_eq!(codes(t.clone()), vec!["advisor_model_invalid"]);
        t.advisor_model = Some(String::new());
        assert_eq!(codes(t.clone()), vec!["advisor_model_invalid"]);

        t.advisor_model = Some("fable".into());
        t.capabilities.flags.remove("advisor-model");
        assert_eq!(codes(t.clone()), vec!["capability_unknown"]);
        t.capabilities
            .flags
            .insert("advisor-model".into(), unsupported());
        assert_eq!(codes(t.clone()), vec!["capability_unsupported"]);

        // No advisor: the flag is never consulted.
        t.advisor_model = None;
        assert_eq!(codes(t), Vec::<&str>::new());
    }

    fn coding_target(bound: bool) -> NativeExecutionTarget {
        let mut snap = matrix(unsupported(), supported());
        snap.flags.insert("coding".into(), supported());
        let mut t = target(NativeProfile::Coding, snap);
        t.coding = Some(if bound {
            crate::target::CodingPolicy {
                workspace: "/workspace/code/s1".into(),
                permission_mode: crate::target::CodingPermissionMode::Ask,
                tools: vec![],
                deny: vec![],
                sandbox: Some(crate::target::CodingSandbox {
                    binding_identity: "ab".repeat(32),
                }),
            }
        } else {
            crate::target::CodingPolicy {
                workspace: "/Users/me/repo".into(),
                permission_mode: crate::target::CodingPermissionMode::Ask,
                tools: vec!["Read".into()],
                deny: vec![],
                sandbox: None,
            }
        });
        t
    }

    #[test]
    fn bound_coding_needs_its_own_flag_and_an_empty_builtin_surface() {
        let host = coding_target(false);
        assert_eq!(codes(host.clone()), Vec::<&str>::new());

        let mut bound = coding_target(true);
        // Off until qualified: the flag is never implied by `coding`.
        assert_eq!(codes(bound.clone()), vec!["capability_unknown"]);
        bound.capabilities.flags.insert(
            "sandboxed-coding".into(),
            CapabilityState::Unsupported {
                reason: "no qualification record".into(),
            },
        );
        assert_eq!(codes(bound.clone()), vec!["capability_unsupported"]);
        bound.capabilities.flags.insert(
            "sandboxed-coding".into(),
            CapabilityState::Capable {
                reason: "floor met".into(),
            },
        );
        assert_eq!(codes(bound.clone()), vec!["capability_unsupported"]);
        bound
            .capabilities
            .flags
            .insert("sandboxed-coding".into(), supported());
        assert_eq!(codes(bound.clone()), Vec::<&str>::new());

        let with = |t: &NativeExecutionTarget, f: &dyn Fn(&mut crate::target::CodingPolicy)| {
            let mut t = t.clone();
            f(t.coding.as_mut().unwrap());
            codes(t)
        };
        assert_eq!(
            with(&bound, &|p| p.tools = vec!["Bash".into()]),
            vec!["coding_sandbox_tools_present"]
        );
        assert_eq!(
            with(&bound, &|p| p.deny = vec!["Bash(rm -rf *)".into()]),
            vec!["coding_sandbox_rule_present"]
        );
        for workspace in ["/Users/me/repo", "/workspace/../etc", "/workspace/", "code"] {
            assert_eq!(
                with(&bound, &|p| p.workspace = workspace.into()),
                vec!["coding_workspace_invalid"],
                "{workspace}"
            );
        }
        assert_eq!(
            with(&bound, &|p| p.sandbox.as_mut().unwrap().binding_identity =
                "AB".repeat(32)),
            vec!["coding_sandbox_binding_invalid"]
        );
        // The host rules stay host-only: the empty tool list above is the
        // bound shape, never `coding_tools_empty`. A host policy is never judged by the bound rules, and its flag
        // set is unchanged.
        let mut host_guest_path = host.clone();
        host_guest_path.coding.as_mut().unwrap().workspace = "/workspace/x".into();
        assert_eq!(codes(host_guest_path), Vec::<&str>::new());
    }

    #[test]
    fn valid_plain_chat_passes() {
        let t = target(
            NativeProfile::PlainChat,
            matrix(unsupported(), unsupported()),
        );
        assert_eq!(
            validate_execution_target(&ExecutionTarget::Native(t)),
            Ok(())
        );
    }

    #[test]
    fn owned_mcp_chat_requires_bridge_capability() {
        let t = target(
            NativeProfile::OwnedMcpChat,
            matrix(unsupported(), CapabilityState::Unknown),
        );
        let err = validate_execution_target(&ExecutionTarget::Native(t)).unwrap_err();
        assert!(
            err.iter()
                .any(|v| v.code == "capability_unknown" && v.detail.contains("owned-mcp-chat"))
        );
    }

    #[test]
    fn image_policy_without_capability_is_rejected_before_spawn() {
        let snap = matrix(unsupported(), unsupported());
        let mut t = target(NativeProfile::PlainChat, snap);
        t.content.images = true;
        let err = validate_execution_target(&ExecutionTarget::Native(t)).unwrap_err();
        assert!(err.iter().any(|v| v.code == "content_modality_unsupported"));
    }

    #[test]
    fn out_of_scope_flags_cannot_be_advertised() {
        let mut snap = matrix(unsupported(), unsupported());
        snap.flags.insert("native-subagents".into(), supported());
        let t = target(NativeProfile::PlainChat, snap);
        let err = validate_execution_target(&ExecutionTarget::Native(t)).unwrap_err();
        assert!(err.iter().any(|v| v.code == "out_of_scope_capability"));
    }

    #[test]
    fn model_loop_targets_always_pass() {
        assert_eq!(
            validate_execution_target(&ExecutionTarget::model_loop("p", "m")),
            Ok(())
        );
    }
}
