//! The frozen execution target: which execution owner runs an admitted turn.
//!
//! OneMind keeps its public task kind (`onemind.chat`) and dispatches on the
//! frozen target; the library never hardcodes another public task label
//! (AGENTKIT-107 §3.3). Existing HTTP/local-provider behavior is represented
//! by [`ModelLoopTarget`] and retains its current interpretation; native
//! selection is purely additive (AGENTKIT-108).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::canonical_digest;
use crate::capability::CapabilitySnapshot;

/// Schema version stamped on every serialized [`ExecutionTarget`]. Bump on a
/// breaking wire change; readers must refuse unknown versions explicitly
/// rather than guess semantics.
pub const EXECUTION_TARGET_SCHEMA_VERSION: u32 = 1;
/// Schema version for content admission policy.
pub const CONTENT_POLICY_VERSION: u32 = 1;
/// Accepted JSON-Schema identity tag for chat input content (text-first).
pub const CONTENT_SCHEMA_VERSION: &str = "agentkit.chat.content.v1";

/// The execution owner selected for one admitted turn. Serialized form is
/// externally tagged (`{"native": …}` / `{"modelLoop": …}`) and the payload
/// always carries `schemaVersion`; unknown fields are refused so a future
/// field can never be silently dropped by an older reader.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)] // native targets carry the frozen capability snapshot
pub enum ExecutionTarget {
    /// The existing durable model loop (HTTP/local providers via
    /// `ChatProvider`/`ChatProviderFactory`). Semantics unchanged.
    ModelLoop(ModelLoopTarget),
    /// An optional native runtime driving the turn inside its own process.
    Native(NativeExecutionTarget),
}

impl ExecutionTarget {
    /// Convenience constructor preserving the legacy provider/model meaning.
    pub fn model_loop(provider_id: impl Into<String>, model: impl Into<String>) -> Self {
        ExecutionTarget::ModelLoop(ModelLoopTarget {
            schema_version: EXECUTION_TARGET_SCHEMA_VERSION,
            provider_id: provider_id.into(),
            model: model.into(),
            reasoning_effort: None,
        })
    }

    /// Stable identity of the frozen selection across admission, promotion,
    /// recovery and idempotency checks (AGENTKIT-112).
    pub fn digest(&self) -> String {
        canonical_digest(&serde_json::to_value(self).unwrap_or(Value::Null))
    }

    pub fn is_native(&self) -> bool {
        matches!(self, ExecutionTarget::Native(_))
    }
}

/// Frozen provider-loop selection. Mirrors the current turn-configuration
/// keys (model / reasoningEffort / providerId) — nothing more.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelLoopTarget {
    /// Must equal [`EXECUTION_TARGET_SCHEMA_VERSION`].
    pub schema_version: u32,
    pub provider_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// Native delivery profiles (AGENTKIT-107 §1, ADR 0043). Bare mode is
/// deliberately unrepresentable: it cannot serve the subscription-auth path.
/// Variants are additive: existing wire names never change, and the target
/// schema version is not bumped for a new variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NativeProfile {
    /// Plain conversation: no application tools, built-in tools disabled.
    PlainChat,
    /// Conversation plus an explicit catalog of AgentKit-owned MCP tools.
    OwnedMcpChat,
    /// One-shot, tool-free text or JSON generation (ADR 0043): no built-in
    /// tools, no MCP, no saved vendor session, one vendor turn. Never
    /// resumed or forked.
    Generation,
    /// Coding in a granted workspace (ADR 0043): qualified built-in tools,
    /// every permission decision routed to the broker's permission host.
    /// Requires [`NativeExecutionTarget::coding`].
    Coding,
}

/// How a Coding turn asks for permission (ADR 0043, spec §8.1). Never maps
/// to `bypassPermissions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CodingPermissionMode {
    /// Every edit and command goes to the host.
    Ask,
    /// Edits are accepted; every shell command goes to the host.
    AutoEdit,
    /// Only the frozen tool list runs; anything else is denied unprompted.
    FullAuto,
    /// Read-only planning; leaving plan needs explicit acknowledgement.
    Plan,
}

