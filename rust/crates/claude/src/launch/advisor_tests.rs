//! Vendor advisor on native turns (ADR 0049): pinned settings, identity,
//! unchanged argv, the one advisor gate variable, and refusals.

use std::path::PathBuf;

use agentkit_native::{
    CapabilityState, CodingPermissionMode, LaunchPlan, McpEndpointSpec, NativeExecutionTarget,
    NativeProfile, TurnInput, TurnResume, canonical_digest,
};
use serde_json::{Value, json};

use super::coding::coding_settings_json;
use super::coding_tests::{broker, coding_target};
use super::tests_exports::{plain_target, snap, turn_input};
use super::{ADVISOR_GATE_ENV, build_launch_plan, pinned_settings_json};

fn with_advisor(mut target: NativeExecutionTarget, model: &str) -> NativeExecutionTarget {
    target.advisor_model = Some(model.into());
    target.capabilities.flags.insert(
        "advisor-model".into(),
        CapabilityState::Capable {
            reason: "floor met".into(),
        },
    );
    target
}

fn owned_mcp_target() -> NativeExecutionTarget {
    let mut target = plain_target("/usr/local/bin/claude");
    target.profile = NativeProfile::OwnedMcpChat;
    target
}

/// Exact resume keeps the argv free of a fresh random session id.
fn exact() -> TurnInput {
    turn_input(TurnResume::Exact {
        vendor_session_id: "s-1".into(),
    })
}

fn plan(target: &NativeExecutionTarget, mcp: Option<&McpEndpointSpec>) -> LaunchPlan {
    build_launch_plan(target, &exact(), mcp, PathBuf::from("/run/a")).unwrap()
}

fn refusal(target: &NativeExecutionTarget, mcp: Option<&McpEndpointSpec>) -> String {
    build_launch_plan(target, &exact(), mcp, PathBuf::from("/run/a"))
        .expect_err("plan must be refused")
        .code
}

/// The configuration identity formula as it stood before ADR 0049.
fn legacy_identity(target: &NativeExecutionTarget, plan: &LaunchPlan) -> String {
    let mut keys: Vec<&str> = plan.env.iter().map(|(k, _)| k.as_str()).collect();
    keys.sort_unstable();
    canonical_digest(&json!({
        "backend": "claude-code",
        "profile": target.profile,
        "argvTemplate": plan.argv,
        "envKeys": keys,
        "systemPromptRevision": target.system_prompt_revision,
    }))
}

fn profiles() -> Vec<(NativeExecutionTarget, Option<McpEndpointSpec>)> {
    vec![
        (plain_target("/usr/local/bin/claude"), None),
        (owned_mcp_target(), Some(broker())),
        (
            coding_target(CodingPermissionMode::AutoEdit),
            Some(broker()),
        ),
    ]
}

#[test]
fn no_advisor_keeps_identity_and_settings_byte_identical() {
    for (target, mcp) in profiles() {
        let plan = plan(&target, mcp.as_ref());
        assert_eq!(
            plan.fingerprint,
            legacy_identity(&target, &plan),
            "{:?}",
            target.profile
        );
        let expected = match &target.coding {
            Some(policy) => coding_settings_json(policy),
            None => "{\"plansDirectory\":\".agentkit/plans\"}\n".to_owned(),
        };
        assert_eq!(pinned_settings_json(&target), expected);
    }
}

/// Literal bodies, so the settings split stays pinned to the old bytes.
#[test]
fn coding_settings_bytes_are_pinned() {
    let target = coding_target(CodingPermissionMode::AutoEdit);
    assert_eq!(
        pinned_settings_json(&target),
        "{\"permissions\":{\"deny\":[\"Bash(rm -rf *)\"],\"ask\":[\"Bash\"]},\"plansDirectory\":\".agentkit/plans\"}\n"
    );
    assert_eq!(
        pinned_settings_json(&with_advisor(target, "fable")),
        "{\"permissions\":{\"deny\":[\"Bash(rm -rf *)\"],\"ask\":[\"Bash\"]},\"plansDirectory\":\".agentkit/plans\",\"advisorModel\":\"fable\"}\n"
    );
}

#[test]
fn advisor_changes_identity_settings_and_one_env_pin_but_not_argv() {
    for (target, mcp) in profiles() {
        let advised = with_advisor(target.clone(), "fable");
        let before = plan(&target, mcp.as_ref());
        let after = plan(&advised, mcp.as_ref());
        assert_eq!(after.argv, before.argv, "{:?}", target.profile);
        let mut expected_env = before.env.clone();
        expected_env.push((ADVISOR_GATE_ENV.into(), "1".into()));
        assert_eq!(after.env, expected_env, "{:?}", target.profile);
        assert!(
            !before.env.iter().any(|(k, _)| k == ADVISOR_GATE_ENV),
            "advisor-less turns never open the gate"
        );
        assert!(!after.argv.iter().any(|a| a.contains("advisor")));
        assert_ne!(after.fingerprint, before.fingerprint);
        let other = plan(&with_advisor(target.clone(), "opus"), mcp.as_ref());
        assert_ne!(other.fingerprint, after.fingerprint);

        let settings = pinned_settings_json(&advised);
        assert!(settings.ends_with('\n'));
        let parsed: Value = serde_json::from_str(&settings).unwrap();
        assert_eq!(parsed["advisorModel"], "fable");
        match &target.coding {
            Some(policy) => {
                let coding: Value = serde_json::from_str(&coding_settings_json(policy)).unwrap();
                assert_eq!(parsed["permissions"], coding["permissions"]);
                assert_eq!(parsed.as_object().unwrap().len(), 3);
            }
            None => assert_eq!(
                settings,
                "{\"plansDirectory\":\".agentkit/plans\",\"advisorModel\":\"fable\"}\n"
            ),
        }
    }
}

#[test]
fn generation_refuses_the_advisor() {
    let mut target = plain_target("/usr/local/bin/claude");
    target.profile = NativeProfile::Generation;
    target.capabilities = snap(&["generation", "safe-mode"]);
    let input = turn_input(TurnResume::Fresh {
        seed_history: vec![],
    });
    assert!(build_launch_plan(&target, &input, None, PathBuf::from("/run/a")).is_ok());
    let advised = with_advisor(target, "fable");
    let err = build_launch_plan(&advised, &input, None, PathBuf::from("/run/a")).unwrap_err();
    assert_eq!(err.code, "advisor_profile_unsupported");
}

#[test]
fn malformed_advisor_model_is_refused() {
    for bad in ["", "Fable", "fable\"}", "-x", "fable 2", "a/b"] {
        let target = with_advisor(plain_target("/usr/local/bin/claude"), bad);
        assert_eq!(refusal(&target, None), "advisor_model_invalid", "{bad:?}");
    }
}

#[test]
fn advisor_needs_the_capability() {
    let mut target = with_advisor(plain_target("/usr/local/bin/claude"), "fable");
    target.capabilities.flags.remove("advisor-model");
    assert_eq!(refusal(&target, None), "capability_unknown");
    target.capabilities.flags.insert(
        "advisor-model".into(),
        CapabilityState::Unsupported {
            reason: "below floor".into(),
        },
    );
    assert_eq!(refusal(&target, None), "capability_unsupported");
}
