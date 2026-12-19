//! Coding permission guard. Port of `packages/toolpacks-coding/src/guard.ts`.
//!
//! The role ceilings (`ROLE_CEILING`) are adapted from OneMind
//! (`src-ts/src/code/tool-authority.ts`, MIT). Modes and the `ToolGuard`
//! port are AgentKit's own.
//!
//! The approvable verdicts (`approval_required:`, `plan_approval_required:`)
//! carry their reason, preview, and requested mode in
//! [`ToolGuardVerdict::AwaitingHuman`]; the host wrapper turns one into the
//! durable human request (ADR 0019). Reason strings stay byte-identical to
//! TypeScript; final refusals (role ceiling, plan-mode blocks) carry no
//! approval and cannot be answered open.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use agentkit_governance::{
    ApprovalAsk, GovernanceResult, ToolGuard, ToolGuardContext, ToolGuardVerdict,
};
use async_trait::async_trait;

use agentkit_core::permission::{
    BlockedFinal, PLAN_MODE_BLOCKED_HINT, PermissionDecision, classify_capability, decide,
    role_ceiling_allows,
};

use crate::command_policy::{CommandClass, classify_shell_command, shell_args_of};
use crate::exec_tools::{process_env, sanitized_env};
use crate::plan_tool::SUBMIT_PLAN_TOOL_NAME;
use crate::shell_analysis::{AnalysisContext, ShellVerdict, analyze};
use crate::types::{CodingMode, CodingPermissionAuthority, CodingRole, PermissionContext};

/// The namespace the coding contributor registers under.
pub const CODING_NAMESPACE: &str = "coding";

pub struct CodingPermissionGuardOptions {
    /// The mode to use when the session's own authority states none.
    pub mode: CodingMode,
    pub role: Option<CodingRole>,
    /// Host-owned per-session mode/role/plan state.
    pub authority: Option<Arc<dyn CodingPermissionAuthority>>,
    /// Tool names whose approval request is a PLAN approval.
    pub plan_tool_names: Option<Vec<String>>,
}

/// Judges only tools in the `coding` namespace; anything else gets no
/// opinion (`allowed: true`), because guards compose with AND. A role
/// ceiling always wins over the mode, and NO mode — including `full_auto` —
/// lifts one: a supervisor stays read-only because the ceiling is checked
/// first and its refusal carries no `approval`, so no human answer can
/// reopen it.
///
/// `ask` and `auto_edit` answer `approval_required` for the classes they
/// would need a human for. `plan` is stricter: writes and commands are
/// refused FINAL, because a per-call approval in plan mode would let the
/// model walk through the door one small edit at a time; escalation is a
/// plan the human approves as a whole, which the host records as a durable
/// grant.
pub struct CodingPermissionGuard {
    default_role: CodingRole,
    configured_mode: CodingMode,
    authority: Option<Arc<dyn CodingPermissionAuthority>>,
    plan_tools: Vec<String>,
    tests_in_auto_edit: bool,
    workspace_root: Option<PathBuf>,
    /// The environment commands run under; `None` = the process environment,
    /// the same choice the pack makes at spawn.
    environment: Option<HashMap<String, String>>,
}

impl CodingPermissionGuard {
    pub fn new(options: CodingPermissionGuardOptions) -> Self {
        Self {
            default_role: options.role.unwrap_or(CodingRole::Implementer),
            configured_mode: options.mode,
            authority: options.authority,
            plan_tools: options
                .plan_tool_names
                .unwrap_or_else(|| vec![SUBMIT_PLAN_TOOL_NAME.to_owned()]),
            tests_in_auto_edit: false,
            workspace_root: None,
            environment: None,
        }
    }

