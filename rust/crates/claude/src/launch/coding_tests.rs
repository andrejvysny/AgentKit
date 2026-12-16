//! `Coding` profile launch shape, pinned settings and refusals (ADR 0043,
//! AGENTKIT-199).

use std::path::PathBuf;

use agentkit_native::{
    CodingPermissionMode, CodingPolicy, McpEndpointSpec, NativeExecutionTarget, NativeProfile,
    PermissionPromptPolicy, TurnInput, TurnResume,
};
use serde_json::Value;

use super::coding::{BASE_DENY, CODING_MAX_TURNS, coding_settings_json, read_workspace_claude_md};
use super::tests_exports::{plain_target, snap, turn_input};
use super::{build_launch_plan, flag_set};

const CODING_FLAGS: &[&str] = &["coding", "strict-mcp-config"];
const PROMPT_TOOL: &str = "mcp__onemind__permission_prompt";

fn policy(mode: CodingPermissionMode) -> CodingPolicy {
    CodingPolicy {
        workspace: "/work/repo".into(),
        permission_mode: mode,
        tools: vec!["Read".into(), "Write".into(), "Bash".into()],
        deny: vec![],
        sandbox: None,
    }
}

pub(super) fn coding_target(mode: CodingPermissionMode) -> NativeExecutionTarget {
    let mut target = plain_target("/usr/local/bin/claude");
    target.profile = NativeProfile::Coding;
    target.capabilities = snap(CODING_FLAGS);
    target.coding = Some(policy(mode));
    target
}

pub(super) fn broker() -> McpEndpointSpec {
    McpEndpointSpec {
        server_name: "onemind".into(),
        broker_tool_names: vec!["mcp__onemind__search_notes".into()],
        stdio_command: Some(vec!["/usr/libexec/onemind-mcp-bridge".into()]),
        http_url: None,
        auth_token: Some("brk-token".into()),
        permission_prompt_tool: Some(PROMPT_TOOL.into()),
    }
}

fn fresh() -> TurnInput {
    turn_input(TurnResume::Fresh {
        seed_history: vec![],
    })
}

fn flag<'a>(flags: &'a std::collections::BTreeMap<String, Option<String>>, name: &str) -> &'a str {
    flags
        .get(name)
        .and_then(|v| v.as_deref())
        .unwrap_or_else(|| panic!("{name} missing"))
}

fn refusal(target: &NativeExecutionTarget, mcp: Option<&McpEndpointSpec>) -> String {
    build_launch_plan(target, &fresh(), mcp, PathBuf::from("/run/c/attempt"))
        .expect_err("plan must be refused")
        .code
}

#[test]
fn every_mode_routes_prompts_to_the_broker_host() {
    let cases = [
        (CodingPermissionMode::Ask, "default"),
        (CodingPermissionMode::AutoEdit, "acceptEdits"),
        (CodingPermissionMode::FullAuto, "default"),
        (CodingPermissionMode::Plan, "plan"),
    ];
    for (mode, arg) in cases {
        let plan = build_launch_plan(
            &coding_target(mode),
            &fresh(),
            Some(&broker()),
            PathBuf::from("/run/c/attempt"),
        )
        .unwrap();
        let flags = flag_set(&plan.argv);
        assert_eq!(flag(&flags, "--permission-mode"), arg, "{mode:?}");
        assert_eq!(flag(&flags, "--permission-prompts"), "host");
        assert_eq!(flag(&flags, "--permission-prompt-tool"), PROMPT_TOOL);
        assert_eq!(flag(&flags, "--tools"), "Read,Write,Bash");
        assert_eq!(flag(&flags, "--setting-sources"), "");
        assert!(plan.argv.contains(&"--strict-mcp-config".to_string()));
        assert!(plan.argv.contains(&"--disable-slash-commands".to_string()));
        // It drops MCP servers, so the prompt tool would be missing (AGENTKIT-191).
        assert!(!plan.argv.contains(&"--safe-mode".to_string()));
        assert!(!plan.argv.contains(&"bypassPermissions".to_string()));
        assert!(!plan.argv.contains(&"--disallowedTools".to_string()));
        assert_eq!(plan.cwd, PathBuf::from("/work/repo"));
        assert_eq!(plan.max_vendor_turns, Some(CODING_MAX_TURNS));
        let preapproved = flag(&flags, "--allowedTools");
        let expected = if mode == CodingPermissionMode::FullAuto {
            "mcp__onemind__search_notes,Read(./**),Edit(./**)"
        } else {
            "mcp__onemind__search_notes"
        };
        assert_eq!(preapproved, expected, "{mode:?}");
        assert_eq!(
            plan.permission_policy,
            PermissionPromptPolicy::BrokerHost {
                preapproved_tool_names: expected.split(',').map(str::to_owned).collect(),
                prompt_tool: PROMPT_TOOL.into(),
            }
        );
        assert!(
            plan.env.iter().any(|(k, _)| k == "MCP_TOOL_TIMEOUT"),
            "approval waits need the raised MCP request budget"
        );
    }
}

