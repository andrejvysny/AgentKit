//! Sandbox-bound Coding launch shape (ADR 0055 section 1, acceptance 4).

use std::path::PathBuf;

use agentkit_native::{
    BrokerLimits, CapabilityState, CodingPermissionMode, CodingSandbox, McpEndpointSpec,
    NativeExecutionTarget, PermissionPromptPolicy, TurnInput, TurnResume,
};
use serde_json::Value;

use super::coding::{BOUND_DENIED_BUILTINS, CODING_MAX_TURNS, bound_mcp_request_budget_ms};
use super::coding_tests::coding_target;
use super::tests_exports::turn_input;
use super::{
    BROKER_MCP_REQUEST_BUDGET_MS, build_launch_plan, build_launch_plan_with_limits, flag_set,
    pinned_settings_json,
};

const BINDING: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SANDBOX_TOOLS: &[&str] = &[
    "mcp__agentkit__sandbox_run",
    "mcp__agentkit__sandbox_read_file",
    "mcp__agentkit__sandbox_edit_file",
];

pub(super) fn bound_target(mode: CodingPermissionMode) -> NativeExecutionTarget {
    let mut target = coding_target(mode);
    target.capabilities.flags.insert(
        "sandboxed-coding".into(),
        CapabilityState::Supported {
            qualified_version: "2.1.310".into(),
            evidence: "test".into(),
        },
    );
    let policy = target.coding.as_mut().unwrap();
    policy.workspace = "/workspace/code/s1".into();
    policy.tools.clear();
    policy.deny.clear();
    policy.sandbox = Some(CodingSandbox {
        binding_identity: BINDING.into(),
    });
    target
}

fn sandbox_broker() -> McpEndpointSpec {
    McpEndpointSpec {
        server_name: "agentkit".into(),
        broker_tool_names: SANDBOX_TOOLS.iter().map(|s| (*s).to_owned()).collect(),
        stdio_command: None,
        http_url: Some("http://127.0.0.1:7777/mcp".into()),
        auth_token: Some("brk-token".into()),
        permission_prompt_tool: None,
    }
}

fn fresh() -> TurnInput {
    turn_input(TurnResume::Fresh {
        seed_history: vec![],
    })
}

fn refusal(target: &NativeExecutionTarget, mcp: Option<&McpEndpointSpec>) -> String {
    build_launch_plan(target, &fresh(), mcp, PathBuf::from("/run/c/attempt"))
        .expect_err("plan must be refused")
        .code
}

fn env(plan: &agentkit_native::LaunchPlan, key: &str) -> Option<String> {
    plan.env
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
}

#[test]
fn bound_launch_is_broker_only_in_every_mode() {
    for mode in [
        CodingPermissionMode::Ask,
        CodingPermissionMode::AutoEdit,
        CodingPermissionMode::FullAuto,
        CodingPermissionMode::Plan,
    ] {
        let plan = build_launch_plan(
            &bound_target(mode),
            &fresh(),
            Some(&sandbox_broker()),
            PathBuf::from("/run/c/attempt"),
        )
        .unwrap();
        let flags = flag_set(&plan.argv);
        assert_eq!(
            flags["--tools"].as_deref(),
            Some(""),
            "{mode:?}: built-ins stay off"
        );
        assert_eq!(flags["--permission-prompts"].as_deref(), Some("none"));
        assert_eq!(
            flags["--allowedTools"].as_deref(),
            Some(SANDBOX_TOOLS.join(",").as_str()),
            "{mode:?}"
        );
        for absent in [
            "--permission-prompt-tool",
            "--permission-mode",
            "--safe-mode",
            "--disallowedTools",
        ] {
            assert!(!plan.argv.iter().any(|a| a == absent), "{mode:?}: {absent}");
        }
        assert!(plan.argv.iter().any(|a| a == "--strict-mcp-config"));
        assert_eq!(flags["--setting-sources"].as_deref(), Some(""));
        // The guest folder is never the host working directory.
        assert_eq!(plan.cwd, PathBuf::from("/run/c/cwd"), "{mode:?}");
        assert!(
            !plan.argv.iter().any(|a| a.contains("/workspace/")),
            "{mode:?}: the guest folder never reaches argv"
        );
        assert_eq!(plan.max_vendor_turns, Some(CODING_MAX_TURNS));
        assert_eq!(
            plan.permission_policy,
            PermissionPromptPolicy::PreapprovedBroker {
                broker_tool_names: SANDBOX_TOOLS.iter().map(|s| (*s).to_owned()).collect(),
            }
        );
    }
}