    /// Gives the guard the workspace root, which switches on the shell
    /// analyzer (ADR 0044): a `run_command` it proves read-only runs without
    /// a prompt in every mode, `ask` included. Without a root (or with a
    /// relative one) the analyzer is never used and nothing changes. Give it
    /// only when commands run under the sandbox (`SandboxMode::Required`):
    /// the proof of a command that walks a folder leans on Seatbelt's
    /// sensitive-file denies, so off macOS (the Linux sandbox cannot deny
    /// names inside the root) such commands are never proven.
    #[must_use]
    pub fn with_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    /// The environment the pack spawns commands with (its `environment`
    /// option). The analyzer proves nothing when that environment can change
    /// what bash runs (`BASH_ENV`, `ENV`, ...). Without it the guard reads
    /// the process environment, like the pack does when it has none; a host
    /// that gives the pack an explicit environment must give it here too.
    #[must_use]
    pub fn with_environment(mut self, environment: Option<HashMap<String, String>>) -> Self {
        self.environment = environment;
        self
    }

    /// True when the analyzer proves this `run_command` read-only. The token
    /// classifier's `HighRisk` verdict always wins over the analyzer.
    fn analyzer_proves_read_only(&self, name: &str, args: Option<&Value>) -> bool {
        let (true, Some(root), Some(shell)) = (
            name == "run_command",
            self.workspace_root.as_deref(),
            args.and_then(shell_args_of),
        ) else {
            return false;
        };
        // A field the analyzer does not know could change the shell, the
        // program, the environment or stdin.
        if !args
            .and_then(Value::as_object)
            .is_some_and(|map| map.keys().all(|k| RUN_COMMAND_FIELDS.contains(&k.as_str())))
        {
            return false;
        }
        if classify_shell_command(&shell.command) == CommandClass::HighRisk {
            return false;
        }
        let cwd = match shell.cwd.as_deref() {
            Some(cwd) => root.join(cwd),
            None => root.to_path_buf(),
        };
        let base = self.environment.clone().unwrap_or_else(process_env);
        let env = sanitized_env(&base, "/analysis");
        analysis_proves(&shell.command, root, &cwd, &env)
    }

    /// Lets `run_tests` run without a prompt in `auto_edit` (off by default).
    /// The tool can only run the commands the host configured for the
    /// workspace, but those are repository scripts, so a host turns this on
    /// only when its user agreed to run them unprompted. `ask`, `plan` and
    /// `read_only` are unchanged, and the high-risk command guard still asks
    /// for a high-risk configured command.
    #[must_use]
    pub fn allow_tests_in_auto_edit(mut self, allow: bool) -> Self {
        self.tests_in_auto_edit = allow;
        self
    }
}

#[async_trait]
impl ToolGuard for CodingPermissionGuard {
    async fn can_execute(&self, context: &ToolGuardContext) -> GovernanceResult<ToolGuardVerdict> {
        if context.namespace != CODING_NAMESPACE {
            return Ok(ToolGuardVerdict::Allowed);
        }
        let name = context.tool.name.clone();
        let Some(tool_class) = classify_capability(&context.tool.capability) else {
            return Ok(ToolGuardVerdict::Refused(format!(
                "unknown_capability: {} ({})",
                name, context.tool.capability
            )));
        };
        let chat = PermissionContext {
            chat_id: context.contribution.chat_id.clone(),
            run_id: Some(context.contribution.run_id.clone()),
        };
        let role = match &self.authority {
            Some(authority) => authority.role_of(&chat).await?.unwrap_or(self.default_role),
            None => self.default_role,
        };
        if !role_ceiling_allows(role, tool_class) {
            return Ok(ToolGuardVerdict::Refused(format!(
                "role_ceiling: {} may not use {} tools ({})",
                role.as_str(),
                tool_class.as_str(),
                name
            )));
        }
        let mode = match &self.authority {
            Some(authority) => authority
                .mode_of(&chat)
                .await?
                .unwrap_or(self.configured_mode),
            None => self.configured_mode,
        };
        let is_plan_tool = self.plan_tools.iter().any(|plan| plan == &name);
        // Spec 10 (U5): every mode but `ask` runs a read-only shell command
        // without a prompt. Every other call keeps the matrix verdict.
        if !matches!(mode, CodingMode::Ask)
            && !is_plan_tool
            && is_read_only_command(&name, context.arguments.as_ref())
        {
            return Ok(ToolGuardVerdict::Allowed);
        }
        // ADR 0044: a command the analyzer proves read-only needs no prompt in
        // any mode. The role ceiling above has already been applied.
        if !is_plan_tool && self.analyzer_proves_read_only(&name, context.arguments.as_ref()) {
            return Ok(ToolGuardVerdict::Allowed);
        }
        if self.tests_in_auto_edit && matches!(mode, CodingMode::AutoEdit) && name == "run_tests" {
            return Ok(ToolGuardVerdict::Allowed);
        }
        match decide(mode, tool_class, is_plan_tool) {
            PermissionDecision::Allowed => Ok(ToolGuardVerdict::Allowed),
            PermissionDecision::PlanApprovalRequired => {
                Ok(ToolGuardVerdict::AwaitingHuman(ApprovalAsk {
                    reason: format!("plan_approval_required: {name}"),
                    preview: plan_preview(context.arguments.as_ref()),
                    requested_mode: plan_requested_mode(context.arguments.as_ref()),
                    uncertainty_generation: None,
                }))
            }
            PermissionDecision::BlockedFinal(BlockedFinal::PlanMode { tool_class }) => {
                Ok(ToolGuardVerdict::Refused(format!(
                    "{PLAN_MODE_BLOCKED_HINT} ({name} is a {} tool)",
                    tool_class.as_str()
                )))
            }
            PermissionDecision::BlockedFinal(BlockedFinal::ReadOnly) => Ok(
                ToolGuardVerdict::Refused(format!("read_only: {name} is not allowed")),
            ),
            PermissionDecision::ApprovalRequired => {
                Ok(ToolGuardVerdict::AwaitingHuman(ApprovalAsk {
                    reason: format!("approval_required: {name}"),
                    preview: None,
                    requested_mode: None,
                    uncertainty_generation: None,
                }))
            }
        }
    }
}