#[test]
fn settings_pin_deny_rules_and_the_bash_ask_where_shell_is_not_prompted_by_mode() {
    let mut auto_edit = policy(CodingPermissionMode::AutoEdit);
    auto_edit.deny = vec!["Read(./.env)".into()];
    let parsed: Value = serde_json::from_str(&coding_settings_json(&auto_edit)).unwrap();
    let deny: Vec<&str> = parsed["permissions"]["deny"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(deny, [BASE_DENY[0], "Read(./.env)"]);
    assert_eq!(parsed["permissions"]["ask"], serde_json::json!(["Bash"]));
    let full_auto: Value = serde_json::from_str(&coding_settings_json(&policy(
        CodingPermissionMode::FullAuto,
    )))
    .unwrap();
    assert_eq!(full_auto["permissions"]["ask"], serde_json::json!(["Bash"]));

    // Plan mode is read-only by intent: shell must not run unasked (F-18).
    let plan: Value =
        serde_json::from_str(&coding_settings_json(&policy(CodingPermissionMode::Plan))).unwrap();
    assert_eq!(plan["permissions"]["deny"][0], BASE_DENY[0]);
    assert_eq!(plan["permissions"]["ask"], serde_json::json!(["Bash"]));

    // Ask mode already prompts for shell through the default mode.
    let ask: Value =
        serde_json::from_str(&coding_settings_json(&policy(CodingPermissionMode::Ask))).unwrap();
    assert_eq!(ask["permissions"]["deny"][0], BASE_DENY[0]);
    assert!(ask["permissions"].get("ask").is_none());
}

#[test]
fn every_coding_mode_pins_the_plans_directory_inside_the_workspace() {
    // F-32: plan files must not land in the owner's ~/.claude/plans. The CLI
    // only accepts a directory under its cwd, the workspace for Coding.
    for mode in [
        CodingPermissionMode::Ask,
        CodingPermissionMode::AutoEdit,
        CodingPermissionMode::FullAuto,
        CodingPermissionMode::Plan,
    ] {
        let parsed: Value = serde_json::from_str(&coding_settings_json(&policy(mode))).unwrap();
        assert_eq!(parsed["plansDirectory"], ".agentkit/plans", "{mode:?}");
    }
}

#[test]
fn malformed_coding_targets_are_refused() {
    let mut relative = coding_target(CodingPermissionMode::Ask);
    relative.coding.as_mut().unwrap().workspace = "repo".into();
    assert_eq!(
        refusal(&relative, Some(&broker())),
        "coding_workspace_invalid"
    );

    let mut no_tools = coding_target(CodingPermissionMode::Ask);
    no_tools.coding.as_mut().unwrap().tools.clear();
    assert_eq!(refusal(&no_tools, Some(&broker())), "coding_tools_empty");

    let mut comma = coding_target(CodingPermissionMode::Ask);
    comma.coding.as_mut().unwrap().deny = vec!["Bash(a,b)".into()];
    assert_eq!(refusal(&comma, Some(&broker())), "coding_rule_invalid");

    let mut no_policy = coding_target(CodingPermissionMode::Ask);
    no_policy.coding = None;
    assert_eq!(
        refusal(&no_policy, Some(&broker())),
        "coding_policy_missing"
    );

    let target = coding_target(CodingPermissionMode::Ask);
    assert_eq!(refusal(&target, None), "mcp_endpoint_missing");

    let mut no_prompt = broker();
    no_prompt.permission_prompt_tool = None;
    assert_eq!(
        refusal(&target, Some(&no_prompt)),
        "permission_host_missing"
    );

    let mut foreign = broker();
    foreign.permission_prompt_tool = Some("mcp__other__permission_prompt".into());
    assert_eq!(refusal(&target, Some(&foreign)), "permission_host_missing");

    let mut unsupported = coding_target(CodingPermissionMode::Ask);
    unsupported.capabilities = snap(&["strict-mcp-config"]);
    assert_eq!(refusal(&unsupported, Some(&broker())), "capability_unknown");
    unsupported.capabilities.flags.insert(
        "coding".into(),
        agentkit_native::CapabilityState::Unsupported {
            reason: "below floor".into(),
        },
    );
    assert_eq!(
        refusal(&unsupported, Some(&broker())),
        "capability_unsupported"
    );
}

#[test]
fn chat_profiles_keep_their_shape() {
    let plain = build_launch_plan(
        &plain_target("/usr/local/bin/claude"),
        &fresh(),
        None,
        PathBuf::from("/run/c/attempt"),
    )
    .unwrap();
    let flags = flag_set(&plain.argv);
    assert_eq!(flag(&flags, "--permission-prompts"), "none");
    assert_eq!(flag(&flags, "--tools"), "");
    assert!(!plain.argv.contains(&"--permission-mode".to_string()));
    assert!(!plain.argv.contains(&"--permission-prompt-tool".to_string()));
    assert_eq!(plain.cwd, PathBuf::from("/run/c/cwd"));
}

#[test]
fn claude_md_is_read_bounded_and_regular_only() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(read_workspace_claude_md(dir.path()).unwrap(), None);

    std::fs::write(dir.path().join("CLAUDE.md"), "Use tabs.\n").unwrap();
    assert_eq!(
        read_workspace_claude_md(dir.path()).unwrap().as_deref(),
        Some("Use tabs.\n")
    );

    std::fs::write(
        dir.path().join("CLAUDE.md"),
        vec![b'a'; super::CLAUDE_MD_MAX_BYTES as usize + 1],
    )
    .unwrap();
    assert_eq!(
        read_workspace_claude_md(dir.path()).unwrap_err().code,
        "claude_md_too_large"
    );

    std::fs::write(dir.path().join("CLAUDE.md"), [0xff, 0xfe]).unwrap();
    assert_eq!(
        read_workspace_claude_md(dir.path()).unwrap_err().code,
        "claude_md_not_utf8"
    );

    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.md"), "secret").unwrap();
    std::fs::remove_file(dir.path().join("CLAUDE.md")).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            outside.path().join("secret.md"),
            dir.path().join("CLAUDE.md"),
        )
        .unwrap();
        assert_eq!(
            read_workspace_claude_md(dir.path()).unwrap_err().code,
            "claude_md_not_regular"
        );
    }
}