/// Policy frozen on a Coding target (ADR 0043). Part of the target digest,
/// so a changed grant or mode is a different target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodingPolicy {
    /// Absolute path of the granted workspace; the CLI runs there. When
    /// [`Self::sandbox`] is present this is instead the guest working
    /// folder under `/workspace/`, never opened as a host path (ADR 0055).
    pub workspace: String,
    pub permission_mode: CodingPermissionMode,
    /// Built-in tools the CLI may load, e.g. `Read`, `Edit`, `Bash`.
    /// Must be empty when [`Self::sandbox`] is present.
    pub tools: Vec<String>,
    /// Extra pinned deny rules (`permissions.deny` syntax). Must be empty
    /// when [`Self::sandbox`] is present.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
    /// Present when the turn's tools run in a sandbox workspace (ADR 0055).
    /// Absent on host-mode policies, whose wire form and digest are
    /// unchanged; an older build refuses a bound policy through
    /// `deny_unknown_fields` instead of running it on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<CodingSandbox>,
}

impl CodingPolicy {
    /// Whether this policy binds the turn to a sandbox workspace (ADR 0055).
    pub fn is_bound(&self) -> bool {
        self.sandbox.is_some()
    }
}

/// The sandbox binding of a Coding turn (ADR 0055 section 1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodingSandbox {
    /// Identity of the consumer-pinned workspace binding (key, kind, owner
    /// scope, folder): the lowercase hex sha256 the consumer computes over
    /// its canonical form. Exactly 64 lowercase hex characters
    /// ([`is_valid_binding_identity`]). Never a host path.
    pub binding_identity: String,
}

/// Root under which a bound turn's guest working folder must lie.
pub const GUEST_WORKSPACE_ROOT: &str = "/workspace/";

/// Whether `id` is a binding identity: exactly 64 lowercase hex characters.
pub fn is_valid_binding_identity(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `path` is an acceptable guest working folder for a bound turn
/// (ADR 0055): an absolute path under [`GUEST_WORKSPACE_ROOT`] with at least
/// one segment below it and no empty, `.` or `..` segment, no NUL and no
/// backslash. Checked as text: the guest is not the host, so host path
/// rules never apply.
pub fn is_valid_guest_workspace(path: &str) -> bool {
    let Some(rest) = path.strip_prefix(GUEST_WORKSPACE_ROOT) else {
        return false;
    };
    !rest.is_empty()
        && !path.contains(['\0', '\\'])
        && rest
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Frozen authentication expectation. Credentials stay CLI-owned; this is an
/// expectation checked at preflight, never credential material.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthExpectation {
    /// Official installed-CLI subscription sign-in.
    SubscriptionLogin,
    /// An explicit API-auth route observed from the official status output
    /// (surfaced honestly; never silently selected).
    ApiAuth,
    /// Whatever the official status reports; unknown stays unknown.
    AsConfigured,
}

/// Immutable native admission snapshot: backend/profile/executable/model/
/// effort/auth expectation, content references and configuration identity,
/// frozen per admitted turn (AGENTKIT-107 §3.4). Settings changes affect
/// future turns only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeExecutionTarget {
    /// Must equal [`EXECUTION_TARGET_SCHEMA_VERSION`]; refused otherwise.
    pub schema_version: u32,
    /// Stable backend identity, e.g. `"claude-code"`.
    pub backend: String,
    /// Backend version this target was admitted against (version-qualified
    /// capability evidence), or `None` when unobserved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_version: Option<String>,
    pub profile: NativeProfile,
    /// Executable identity as resolved by the host-supplied locator: an
    /// explicit path or the default discovery name, plus the observed
    /// version when probed. Probed and executed through the same official
    /// configuration namespace.
    pub executable: String,
    /// Model requested by the user; the observed effective model may differ
    /// and is reported separately in normalized events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    /// Effort requested by the user; observed effective effort may differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_effort: Option<String>,
    pub auth_expectation: AuthExpectation,
    /// Version-qualified capability matrix captured at admission.
    pub capabilities: CapabilitySnapshot,
    /// Identity of the frozen launch configuration (argv template, env keys,
    /// private-run-dir layout, MCP endpoint layout) — never its secrets.
    pub config_identity: String,
    /// Revision of the stable application system prompt in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_revision: Option<String>,
    /// Content admission policy for this target.
    pub content: ContentPolicy,
    /// Product feature class this turn serves, recorded for audit
    /// (ADR 0043 decision 7). Release policy for a class lives in the
    /// consumer. Absent on targets admitted before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_class: Option<FeatureClass>,
    /// Coding policy; present exactly when `profile` is `Coding`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding: Option<CodingPolicy>,
    /// Model of the vendor's built-in advisor for this turn (ADR 0049),
    /// e.g. `"fable"`. Pinned into the per-run settings, never into argv.
    /// Refused on `Generation`; requires the `advisor-model` capability.
    /// Absent on targets admitted before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_model: Option<String>,
    /// Ask the vendor runtime to share reasoning summaries in its stream
    /// (Claude Code: `showThinkingSummaries` in the per-run settings).
    /// Off by default: the CLI then streams empty reasoning. Part of the
    /// frozen launch, so a host that changes it must also change the
    /// turn's `config_identity`. Absent on the wire while off, so targets
    /// admitted before the field existed keep their digest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reasoning_summaries: bool,
}

