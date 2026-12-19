//! Reasoning summaries (`showThinkingSummaries`): pinned in the per-run
//! settings only when the target asks, part of the launch identity, and
//! otherwise invisible to the launch.

use std::path::PathBuf;

use agentkit_native::{CodingPermissionMode, NativeExecutionTarget, TurnResume};
use serde_json::Value;

use super::bound_tests::bound_target;
use super::coding_tests::coding_target;
use super::tests_exports::{plain_target, turn_input};
use super::{build_launch_plan, pinned_settings_json};

fn settings(target: &NativeExecutionTarget) -> Value {
    serde_json::from_str(&pinned_settings_json(target)).unwrap()
}

fn with_summaries(target: &NativeExecutionTarget) -> NativeExecutionTarget {
    let mut on = target.clone();
    on.reasoning_summaries = true;
    on
}

#[test]
fn summaries_are_pinned_only_when_asked_on_every_settings_branch() {
    for target in [
        plain_target("/usr/local/bin/claude"),
        coding_target(CodingPermissionMode::AutoEdit),
        bound_target(CodingPermissionMode::AutoEdit),
    ] {
        let off = settings(&target);
        assert!(off.get("showThinkingSummaries").is_none(), "{off}");
        let on = settings(&with_summaries(&target));
        assert_eq!(on["showThinkingSummaries"], true);
        // Everything else in the body is unchanged.
        let mut stripped = on.clone();
        stripped
            .as_object_mut()
            .unwrap()
            .remove("showThinkingSummaries");
        assert_eq!(stripped, off);
    }
}

#[test]
fn summaries_and_advisor_pin_together() {
    let mut target = with_summaries(&plain_target("/usr/local/bin/claude"));
    target.advisor_model = Some("opus".into());
    let body = settings(&target);
    assert_eq!(body["showThinkingSummaries"], true);
    assert_eq!(body["advisorModel"], "opus");
}

#[test]
fn summaries_change_the_launch_identity_but_not_argv_or_env() {
    let target = plain_target("/usr/local/bin/claude");
    let input = turn_input(TurnResume::Exact {
        vendor_session_id: "8d0c5c3e-1f7a-4a53-9a43-6f0a1f2b3c4d".into(),
    });
    let dir = PathBuf::from("/run/c/attempt");
    let off = build_launch_plan(&target, &input, None, dir.clone()).unwrap();
    let on = build_launch_plan(&with_summaries(&target), &input, None, dir).unwrap();
    assert_eq!(on.argv, off.argv);
    assert_eq!(on.env, off.env);
    assert_ne!(
        on.fingerprint, off.fingerprint,
        "a session launched with summaries is not the same launch"
    );
}