#[test]
fn the_plans_directory_ignores_itself_in_git() {
    let root = tempfile::tempdir().expect("tempdir");
    crate::launch::ignore_plans_directory(root.path()).expect("write ignore");
    let ignore = root.path().join(".agentkit/.gitignore");
    assert_eq!(std::fs::read_to_string(&ignore).expect("read"), "*\n");
    std::fs::write(&ignore, "keep\n").expect("rewrite");
    crate::launch::ignore_plans_directory(root.path()).expect("idempotent");
    assert_eq!(std::fs::read_to_string(&ignore).expect("read"), "keep\n");
}

#[test]
fn full_auto_never_preapproves_the_subagent_tool() {
    let mut target = coding_target(CodingPermissionMode::FullAuto);
    if let Some(policy) = target.coding.as_mut() {
        policy.tools.push("Agent".into());
    }
    let plan = build_launch_plan(
        &target,
        &fresh(),
        Some(&broker()),
        PathBuf::from("/run/c/attempt"),
    )
    .unwrap();
    let flags = flag_set(&plan.argv);
    assert_eq!(flag(&flags, "--tools"), "Read,Write,Bash,Agent");
    assert_eq!(
        flag(&flags, "--allowedTools"),
        "mcp__onemind__search_notes,Read(./**),Edit(./**)"
    );
}