/// Longest accepted advisor model id (ADR 0049).
pub const MAX_ADVISOR_MODEL_LEN: usize = 64;

/// Whether `id` is an acceptable advisor model id: lowercase ASCII letters,
/// digits, `.` and `-`, starting with a letter or digit, at most
/// [`MAX_ADVISOR_MODEL_LEN`] bytes (`^[a-z0-9][a-z0-9.-]{0,63}$`). The id is
/// written into a settings file, so nothing else is accepted.
pub fn is_valid_advisor_model(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    let allowed = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    bytes.len() <= MAX_ADVISOR_MODEL_LEN
        && allowed(first)
        && bytes[1..]
            .iter()
            .all(|b| allowed(b) || matches!(b, b'.' | b'-'))
}

/// Product feature class of a native turn (ADR 0043 decision 7). Variants
/// are additive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FeatureClass {
    /// General conversation.
    Chat,
    /// Coding in a granted workspace.
    Coding,
    /// A bounded autonomous task.
    BoundedAgent,
    /// One-shot text or structured generation.
    Generation,
}

impl FeatureClass {
    /// Whether this class may run on `profile`. `Generation` and the
    /// `Generation` profile imply each other; `Coding` needs a profile with
    /// built-in tools, which only the `Coding` profile offers.
    pub fn fits(self, profile: NativeProfile) -> bool {
        match (self, profile) {
            (FeatureClass::Generation, NativeProfile::Generation) => true,
            (_, NativeProfile::Generation) | (FeatureClass::Generation, _) => false,
            (FeatureClass::Coding | FeatureClass::BoundedAgent, NativeProfile::Coding) => true,
            (_, NativeProfile::Coding) | (FeatureClass::Coding, _) => false,
            (FeatureClass::Chat | FeatureClass::BoundedAgent, _) => true,
        }
    }
}

impl NativeExecutionTarget {
    pub fn digest(&self) -> String {
        canonical_digest(&serde_json::to_value(self).unwrap_or(Value::Null))
    }
}

/// Content modalities accepted by the selected execution target. Text and
/// application-validated extracted text are mandatory for this delivery;
/// additional modalities exist only behind qualified capability flags and
/// are refused before admission — never silently dropped (AGENTKIT-107 §1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContentPolicy {
    /// Must equal [`CONTENT_POLICY_VERSION`].
    pub policy_version: u32,
    /// Identity tag of the accepted content schema.
    pub schema_version: String,
    pub text: bool,
    pub extracted_text: bool,
    /// Admits `TurnInput.images` (ADR 0048). Valid only while the target's
    /// `image-input` capability is `Capable` or `Supported`; false refuses
    /// image inputs before admission.
    pub images: bool,
    /// Structured attachments beyond extracted text (files/audio/…) are out
    /// of scope for this delivery; the flag exists so the absence is
    /// explicit rather than implied.
    pub files: bool,
}

