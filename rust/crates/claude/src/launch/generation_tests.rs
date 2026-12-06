//! `Generation` profile launch layout and refusals (ADR 0043).

use std::path::PathBuf;

use agentkit_native::{
    CapabilityState, McpEndpointSpec, NativeExecutionTarget, NativeProfile, PermissionPromptPolicy,
    TurnInput, TurnResume,
};

use super::tests_exports::{plain_target, snap, turn_input};
use super::{build_launch_plan, flag_set};

const GENERATION_FLAGS: &[&str] = &["generation", "json-schema-output", "safe-mode"];

fn generation_target() -> NativeExecutionTarget {
    let mut target = plain_target("/usr/local/bin/claude");
    target.profile = NativeProfile::Generation;
    target.capabilities = snap(GENERATION_FLAGS);
    target
}

fn fresh() -> TurnInput {
    turn_input(TurnResume::Fresh {
        seed_history: vec![],
    })
}

fn plan_code(target: &NativeExecutionTarget, input: &TurnInput) -> String {
    build_launch_plan(target, input, None, PathBuf::from("/run/g"))
        .expect_err("plan must be refused")
        .code
}

#[test]
fn generation_argv_is_tool_free_one_shot_and_unpersisted() {
    let plan = build_launch_plan(
        &generation_target(),
        &fresh(),
        None,
        PathBuf::from("/run/g"),
    )
    .unwrap();
    let flags = flag_set(&plan.argv);
    assert_eq!(flags.get("--tools").and_then(|v| v.as_deref()), Some(""));
    assert_eq!(
        flags.get("--disallowedTools").and_then(|v| v.as_deref()),
        Some("mcp__*")
    );
    assert_eq!(
        flags.get("--permission-prompts").and_then(|v| v.as_deref()),
        Some("none")
    );
    assert!(plan.argv.contains(&"--safe-mode".to_string()));
    assert!(plan.argv.contains(&"--no-session-persistence".to_string()));
    assert!(!plan.argv.contains(&"--json-schema".to_string()));
    assert!(!plan.argv.contains(&"--allowedTools".to_string()));
    assert_eq!(
        flags.get("--max-turns").and_then(|v| v.as_deref()),
        Some("1")
    );
    assert_eq!(plan.max_vendor_turns, Some(1));
    assert_eq!(plan.permission_policy, PermissionPromptPolicy::None);
}

#[test]
fn generation_never_raises_the_one_turn_bound() {
    let mut input = fresh();
    input.max_vendor_turns = Some(30);
    let plan =
        build_launch_plan(&generation_target(), &input, None, PathBuf::from("/run/g")).unwrap();
    assert_eq!(plan.max_vendor_turns, Some(1));
}

/// `config_identity` hashes the argv, which carries a fresh session id per
/// plan; compare with the id stripped so the schema alone is tested.
fn identity_without_session(target: &NativeExecutionTarget, input: &TurnInput) -> String {
    let plan = build_launch_plan(target, input, None, PathBuf::from("/run/g")).unwrap();
    let mut argv = plan.argv.clone();
    let at = argv.iter().position(|a| a == "--session-id").unwrap();
    argv.drain(at..=at + 1);
    super::config_identity(target, &argv, &plan.env)
}

#[test]
fn json_schema_is_passed_and_part_of_the_identity() {
    let target = generation_target();
    let mut input = fresh();
    let schema = r#"{"type":"object","properties":{"label":{"type":"string"}}}"#;
    input.json_schema = Some(schema.to_owned());
    let plan = build_launch_plan(&target, &input, None, PathBuf::from("/run/g")).unwrap();
    assert_eq!(
        flag_set(&plan.argv)
            .get("--json-schema")
            .and_then(|v| v.as_deref()),
        Some(schema)
    );
    assert_eq!(
        identity_without_session(&target, &input),
        identity_without_session(&target, &input)
    );
    assert_ne!(
        identity_without_session(&target, &input),
        identity_without_session(&target, &fresh())
    );
}

#[test]
fn generation_refuses_resume_fork_and_mcp() {
    let target = generation_target();
    let exact = turn_input(TurnResume::Exact {
        vendor_session_id: "8b0c2f4e-0000-4000-8000-000000000001".into(),
    });
    assert_eq!(plan_code(&target, &exact), "generation_resume_unsupported");

    let fork = turn_input(TurnResume::Fork {
        vendor_session_id: "8b0c2f4e-0000-4000-8000-000000000001".into(),
        expected_parent: "8b0c2f4e-0000-4000-8000-000000000001".into(),
    });
    assert_eq!(plan_code(&target, &fork), "generation_resume_unsupported");

    let broker = McpEndpointSpec {
        server_name: "onemind".into(),
        broker_tool_names: vec!["mcp__onemind__read_note".into()],
        stdio_command: Some(vec!["/usr/libexec/bridge".into()]),
        http_url: None,
        auth_token: None,
        permission_prompt_tool: None,
    };
    let refusal =
        build_launch_plan(&target, &fresh(), Some(&broker), PathBuf::from("/run/g")).unwrap_err();
    assert_eq!(refusal.code, "mcp_on_generation_profile");
}

#[test]
fn malformed_or_non_object_schema_is_refused() {
    let target = generation_target();
    for bad in ["{not json", "[1,2]", "\"string\""] {
        let mut input = fresh();
        input.json_schema = Some(bad.to_owned());
        assert_eq!(plan_code(&target, &input), "json_schema_invalid", "{bad}");
    }
}

#[test]
fn schema_on_a_chat_profile_is_refused() {
    let mut input = fresh();
    input.json_schema = Some(r#"{"type":"object"}"#.to_owned());
    let target = plain_target("/usr/local/bin/claude");
    assert_eq!(
        plan_code(&target, &input),
        "json_schema_profile_unsupported"
    );
}

#[test]
fn unsupported_generation_capability_blocks_plan() {
    let mut target = generation_target();
    target.capabilities.flags.insert(
        "generation".into(),
        CapabilityState::Unsupported {
            reason: "below floor".into(),
        },
    );
    assert_eq!(plan_code(&target, &fresh()), "capability_unsupported");

    let mut target = generation_target();
    target.capabilities.flags.insert(
        "json-schema-output".into(),
        CapabilityState::Unsupported {
            reason: "below floor".into(),
        },
    );
    let mut input = fresh();
    input.json_schema = Some(r#"{"type":"object"}"#.to_owned());
    assert_eq!(plan_code(&target, &input), "capability_unsupported");
}
