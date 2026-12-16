//! `Coding` profile launch shape (ADR 0043, AGENTKIT-199).
//!
//! The CLI runs in the granted workspace with a frozen built-in tool set.
//! Every permission decision goes to the broker's permission prompt tool
//! (`--permission-prompts host`). Isolation stays as for Chat: no ambient
//! setting sources, strict MCP config, slash commands and skills off, and
//! policy only from the pinned per-run settings file.
//!
//! Mode mapping (spec §8.1, spike Q-10 on CLI 2.1.336):
//!
//! | mode | `--permission-mode` | pinned rules |
//! |---|---|---|
//! | `Ask` | `default` | deny list |
//! | `AutoEdit` | `acceptEdits` | deny list; `ask: ["Bash"]` |
//! | `FullAuto` | `default` + `--allowedTools` = the tool set, file tools scoped to `./**`, never `Bash` | deny list; `ask: ["Bash"]` |
//! | `Plan` | `plan` | deny list; `ask: ["Bash"]` |
//!
//! `--safe-mode` is never passed: on CLI 2.1.336 it drops MCP servers, so
//! the CLI exits 1 because the `--permission-prompt-tool` is not found
//! (live check 2026-12-04, AGENTKIT-191).
//!
//! A policy bound to a sandbox workspace (ADR 0050) takes a separate
//! branch: the base argv's `--tools ""` and `--permission-prompts none`
//! stay, `--allowedTools` is exactly the broker's tools, no prompt tool
//! and no `--permission-mode` are passed, the pinned settings deny every
//! built-in name ([`BOUND_DENIED_BUILTINS`]), the working directory is the
//! private `<run_root>/cwd`, and `MCP_TOOL_TIMEOUT` follows the frozen
//! broker limits ([`bound_mcp_request_budget_ms`]). It needs the
//! `sandboxed-coding` capability. Host-mode launches are unchanged.

use std::path::Path;

use agentkit_native::{
    BrokerLimits, CodingPermissionMode, CodingPolicy, McpEndpointSpec, NativeExecutionTarget,
    NativeRefusal,
};
use serde_json::json;

use super::BROKER_MCP_REQUEST_BUDGET_MS;

/// Deny rules pinned for every Coding turn. Verified form (spike Q-10):
/// `Bash(rm -rf *)` blocked without reaching the host.
pub(crate) const BASE_DENY: &[&str] = &["Bash(rm -rf *)"];

/// Vendor turns a Coding attempt may take before the CLI stops.
pub const CODING_MAX_TURNS: u32 = 50;

/// Largest CLAUDE.md accepted as context (bytes).
pub const CLAUDE_MD_MAX_BYTES: u64 = 64 * 1024;

fn refusal(code: &str, message: impl Into<String>) -> NativeRefusal {
    NativeRefusal::new(code, message, false)
}

/// The coding policy of a validated Coding target.
pub(crate) fn policy(target: &NativeExecutionTarget) -> Result<&CodingPolicy, NativeRefusal> {
    target
        .coding
        .as_ref()
        .ok_or_else(|| refusal("coding_policy_missing", "a Coding target needs its policy"))
}