impl Default for ContentPolicy {
    fn default() -> Self {
        ContentPolicy {
            policy_version: CONTENT_POLICY_VERSION,
            schema_version: CONTENT_SCHEMA_VERSION.to_owned(),
            text: true,
            extracted_text: true,
            images: false,
            files: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::{CapabilitySnapshot, CapabilityState, validate_execution_target};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn qualified_snapshot() -> CapabilitySnapshot {
        let supported = || CapabilityState::Supported {
            qualified_version: "2.1.310".into(),
            evidence: "test".into(),
        };
        let mut flags = BTreeMap::new();
        flags.insert("plain-chat".to_owned(), supported());
        flags.insert("owned-mcp-chat".to_owned(), supported());
        flags.insert("text-input".to_owned(), supported());
        flags.insert("extracted-text-input".to_owned(), supported());
        CapabilitySnapshot {
            backend: "claude-code".into(),
            matrix_version: 1,
            qualified_version: "2.1.310".into(),
            flags,
        }
    }

    #[test]
    fn feature_class_must_fit_the_profile() {
        let mut target = native_target(NativeProfile::PlainChat);
        assert_eq!(target.feature_class, None);
        let wire = serde_json::to_value(&target).unwrap();
        assert!(wire.get("featureClass").is_none(), "absent stays absent");
        for (class, profile, ok) in [
            (FeatureClass::Chat, NativeProfile::PlainChat, true),
            (
                FeatureClass::BoundedAgent,
                NativeProfile::OwnedMcpChat,
                true,
            ),
            (FeatureClass::Generation, NativeProfile::Generation, true),
            (FeatureClass::Generation, NativeProfile::PlainChat, false),
            (FeatureClass::Chat, NativeProfile::Generation, false),
            (FeatureClass::Coding, NativeProfile::PlainChat, false),
            (FeatureClass::Coding, NativeProfile::Coding, true),
            (FeatureClass::Chat, NativeProfile::Coding, false),
        ] {
            assert_eq!(class.fits(profile), ok, "{class:?} on {profile:?}");
            target.profile = profile;
            target.feature_class = Some(class);
            let refused = validate_execution_target(&ExecutionTarget::Native(target.clone()))
                .err()
                .is_some_and(|v| v.iter().any(|v| v.code == "feature_class_profile_mismatch"));
            assert_eq!(refused, !ok, "{class:?} on {profile:?}");
        }
        target.feature_class = Some(FeatureClass::BoundedAgent);
        let wire = serde_json::to_value(&target).unwrap();
        assert_eq!(wire["featureClass"], "boundedAgent");
    }

    fn native_target(profile: NativeProfile) -> NativeExecutionTarget {
        NativeExecutionTarget {
            schema_version: EXECUTION_TARGET_SCHEMA_VERSION,
            backend: "claude-code".into(),
            backend_version: Some("2.1.310".into()),
            profile,
            executable: "/usr/local/bin/claude".into(),
            requested_model: Some("sonnet".into()),
            requested_effort: Some("medium".into()),
            auth_expectation: AuthExpectation::SubscriptionLogin,
            capabilities: qualified_snapshot(),
            config_identity: "cfg-test".into(),
            system_prompt_revision: Some("onemind-general-v1".into()),
            content: ContentPolicy::default(),
            feature_class: None,
            coding: None,
            advisor_model: None,
            reasoning_summaries: false,
        }
    }

    fn host_coding_target() -> NativeExecutionTarget {
        let mut target = native_target(NativeProfile::Coding);
        target.feature_class = Some(FeatureClass::Coding);
        target.coding = Some(CodingPolicy {
            workspace: "/Users/me/repo".into(),
            permission_mode: CodingPermissionMode::AutoEdit,
            tools: vec!["Read".into(), "Edit".into(), "Bash".into()],
            deny: vec!["Read(./.env)".into()],
            sandbox: None,
        });
        target
    }

    const BINDING: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn bound_policy_is_additive_and_changes_the_digest() {
        let host = host_coding_target();
        let mut bound = host.clone();
        let policy = bound.coding.as_mut().unwrap();
        policy.workspace = "/workspace/code/s1".into();
        policy.tools.clear();
        policy.deny.clear();
        policy.sandbox = Some(CodingSandbox {
            binding_identity: BINDING.into(),
        });
        let wire = serde_json::to_value(&bound).unwrap();
        assert_eq!(wire["coding"]["sandbox"]["bindingIdentity"], BINDING);
        assert!(
            wire["coding"].get("tools").is_some(),
            "tools stays explicit"
        );
        let back: NativeExecutionTarget = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(back, bound);
        assert!(back.coding.as_ref().unwrap().is_bound());
        assert!(!host.coding.as_ref().unwrap().is_bound());
        assert_ne!(bound.digest(), host.digest());
        assert_eq!(wire["schemaVersion"], EXECUTION_TARGET_SCHEMA_VERSION);

        // An unknown field inside the binding is refused, never dropped.
        let mut extra = wire;
        extra["coding"]["sandbox"]["hostPath"] = json!("/Users/me/repo");
        assert!(serde_json::from_value::<NativeExecutionTarget>(extra).is_err());
    }

    #[test]
    fn binding_identity_and_guest_workspace_shapes() {
        assert!(is_valid_binding_identity(BINDING));
        for bad in [
            "",
            &BINDING[1..],
            &format!("{BINDING}0"),
            &BINDING.to_uppercase(),
            &format!("g{}", &BINDING[1..]),
            "/Users/me/repo",
        ] {
            assert!(!is_valid_binding_identity(bad), "{bad:?}");
        }
        for ok in ["/workspace/code/s1", "/workspace/a", "/workspace/a.b/c-d"] {
            assert!(is_valid_guest_workspace(ok), "{ok}");
        }
        for bad in [
            "/workspace/",
            "/workspace",
            "/workspaces/x",
            "workspace/x",
            "/Users/me/repo",
            "/workspace/../etc",
            "/workspace/a/./b",
            "/workspace/a/..",
            "/workspace//a",
            "/workspace/a/",
            "/workspace/a\\b",
            "/workspace/a\0b",
        ] {
            assert!(!is_valid_guest_workspace(bad), "{bad:?}");
        }
    }

    /// ADR 0055: a host-mode policy serializes and digests exactly as it
    /// did before `sandbox` existed (captured on the tree before the field).
    #[test]
    fn host_coding_policy_wire_and_digest_are_unchanged() {
        let target = host_coding_target();
        let policy = serde_json::to_string(target.coding.as_ref().unwrap()).unwrap();
        assert_eq!(
            policy,
            r#"{"workspace":"/Users/me/repo","permissionMode":"autoEdit","tools":["Read","Edit","Bash"],"deny":["Read(./.env)"]}"#
        );
        assert_eq!(
            target.digest(),
            "b477d3460fcd4be1b7db45bd5a465bdcd768c9d517e9c55dcf2e15ab19ca5149"
        );
    }

    #[test]
    fn advisor_model_is_additive_on_the_wire() {
        let plain = native_target(NativeProfile::PlainChat);
        let wire = serde_json::to_value(&plain).unwrap();
        assert!(wire.get("advisorModel").is_none(), "absent stays absent");
        // A payload persisted before the field existed still parses.
        let back: NativeExecutionTarget = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(back.advisor_model, None);
        let mut advised = plain.clone();
        advised.advisor_model = Some("fable".into());
        let wire = serde_json::to_value(&advised).unwrap();
        assert_eq!(wire["advisorModel"], "fable");
        let back: NativeExecutionTarget = serde_json::from_value(wire).unwrap();
        assert_eq!(back, advised);
        assert_ne!(advised.digest(), plain.digest());
    }

    #[test]
    fn reasoning_summaries_is_additive_on_the_wire() {
        let plain = native_target(NativeProfile::PlainChat);
        let wire = serde_json::to_value(&plain).unwrap();
        assert!(wire.get("reasoningSummaries").is_none(), "off stays absent");
        let back: NativeExecutionTarget = serde_json::from_value(wire).unwrap();
        assert!(!back.reasoning_summaries);
        let mut shared = plain.clone();
        shared.reasoning_summaries = true;
        let wire = serde_json::to_value(&shared).unwrap();
        assert_eq!(wire["reasoningSummaries"], true);
        let back: NativeExecutionTarget = serde_json::from_value(wire).unwrap();
        assert_eq!(back, shared);
        assert_ne!(shared.digest(), plain.digest());
    }

    #[test]
    fn advisor_model_ids_follow_the_allow_list_shape() {
        for ok in [
            "fable",
            "opus",
            "claude-opus-4-5",
            "claude-3.7-sonnet",
            "a",
            "9x",
        ] {
            assert!(is_valid_advisor_model(ok), "{ok}");
        }
        let long = "a".repeat(MAX_ADVISOR_MODEL_LEN + 1);
        for bad in [
            "",
            "Fable",
            "-opus",
            ".opus",
            "opus 4",
            "opus\"}",
            "claude-opus-4-5[1m]",
            "opus/x",
            long.as_str(),
        ] {
            assert!(!is_valid_advisor_model(bad), "{bad:?}");
        }
        assert!(is_valid_advisor_model(&"a".repeat(MAX_ADVISOR_MODEL_LEN)));
    }

    #[test]
    fn target_round_trips_with_schema_version_and_camel_tag() {
        let target = ExecutionTarget::Native(native_target(NativeProfile::PlainChat));
        let value = serde_json::to_value(&target).unwrap();
        assert!(value.get("native").is_some(), "{value}");
        assert_eq!(
            value["native"]["schemaVersion"],
            EXECUTION_TARGET_SCHEMA_VERSION
        );
        let back: ExecutionTarget = serde_json::from_value(value).unwrap();
        assert_eq!(back, target);
    }

    #[test]
    fn profile_wire_names_are_stable_and_generation_is_additive() {
        for (profile, wire) in [
            (NativeProfile::PlainChat, "plainChat"),
            (NativeProfile::OwnedMcpChat, "ownedMcpChat"),
            (NativeProfile::Generation, "generation"),
        ] {
            assert_eq!(serde_json::to_value(profile).unwrap(), json!(wire));
        }
        // A persisted Chat target keeps the same schema version.
        let target = ExecutionTarget::Native(native_target(NativeProfile::Generation));
        let value = serde_json::to_value(&target).unwrap();
        assert_eq!(value["native"]["schemaVersion"], 1);
        let back: ExecutionTarget = serde_json::from_value(value).unwrap();
        assert_eq!(back, target);
    }

    #[test]
    fn unknown_fields_are_refused_not_dropped() {
        let mut value = serde_json::to_value(ExecutionTarget::Native(native_target(
            NativeProfile::PlainChat,
        )))
        .unwrap();
        value["native"]
            .as_object_mut()
            .unwrap()
            .insert("futureField".into(), json!(1));
        let err = serde_json::from_value::<ExecutionTarget>(value).unwrap_err();
        assert!(err.to_string().contains("futureField"), "{err}");
    }

    #[test]
    fn unknown_schema_version_is_refused_by_validation() {
        let mut target = native_target(NativeProfile::PlainChat);
        target.schema_version = 99;
        let violations =
            validate_execution_target(&ExecutionTarget::Native(target.clone())).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.code == "unsupported_schema_version"),
            "{violations:?}"
        );
    }