/// `run_command` whose live command classifies ReadOnly. A call without
/// readable arguments is not one.
fn is_read_only_command(name: &str, args: Option<&Value>) -> bool {
    name == "run_command"
        && args
            .and_then(shell_args_of)
            .is_some_and(|args| classify_shell_command(&args.command) == CommandClass::ReadOnly)
}

/// The `run_command` arguments the analyzer understands: `command`, the
/// working directory (and its aliases) and the timeout (and its alias).
const RUN_COMMAND_FIELDS: &[&str] = &[
    "command",
    "directory",
    "cwd",
    "workdir",
    "timeout",
    "timeoutMs",
];

fn analysis_proves(command: &str, root: &Path, cwd: &Path, env: &HashMap<String, String>) -> bool {
    analyze(
        command,
        &AnalysisContext {
            root,
            cwd,
            env,
            secret_denies: crate::sandbox_linux::confinement_denies_root_secrets(),
        },
    )
    .verdict
        == ShellVerdict::ProvenReadOnly
}

/// The mode the plan asks for; recorded for the human, never obeyed.
fn plan_requested_mode(args: Option<&Value>) -> Option<String> {
    args?.get("mode")?.as_str().map(str::to_owned)
}

/// The text the human is asked to approve a plan on.
fn plan_preview(args: Option<&Value>) -> Option<String> {
    let args = args?;
    let plan = args.get("plan")?.as_str()?;
    if plan.trim().is_empty() {
        return None;
    }
    Some(match args.get("mode").and_then(Value::as_str) {
        Some(mode) => format!(
            "{plan}

(requested mode: {mode})"
        ),
        None => plan.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentkit_core::{ToolDefinition, ToolLimits};
    use agentkit_governance::ToolContributionContext;
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;

    fn context(capability: &str, name: &str, namespace: &str) -> ToolGuardContext {
        ToolGuardContext {
            contribution: ToolContributionContext {
                chat_id: Some("chat-1".into()),
                durable: None,
                run_id: "run-1".into(),
                scope_id: None,
                actor: Value::Null,
                actor_id: None,
                bindings: vec![],
                limits: ToolLimits::default(),
                cancellation: CancellationToken::new(),
                has_primary_binding: true,
                timeout_ms: 5_000,
            },
            namespace: namespace.to_owned(),
            arguments: None,
            tool: ToolDefinition {
                name: name.to_owned(),
                version: "1".into(),
                effect: "read".into(),
                capability: capability.to_owned(),
                description: String::new(),
                input_schema: json!({}),
                output_schema: None,
                timeout_ms: None,
                examples: vec![],
            },
        }
    }

    async fn verdict(guard: &CodingPermissionGuard, capability: &str, name: &str) -> String {
        match guard
            .can_execute(&context(capability, name, CODING_NAMESPACE))
            .await
            .unwrap()
        {
            ToolGuardVerdict::Allowed => String::new(),
            ToolGuardVerdict::Refused(reason) => reason,
            ToolGuardVerdict::AwaitingHuman(ask) => ask.reason,
        }
    }

    fn guard(mode: CodingMode, role: Option<CodingRole>) -> CodingPermissionGuard {
        CodingPermissionGuard::new(CodingPermissionGuardOptions {
            mode,
            role,
            authority: None,
            plan_tool_names: None,
        })
    }

    #[tokio::test]
    async fn foreign_namespaces_get_no_opinion() {
        let guard = guard(CodingMode::ReadOnly, None);
        let verdict = match guard
            .can_execute(&context("fs.write", "write_file", "other"))
            .await
            .unwrap()
        {
            ToolGuardVerdict::Allowed => "allowed",
            ToolGuardVerdict::Refused(_) => "refused",
            ToolGuardVerdict::AwaitingHuman(_) => "awaiting_human",
        };
        assert_eq!(verdict, "allowed");
    }

    #[tokio::test]
    async fn unknown_capability_is_refused() {
        let guard = guard(CodingMode::FullAuto, None);
        assert_eq!(
            verdict(&guard, "nonsense", "x_tool").await,
            "unknown_capability: x_tool (nonsense)"
        );
    }

    #[tokio::test]
    async fn role_matrix() {
        // supervisor: read only, even in full_auto, and the ceiling is final.
        let supervisor = guard(CodingMode::FullAuto, Some(CodingRole::Supervisor));
        assert_eq!(verdict(&supervisor, "fs.read", "read_file").await, "");
        assert_eq!(
            verdict(&supervisor, "fs.write", "edit_file").await,
            "role_ceiling: supervisor may not use write tools (edit_file)"
        );
        assert_eq!(
            verdict(&supervisor, "process.exec", "run_command").await,
            "role_ceiling: supervisor may not use exec tools (run_command)"
        );
        // reviewer: no writes.
        let reviewer = guard(CodingMode::FullAuto, Some(CodingRole::Reviewer));
        assert_eq!(
            verdict(&reviewer, "fs.write", "edit_file").await,
            "role_ceiling: reviewer may not use write tools (edit_file)"
        );
        assert_eq!(verdict(&reviewer, "process.exec", "run_command").await, "");
    }

    #[tokio::test]
    async fn mode_matrix() {
        for (mode, cases) in [
            (
                CodingMode::Ask,
                [
                    ("fs.read", ""),
                    ("fs.write", "approval_required: edit_file"),
                    ("process.exec", "approval_required: run_command"),
                ],
            ),
            (
                CodingMode::AutoEdit,
                [
                    ("fs.read", ""),
                    ("fs.write", ""),
                    ("process.exec", "approval_required: run_command"),
                ],
            ),
            (
                CodingMode::FullAuto,
                [("fs.read", ""), ("fs.write", ""), ("process.exec", "")],
            ),
            (
                CodingMode::ReadOnly,
                [
                    ("fs.read", ""),
                    ("fs.write", "read_only: edit_file is not allowed"),
                    ("process.exec", "read_only: run_command is not allowed"),
                ],
            ),
        ] {
            let guard = guard(mode, None);
            for (capability, expected) in cases {
                let name = match capability {
                    "fs.write" => "edit_file",
                    "process.exec" => "run_command",
                    _ => "read_file",
                };
                assert_eq!(
                    verdict(&guard, capability, name).await,
                    expected,
                    "mode {} capability {}",
                    mode.as_str(),
                    capability
                );
            }
        }
    }

    #[tokio::test]
    async fn plan_mode_is_final_except_reads_and_plan_submission() {
        let guard = guard(CodingMode::Plan, None);
        assert_eq!(verdict(&guard, "fs.read", "read_file").await, "");
        assert!(
            verdict(&guard, "fs.write", "edit_file")
                .await
                .starts_with("plan mode:")
        );
        assert!(
            verdict(&guard, "process.exec", "run_command")
                .await
                .starts_with("plan mode:")
        );
        assert_eq!(
            verdict(
                &guard,
                crate::plan_tool::SUBMIT_PLAN_CAPABILITY,
                SUBMIT_PLAN_TOOL_NAME,
            )
            .await,
            "plan_approval_required: submit_plan"
        );
    }

    async fn command_verdict(guard: &CodingPermissionGuard, name: &str, command: &str) -> String {
        let mut context = context("process.exec", name, CODING_NAMESPACE);
        context.arguments = Some(json!({ "command": command }));
        match guard.can_execute(&context).await.unwrap() {
            ToolGuardVerdict::Allowed => String::new(),
            ToolGuardVerdict::Refused(reason) => reason,
            ToolGuardVerdict::AwaitingHuman(ask) => ask.reason,
        }
    }

    #[tokio::test]
    async fn read_only_and_plan_modes_run_read_only_commands_only() {
        let read_only = guard(CodingMode::ReadOnly, None);
        for command in ["git status", "ls -la src", "cat README.md"] {
            assert_eq!(
                command_verdict(&read_only, "run_command", command).await,
                "",
                "{command}"
            );
        }
        for command in ["npm install", "cargo test", "cat x > y", "git push"] {
            assert_eq!(
                command_verdict(&read_only, "run_command", command).await,
                "read_only: run_command is not allowed",
                "{command}"
            );
        }
        assert_eq!(
            command_verdict(&read_only, "run_tests", "git status").await,
            "read_only: run_tests is not allowed"
        );
        let plan = guard(CodingMode::Plan, None);
        assert_eq!(
            command_verdict(&plan, "run_command", "git diff HEAD").await,
            ""
        );
        assert!(
            command_verdict(&plan, "run_command", "npm install")
                .await
                .starts_with("plan mode:")
        );
        // Other modes keep today's verdict for the same command.
        let ask = guard(CodingMode::Ask, None);
        assert_eq!(
            command_verdict(&ask, "run_command", "git status").await,
            "approval_required: run_command"
        );
        // The role ceiling still wins.
        let supervisor = guard(CodingMode::ReadOnly, Some(CodingRole::Supervisor));
        assert_eq!(
            command_verdict(&supervisor, "run_command", "git status").await,
            "role_ceiling: supervisor may not use exec tools (run_command)"
        );
    }

    #[tokio::test]
    async fn auto_edit_and_full_auto_run_read_only_commands_without_a_prompt() {
        for mode in [CodingMode::AutoEdit, CodingMode::FullAuto] {
            let guard = guard(mode, None);
            for command in ["cat a; ls; cat b", "git status", "cat a | head -n 5"] {
                assert_eq!(
                    command_verdict(&guard, "run_command", command).await,
                    "",
                    "{command}"
                );
            }
        }
        let ask = guard(CodingMode::Ask, None);
        assert_eq!(
            command_verdict(&ask, "run_command", "cat a; ls").await,
            "approval_required: run_command"
        );
        // A high-risk part keeps the whole command out of ReadOnly, so
        // HighRiskCommandGuard still forces a fresh approval in full_auto.
        assert_eq!(classify_shell_command("ls; rm x"), CommandClass::HighRisk);
    }

    fn rooted(mode: CodingMode, role: Option<CodingRole>) -> CodingPermissionGuard {
        guard(mode, role)
            .with_workspace_root("/w/root")
            .with_environment(Some(HashMap::new()))
    }

    #[tokio::test]
    async fn a_shell_changing_environment_or_field_voids_the_proof() {
        let env = |pairs: &[(&str, &str)]| {
            Some(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect::<HashMap<_, _>>(),
            )
        };
        let with = |environment| rooted(CodingMode::Ask, None).with_environment(environment);
        assert_eq!(
            command_verdict(&with(env(&[("PATH", "/bin")])), "run_command", "cat a").await,
            ""
        );
        // `CDPATH` is dropped from the spawned environment, so it is harmless.
        assert_eq!(
            command_verdict(&with(env(&[("CDPATH", "/")])), "run_command", "cat a").await,
            ""
        );
        for name in ["BASH_ENV", "ENV"] {
            assert_eq!(
                command_verdict(&with(env(&[(name, "/x")])), "run_command", "cat a").await,
                "approval_required: run_command",
                "{name}"
            );
        }
        let ask = rooted(CodingMode::Ask, None);
        let mut context = context("process.exec", "run_command", CODING_NAMESPACE);
        context.arguments = Some(json!({ "command": "cat a", "shell": "/bin/zsh" }));
        let verdict = match ask.can_execute(&context).await.unwrap() {
            ToolGuardVerdict::AwaitingHuman(ask) => ask.reason,
            _ => "other".to_owned(),
        };
        assert_eq!(verdict, "approval_required: run_command");
    }

    #[tokio::test]
    async fn analyzer_proven_commands_run_without_a_prompt_in_every_mode() {
        // ADR 0044 (revises spec 10 U5): `ask` runs a proven command too.
        for mode in [
            CodingMode::Ask,
            CodingMode::AutoEdit,
            CodingMode::FullAuto,
            CodingMode::Plan,
            CodingMode::ReadOnly,
        ] {
            let guard = rooted(mode, None);
            for command in [
                "cat README.md",
                "cd src && cat a.rs",
                "grep -n x README.md 2>/dev/null",
            ] {
                assert_eq!(
                    command_verdict(&guard, "run_command", command).await,
                    "",
                    "{mode:?}: {command}"
                );
            }
        }
        // The token bypass is unchanged: without a root, `ask` still asks.
        let unrooted = guard(CodingMode::Ask, None);
        assert_eq!(
            command_verdict(&unrooted, "run_command", "cat README.md").await,
            "approval_required: run_command"
        );
    }

    #[tokio::test]
    async fn unproven_and_high_risk_commands_keep_their_verdict() {
        let ask = rooted(CodingMode::Ask, None);
        for command in [
            "cat a; rm b",
            "npm install",
            "cat /etc/passwd",
            "echo hi > f",
        ] {
            assert_eq!(
                command_verdict(&ask, "run_command", command).await,
                "approval_required: run_command",
                "{command}"
            );
        }
        // The analyzer proves `git branch`, but the token classifier calls it
        // high risk and that verdict always wins.
        assert_eq!(classify_shell_command("git branch"), CommandClass::HighRisk);
        assert_eq!(
            command_verdict(&ask, "run_command", "git branch").await,
            "approval_required: run_command"
        );
        let plan = rooted(CodingMode::Plan, None);
        assert!(
            command_verdict(&plan, "run_command", "cat a; rm b")
                .await
                .starts_with("plan mode:")
        );
        // A high-risk command in full_auto is still the high-risk guard's.
        assert_eq!(classify_shell_command("ls; rm x"), CommandClass::HighRisk);
    }

    #[tokio::test]
    async fn analyzer_never_lifts_a_role_ceiling_or_covers_run_tests() {
        let supervisor = rooted(CodingMode::Ask, Some(CodingRole::Supervisor));
        assert_eq!(
            command_verdict(&supervisor, "run_command", "cat README.md").await,
            "role_ceiling: supervisor may not use exec tools (run_command)"
        );
        let ask = rooted(CodingMode::Ask, None);
        assert_eq!(
            command_verdict(&ask, "run_tests", "cat README.md").await,
            "approval_required: run_tests"
        );
    }

    #[tokio::test]
    async fn the_call_cwd_is_confined_to_the_root() {
        let ask = rooted(CodingMode::Ask, None);
        for (cwd, expected) in [
            ("src", ""),
            ("/w/root/src", ""),
            ("..", "approval_required: run_command"),
            ("/etc", "approval_required: run_command"),
        ] {
            let mut context = context("process.exec", "run_command", CODING_NAMESPACE);
            context.arguments = Some(json!({ "command": "cat a.rs", "cwd": cwd }));
            let verdict = match ask.can_execute(&context).await.unwrap() {
                ToolGuardVerdict::Allowed => String::new(),
                ToolGuardVerdict::Refused(reason) => reason,
                ToolGuardVerdict::AwaitingHuman(ask) => ask.reason,
            };
            assert_eq!(verdict, expected, "cwd {cwd}");
        }
    }

    struct FixedAuthority {
        mode: Option<CodingMode>,
        role: Option<CodingRole>,
    }

    #[async_trait]
    impl CodingPermissionAuthority for FixedAuthority {
        async fn mode_of(
            &self,
            _ctx: &PermissionContext,
        ) -> agentkit_governance::GovernanceResult<Option<CodingMode>> {
            Ok(self.mode)
        }
        async fn role_of(
            &self,
            _ctx: &PermissionContext,
        ) -> agentkit_governance::GovernanceResult<Option<CodingRole>> {
            Ok(self.role)
        }
    }

    struct FailingAuthority;

    #[async_trait]
    impl CodingPermissionAuthority for FailingAuthority {
        async fn role_of(
            &self,
            _ctx: &PermissionContext,
        ) -> agentkit_governance::GovernanceResult<Option<CodingRole>> {
            Err(agentkit_governance::GovernanceError::Port(
                "session store unreachable".into(),
            ))
        }
    }

    #[tokio::test]
    async fn run_tests_skips_the_prompt_in_auto_edit_only_when_allowed() {
        let exec = |guard: CodingPermissionGuard| async move {
            verdict(&guard, "process.exec", "run_tests").await
        };
        assert_eq!(
            exec(guard(CodingMode::AutoEdit, None)).await,
            "approval_required: run_tests",
            "off by default"
        );
        let allowed = |mode| guard(mode, None).allow_tests_in_auto_edit(true);
        assert_eq!(exec(allowed(CodingMode::AutoEdit)).await, "");
        assert_eq!(
            exec(allowed(CodingMode::Ask)).await,
            "approval_required: run_tests"
        );
        // Plan and read-only still refuse it ("" would mean allowed).
        assert_ne!(exec(allowed(CodingMode::Plan)).await, "");
        assert_eq!(
            exec(allowed(CodingMode::ReadOnly)).await,
            "read_only: run_tests is not allowed"
        );
        // Only the test tool: any other command still asks.
        assert_eq!(
            verdict(
                &allowed(CodingMode::AutoEdit),
                "process.exec",
                "run_command"
            )
            .await,
            "approval_required: run_command"
        );
        // A role ceiling still wins.
        assert!(
            exec(
                guard(CodingMode::AutoEdit, Some(CodingRole::Supervisor))
                    .allow_tests_in_auto_edit(true)
            )
            .await
            .starts_with("role_ceiling")
        );
    }

    #[tokio::test]
    async fn failing_authority_errors_rather_than_defaulting() {
        // TS: a rejecting `roleOf` throws out of the guard and host staging
        // FAILS CLOSED ("guard error" refusal). Defaulting to the configured
        // role here would let a broken authority silently grant `implementer`
        // to a supervisor session.
        let guard = CodingPermissionGuard::new(CodingPermissionGuardOptions {
            mode: CodingMode::FullAuto,
            role: None,
            authority: Some(Arc::new(FailingAuthority)),
            plan_tool_names: None,
        });
        assert!(
            guard
                .can_execute(&context("fs.write", "write_file", CODING_NAMESPACE))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn authority_overrides_configuration() {
        let guard = CodingPermissionGuard::new(CodingPermissionGuardOptions {
            mode: CodingMode::FullAuto,
            role: None,
            authority: Some(Arc::new(FixedAuthority {
                mode: Some(CodingMode::ReadOnly),
                role: Some(CodingRole::Supervisor),
            })),
            plan_tool_names: None,
        });
        assert_eq!(
            verdict(&guard, "fs.write", "edit_file").await,
            "role_ceiling: supervisor may not use write tools (edit_file)"
        );
    }
}