/// Built-in tool names a sandbox-bound turn denies in its pinned settings,
/// as a second wall behind `--tools ""` (ADR 0050 section 1): every name in
/// the Tool column of the vendor tools reference
/// (<https://code.claude.com/docs/en/tools-reference>, read 2026-12-10),
/// in table order, including removed and surface-specific tools. A copy of
/// that column is checked in at
/// `tests/fixtures/tools-reference-2026-12-10.txt`; the list is refreshed
/// with the `sandboxed-coding` qualification.
pub const BOUND_DENIED_BUILTINS: &[&str] = &[
    "Agent",
    "Artifact",
    "AskUserQuestion",
    "Bash",
    "CronCreate",
    "CronDelete",
    "CronList",
    "Edit",
    "EndConversation",
    "EnterPlanMode",
    "EnterWorktree",
    "ExitPlanMode",
    "ExitWorktree",
    "Glob",
    "Grep",
    "ListAgents",
    "ListMcpResourcesTool",
    "ListPlugins",
    "ListSkills",
    "LSP",
    "Monitor",
    "NotebookEdit",
    "PowerShell",
    "propose_skills",
    "PushNotification",
    "Read",
    "ReadMcpResourceTool",
    "RemoteTrigger",
    "REPL",
    "ReportFindings",
    "ScheduleWakeup",
    "SearchPlugins",
    "SearchSkills",
    "SendFeedback",
    "SendMessage",
    "SendUserFile",
    "ShareOnboardingGuide",
    "Skill",
    "SubagentHandback",
    "SuggestPluginInstall",
    "SuggestSkills",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskOutput",
    "TaskStop",
    "TaskUpdate",
    "TodoWrite",
    "ToolSearch",
    "WaitForMcpServers",
    "WebFetch",
    "WebSearch",
    "Workflow",
    "Write",
];

/// Margin the vendor MCP request budget keeps above the broker's approval
/// gate plus effect timeout (review R5, ADR 0050 section 2).
const MCP_BUDGET_MARGIN_MS: i64 = 60_000;

/// Whether `target` is a Coding target bound to a sandbox workspace.
pub(crate) fn is_bound(target: &NativeExecutionTarget) -> bool {
    target.profile == agentkit_native::NativeProfile::Coding
        && target.coding.as_ref().is_some_and(CodingPolicy::is_bound)
}

/// Vendor MCP request budget (`MCP_TOOL_TIMEOUT`, ms) of a bound launch:
/// the frozen approval gate plus effect timeout plus a margin, never below
/// the host-mode budget. Without frozen limits the broker defaults apply,
/// which gives the host-mode budget.
pub fn bound_mcp_request_budget_ms(limits: Option<&BrokerLimits>) -> i64 {
    let limits = limits.copied().unwrap_or_default();
    limits
        .authorize_timeout_ms
        .max(0)
        .saturating_add(limits.call_timeout_ms.max(0))
        .saturating_add(MCP_BUDGET_MARGIN_MS)
        .max(BROKER_MCP_REQUEST_BUDGET_MS)
}

/// Shape checks for a sandbox-bound Coding target (ADR 0050 section 1):
/// guest workspace, no built-in tool or rule, a well-formed binding, and a
/// broker that serves tools but no permission prompt tool.
fn validate_bound(
    policy: &CodingPolicy,
    mcp: Option<&McpEndpointSpec>,
) -> Result<(), NativeRefusal> {
    if !agentkit_native::is_valid_guest_workspace(&policy.workspace) {
        return Err(refusal(
            "coding_workspace_invalid",
            "a bound workspace must be a guest folder under /workspace/",
        ));
    }
    if !policy.tools.is_empty() {
        return Err(refusal(
            "coding_sandbox_tools_present",
            "a bound Coding turn loads no built-in tool",
        ));
    }
    if !policy.deny.is_empty() {
        return Err(refusal(
            "coding_sandbox_rule_present",
            "a bound Coding turn carries no built-in deny rule",
        ));
    }
    let identity = policy
        .sandbox
        .as_ref()
        .map_or("", |s| s.binding_identity.as_str());
    if !agentkit_native::is_valid_binding_identity(identity) {
        return Err(refusal(
            "coding_sandbox_binding_invalid",
            "the binding identity must be 64 lowercase hex characters",
        ));
    }
    let spec = mcp.ok_or_else(|| {
        refusal(
            "mcp_endpoint_missing",
            "a bound Coding turn runs its tools through the broker endpoint",
        )
    })?;
    let prefix = format!("mcp__{}__", spec.server_name);
    if spec.server_name.trim().is_empty()
        || spec.broker_tool_names.is_empty()
        || spec.broker_tool_names.iter().any(|name| {
            name.contains(',') || name.len() <= prefix.len() || !name.starts_with(&prefix)
        })
    {
        return Err(refusal(
            "mcp_endpoint_shape",
            "a bound broker needs a server name and exact tool names on that server",
        ));
    }
    if spec.permission_prompt_tool.is_some() {
        return Err(refusal(
            "coding_sandbox_permission_host_present",
            "a bound Coding turn has no permission prompt host; every approval is a broker tool's",
        ));
    }
    Ok(())
}