    #[test]
    fn no_credential_bearing_field_names_exist_in_serialized_targets() {
        let value = serde_json::to_value(ExecutionTarget::Native(native_target(
            NativeProfile::PlainChat,
        )))
        .unwrap();
        let text = value.to_string().to_lowercase();
        for needle in [
            "token", "apikey", "api_key", "secret", "keychain", "oauth", "cookie",
        ] {
            assert!(
                !text.contains(needle),
                "serialized target leaked {needle}: {text}"
            );
        }
        assert!(native_target(NativeProfile::PlainChat).digest().len() == 64);
    }

    #[test]
    fn model_loop_target_keeps_legacy_provider_model_semantics() {
        let target = ExecutionTarget::model_loop("openrouter", "claude-sonnet-4.5");
        let value = serde_json::to_value(&target).unwrap();
        assert!(value.get("modelLoop").is_some(), "{value}");
        assert_eq!(value["modelLoop"]["providerId"], "openrouter");
        assert_eq!(value["modelLoop"]["model"], "claude-sonnet-4.5");
        assert_eq!(
            value["modelLoop"]["schemaVersion"],
            EXECUTION_TARGET_SCHEMA_VERSION
        );
        let back: ExecutionTarget = serde_json::from_value(value).unwrap();
        assert_eq!(back, target);
    }
}