#[test]
fn bound_settings_deny_every_builtin_and_ask_nothing() {
    for name in [
        "Bash",
        "Read",
        "Edit",
        "Write",
        "NotebookEdit",
        "Glob",
        "Grep",
        "WebFetch",
        "WebSearch",
    ] {
        assert!(BOUND_DENIED_BUILTINS.contains(&name), "{name}");
    }
    for mode in [
        CodingPermissionMode::AutoEdit,
        CodingPermissionMode::FullAuto,
    ] {
        let parsed: Value =
            serde_json::from_str(&pinned_settings_json(&bound_target(mode))).unwrap();
        let deny: Vec<&str> = parsed["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(deny, BOUND_DENIED_BUILTINS, "{mode:?}");
        assert!(parsed["permissions"].get("ask").is_none(), "{mode:?}");
        assert!(parsed.get("advisorModel").is_none());
    }
    let mut advised = bound_target(CodingPermissionMode::Ask);
    advised.advisor_model = Some("opus".into());
    let parsed: Value = serde_json::from_str(&pinned_settings_json(&advised)).unwrap();
    assert_eq!(parsed["advisorModel"], "opus");
    assert_eq!(
        parsed["permissions"]["deny"],
        serde_json::json!(BOUND_DENIED_BUILTINS)
    );
}

/// The deny list is exactly the Tool column of the vendor tools reference
/// as checked in (ADR 0055 section 1: every built-in name, not a subset).
#[test]
fn bound_deny_list_is_the_whole_tools_reference_table() {
    use std::collections::BTreeSet;
    let table: Vec<&str> = include_str!("../../tests/fixtures/tools-reference-2026-12-10.txt")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let table_set: BTreeSet<&str> = table.iter().copied().collect();
    assert_eq!(table_set.len(), table.len(), "fixture has duplicates");
    let denied: BTreeSet<&str> = BOUND_DENIED_BUILTINS.iter().copied().collect();
    assert_eq!(
        denied.len(),
        BOUND_DENIED_BUILTINS.len(),
        "deny list has duplicates"
    );
    let missing: Vec<&&str> = table_set.difference(&denied).collect();
    assert!(missing.is_empty(), "built-ins not denied: {missing:?}");
    let extra: Vec<&&str> = denied.difference(&table_set).collect();
    assert!(extra.is_empty(), "denied names not in the table: {extra:?}");
    assert_eq!(table.len(), 54, "the 2026-12-10 table has 54 rows");
}

#[test]
fn bound_mcp_budget_follows_the_frozen_limits() {
    let bound = bound_target(CodingPermissionMode::Ask);
    let plan = |limits: Option<&BrokerLimits>| {
        build_launch_plan_with_limits(
            &bound,
            &fresh(),
            Some(&sandbox_broker()),
            PathBuf::from("/run/c/attempt"),
            limits,
        )
        .unwrap()
    };
    // Without frozen limits the broker defaults give the host budget.
    let default = plan(None);
    assert_eq!(
        env(&default, "MCP_TOOL_TIMEOUT").as_deref(),
        Some(BROKER_MCP_REQUEST_BUDGET_MS.to_string().as_str())
    );
    // ADR 0055 section 2: 360 s approval + 680 s effect + 60 s margin.
    let raised = BrokerLimits {
        call_timeout_ms: 680_000,
        ..BrokerLimits::default()
    };
    let large = plan(Some(&raised));
    assert_eq!(env(&large, "MCP_TOOL_TIMEOUT").as_deref(), Some("1100000"));
    assert_ne!(large.fingerprint, default.fingerprint, "budget is identity");
    // Never below the host budget.
    let small = BrokerLimits {
        call_timeout_ms: 1_000,
        authorize_timeout_ms: 1_000,
        ..BrokerLimits::default()
    };
    assert_eq!(
        bound_mcp_request_budget_ms(Some(&small)),
        BROKER_MCP_REQUEST_BUDGET_MS
    );
    let negative = BrokerLimits {
        call_timeout_ms: -5,
        authorize_timeout_ms: i64::MIN,
        ..BrokerLimits::default()
    };
    assert_eq!(
        bound_mcp_request_budget_ms(Some(&negative)),
        BROKER_MCP_REQUEST_BUDGET_MS
    );
}

#[test]
fn limits_never_change_a_host_launch() {
    let raised = BrokerLimits {
        call_timeout_ms: 680_000,
        ..BrokerLimits::default()
    };
    let host = coding_target(CodingPermissionMode::Ask);
    let broker = super::coding_tests::broker();
    let with = build_launch_plan_with_limits(
        &host,
        &fresh_exact(),
        Some(&broker),
        PathBuf::from("/run/c/attempt"),
        Some(&raised),
    )
    .unwrap();
    let without = build_launch_plan(
        &host,
        &fresh_exact(),
        Some(&broker),
        PathBuf::from("/run/c/attempt"),
    )
    .unwrap();
    assert_eq!(with, without);
}

fn fresh_exact() -> TurnInput {
    turn_input(TurnResume::Exact {
        vendor_session_id: "8d0c5c3e-1f7a-4a53-9a43-6f0a1f2b3c4d".into(),
    })
}

#[test]
fn bound_identity_differs_from_the_host_identity_of_the_same_mode() {
    let broker_host = super::coding_tests::broker();
    let host = build_launch_plan(
        &coding_target(CodingPermissionMode::Ask),
        &fresh_exact(),
        Some(&broker_host),
        PathBuf::from("/run/c/attempt"),
    )
    .unwrap();
    let bound = build_launch_plan(
        &bound_target(CodingPermissionMode::Ask),
        &fresh_exact(),
        Some(&sandbox_broker()),
        PathBuf::from("/run/c/attempt"),
    )
    .unwrap();
    assert_ne!(host.fingerprint, bound.fingerprint);
}

#[test]
fn malformed_bound_targets_are_refused() {
    let broker = sandbox_broker();
    let with = |f: &dyn Fn(&mut agentkit_native::CodingPolicy)| {
        let mut target = bound_target(CodingPermissionMode::Ask);
        f(target.coding.as_mut().unwrap());
        refusal(&target, Some(&broker))
    };
    assert_eq!(
        with(&|p| p.tools = vec!["Bash".into()]),
        "coding_sandbox_tools_present"
    );
    assert_eq!(
        with(&|p| p.deny = vec!["Bash(rm -rf *)".into()]),
        "coding_sandbox_rule_present"
    );
    for workspace in ["/Users/me/repo", "/workspace/../etc", "/workspace/", "rel"] {
        assert_eq!(
            with(&|p| p.workspace = workspace.into()),
            "coding_workspace_invalid",
            "{workspace}"
        );
    }
    assert_eq!(
        with(&|p| p.sandbox.as_mut().unwrap().binding_identity = "nope".into()),
        "coding_sandbox_binding_invalid"
    );

    let target = bound_target(CodingPermissionMode::Ask);
    assert_eq!(refusal(&target, None), "mcp_endpoint_missing");
    let mut prompt = sandbox_broker();
    prompt.permission_prompt_tool = Some("mcp__agentkit__permission_prompt".into());
    assert_eq!(
        refusal(&target, Some(&prompt)),
        "coding_sandbox_permission_host_present"
    );
    for names in [
        vec![],
        vec!["mcp__other__sandbox_run".to_owned()],
        vec!["mcp__agentkit__".to_owned()],
        vec!["mcp__agentkit__a,Bash".to_owned()],
        vec!["Bash".to_owned()],
    ] {
        let mut spec = sandbox_broker();
        spec.broker_tool_names = names.clone();
        assert_eq!(
            refusal(&target, Some(&spec)),
            "mcp_endpoint_shape",
            "{names:?}"
        );
    }

    // Off until qualified: `coding` alone never admits a bound launch.
    let mut unqualified = bound_target(CodingPermissionMode::Ask);
    unqualified.capabilities.flags.insert(
        "sandboxed-coding".into(),
        CapabilityState::Unsupported {
            reason: "no record".into(),
        },
    );
    assert_eq!(
        refusal(&unqualified, Some(&broker)),
        "capability_unsupported"
    );
    unqualified.capabilities.flags.insert(
        "sandboxed-coding".into(),
        CapabilityState::Capable {
            reason: "floor met".into(),
        },
    );
    assert_eq!(
        refusal(&unqualified, Some(&broker)),
        "capability_unsupported"
    );
    unqualified.capabilities.flags.remove("sandboxed-coding");
    assert_eq!(refusal(&unqualified, Some(&broker)), "capability_unknown");
}