/// Shape checks beyond the shared capability validation.
pub(crate) fn validate(
    target: &NativeExecutionTarget,
    mcp: Option<&McpEndpointSpec>,
) -> Result<(), NativeRefusal> {
    let policy = policy(target)?;
    if policy.is_bound() {
        return validate_bound(policy, mcp);
    }
    if !Path::new(&policy.workspace).is_absolute() {
        return Err(refusal(
            "coding_workspace_invalid",
            "the granted workspace must be an absolute path",
        ));
    }
    if policy.tools.is_empty() {
        return Err(refusal(
            "coding_tools_empty",
            "no built-in tool was granted",
        ));
    }
    if let Some(bad) = policy
        .tools
        .iter()
        .chain(&policy.deny)
        .find(|entry| entry.trim().is_empty() || entry.contains(','))
    {
        return Err(refusal(
            "coding_rule_invalid",
            format!("tool or rule {bad:?} is empty or contains a comma"),
        ));
    }
    let spec = mcp.ok_or_else(|| {
        refusal(
            "mcp_endpoint_missing",
            "Coding routes permissions through the broker endpoint",
        )
    })?;
    let prompt_tool = spec.permission_prompt_tool.as_deref().unwrap_or_default();
    if !prompt_tool.starts_with(&format!("mcp__{}__", spec.server_name)) {
        return Err(refusal(
            "permission_host_missing",
            "Coding needs the broker's permission prompt tool on its own server",
        ));
    }
    Ok(())
}

/// `--permission-mode` value for a mode. Never `bypassPermissions`.
pub(crate) fn permission_mode_arg(mode: CodingPermissionMode) -> &'static str {
    match mode {
        CodingPermissionMode::Ask => "default",
        CodingPermissionMode::AutoEdit => "acceptEdits",
        // Not `dontAsk`: it denies `ask` rules without reaching the host
        // (live check 2026-12-04), and shell must reach the host. The
        // scoped allow rules make workspace file work prompt-free.
        CodingPermissionMode::FullAuto => "default",
        CodingPermissionMode::Plan => "plan",
    }
}

/// Rewrites the shared base argv for Coding and appends the profile flags.
/// Returns the tool names the CLI may call without a prompt.
pub(crate) fn shape_argv(
    argv: &mut Vec<String>,
    policy: &CodingPolicy,
    spec: &McpEndpointSpec,
) -> Vec<String> {
    set_flag_value(argv, "--tools", policy.tools.join(","));
    set_flag_value(argv, "--permission-prompts", "host".to_owned());
    argv.push("--permission-prompt-tool".into());
    argv.push(spec.permission_prompt_tool.clone().unwrap_or_default());
    argv.push("--permission-mode".into());
    argv.push(permission_mode_arg(policy.permission_mode).into());
    let mut preapproved = spec.broker_tool_names.clone();
    if policy.permission_mode == CodingPermissionMode::FullAuto {
        for rule in policy.tools.iter().filter_map(|tool| full_auto_rule(tool)) {
            if !preapproved.contains(&rule) {
                preapproved.push(rule);
            }
        }
    }
    if !preapproved.is_empty() {
        argv.push("--allowedTools".into());
        argv.push(preapproved.join(","));
    }
    preapproved
}

/// Appends the bound profile flags (ADR 0050 section 1). The base argv
/// already turns every built-in off (`--tools ""`) and every prompt off
/// (`--permission-prompts none`); no prompt tool and no permission mode
/// are passed. Returns the preapproved names: exactly the broker's tools.
pub(crate) fn shape_bound_argv(argv: &mut Vec<String>, spec: &McpEndpointSpec) -> Vec<String> {
    argv.push("--allowedTools".into());
    argv.push(spec.broker_tool_names.join(","));
    spec.broker_tool_names.clone()
}

/// Pinned settings of a bound turn: deny every built-in name
/// ([`BOUND_DENIED_BUILTINS`]); no `ask` rule.
pub(crate) fn bound_settings_value() -> serde_json::Value {
    json!({ "permissions": { "deny": BOUND_DENIED_BUILTINS } })
}

/// `full_auto` allow rule for a granted tool. A bare `Read` allow rule
/// also covers files outside the workspace (live check 2026-12-04, CLI
/// 2.1.336), so file tools are scoped to the working directory. `Bash` cannot be scoped by
/// path, so it is never preapproved: the pinned `ask` rule sends every
/// shell command to the host (owner decision 2026-12-04). Anything not
/// allowed (file work outside the workspace) also reaches the host.
///
/// The subagent tool (`Agent`, formerly `Task`) is never preapproved either:
/// a delegation starts a child the owner should see start, and its own tool
/// calls still go through the same permission mode and host.
fn full_auto_rule(tool: &str) -> Option<String> {
    match tool {
        "Bash" | "Agent" | "Task" => None,
        "Read" | "Glob" | "Grep" => Some("Read(./**)".to_owned()),
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => Some("Edit(./**)".to_owned()),
        other => Some(other.to_owned()),
    }
}

fn set_flag_value(argv: &mut [String], flag: &str, value: String) {
    if let Some(index) = argv.iter().position(|arg| arg == flag)
        && let Some(slot) = argv.get_mut(index + 1)
    {
        *slot = value;
    }
}

/// Pinned `settings.json` for a Coding turn: deny rules always, plus the
/// `Bash` ask rule under `AutoEdit` (acceptEdits alone auto-approves
/// filesystem commands, spike Q-10), `FullAuto` (shell is never
/// preapproved) and `Plan` (read-only mode must not run shell unasked),
/// and `plansDirectory` ([`super::PLANS_DIRECTORY`]).
pub fn coding_settings_json(policy: &CodingPolicy) -> String {
    format!("{}\n", coding_settings_value(policy))
}

/// The pinned Coding settings as a JSON object ([`coding_settings_json`]).
pub(crate) fn coding_settings_value(policy: &CodingPolicy) -> serde_json::Value {
    let deny: Vec<&str> = BASE_DENY
        .iter()
        .copied()
        .chain(policy.deny.iter().map(String::as_str))
        .collect();
    let mut permissions = json!({ "deny": deny });
    // Plan mode is read-only by intent, yet the CLI runs Bash there without
    // asking (F-18): every mode but `Ask` (default mode already prompts)
    // pins the ask rule.
    if matches!(
        policy.permission_mode,
        CodingPermissionMode::AutoEdit
            | CodingPermissionMode::FullAuto
            | CodingPermissionMode::Plan
    ) {
        permissions["ask"] = json!(["Bash"]);
    }
    json!({ "permissions": permissions, "plansDirectory": super::PLANS_DIRECTORY })
}

/// Reads the workspace `CLAUDE.md` as bounded, untrusted context (spec
/// D-02): the caller passes the text as a user-turn context block, never
/// as system text. `Ok(None)` when absent; refused when too large or not
/// UTF-8. Symlinks are not followed out of the workspace.
pub fn read_workspace_claude_md(workspace: &Path) -> Result<Option<String>, NativeRefusal> {
    let path = workspace.join("CLAUDE.md");
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(refusal("claude_md_unreadable", error.to_string())),
    };
    if !meta.is_file() {
        return Err(refusal(
            "claude_md_not_regular",
            "CLAUDE.md must be a regular file inside the workspace",
        ));
    }
    if meta.len() > CLAUDE_MD_MAX_BYTES {
        return Err(refusal(
            "claude_md_too_large",
            format!("CLAUDE.md exceeds {CLAUDE_MD_MAX_BYTES} bytes"),
        ));
    }
    let bytes = std::fs::read(&path).map_err(|e| refusal("claude_md_unreadable", e.to_string()))?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| refusal("claude_md_not_utf8", "CLAUDE.md is not UTF-8"))
}
