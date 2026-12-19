//! `run_command` and `run_tests`: bounded shell execution under a workspace
//! lease. Port of `packages/toolpacks-coding/src/exec-tools.ts`.
//!
//! Every command takes the exclusive workspace lease before it spawns and
//! holds it until the process tree is gone, so no file mutation can race a
//! running command. The OS sandbox is opt-out (`sandbox: "off"`): with
//! `required` (the default) commands run under Seatbelt on macOS and under
//! Landlock + seccomp on Linux, and a host with neither is refused rather
//! than silently running unsandboxed.

use std::collections::{HashMap, HashSet};
use std::process::id as process_id;
use std::sync::Arc;

use agentkit_core::{Tool, ToolContext};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::args::{as_record, opt_int, opt_string, req_string};
use crate::context::{Outcome, PackEnv, ToolEffect, ToolSpec, define_tool_with_effect_context};
use crate::coordination::{AcquireWorkspaceInput, LeaseHolder};
use crate::errors::CodingError;
use crate::paths::{ConfineOptions, PathAccess, confine};
use crate::process::{RunSpec, spawn_owned_execution_authorized, startup_recovery};
use crate::sandbox::{SandboxEnvironment, SandboxPolicy, sandbox_profile, toolchain_paths};
use crate::sandbox_linux::{
    SandboxEngine, landlock_confinement, linux_unavailable_reason, sandbox_engine,
};
use crate::types::SandboxMode;

// `AUTH(?!OR)`: GIT_AUTHOR_NAME/EMAIL are commit identity, not credentials.
static SECRET_NAME: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"(?i)(TOKEN|SECRET|PASSWORD|PASSWD|KEY|CREDENTIAL|COOKIE|SESSION|PRIVATE)")
        .expect("secret name pattern")
});
static AGENT_VARS: std::sync::LazyLock<HashSet<&'static str>> =
    std::sync::LazyLock::new(|| HashSet::from(["SSH_AUTH_SOCK", "GPG_AGENT_INFO"]));
/// A URL with userinfo (`scheme://user:pass@host`) carries a credential.
static CREDENTIAL_URL: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]+@").expect("credential url pattern")
});
const MAX_COMMAND_CHARS: usize = 16_384;

/// JS `SECRET_NAME.test(name)` including the `AUTH(?!OR)` lookahead the regex
/// crate cannot express: match when some occurrence of `auth` (case-insensitive)
/// is NOT followed by `or`.
fn auth_unless_author(name: &str) -> bool {
    let bytes = name.to_lowercase();
    let bytes = bytes.as_bytes();
    let mut index = 0;
    while index + 4 <= bytes.len() {
        if &bytes[index..index + 4] == b"auth" {
            let followed_by_or = index + 6 <= bytes.len() && &bytes[index + 4..index + 6] == b"or";
            if !followed_by_or {
                return true;
            }
        }
        index += 1;
    }
    false
}

/// Process env minus secrets; PATH, HOME, LANG and TERM always survive.
pub fn sanitized_env(source: &HashMap<String, String>, scratch: &str) -> HashMap<String, String> {
    let mut env = HashMap::new();
    for (name, value) in source {
        // `CDPATH` makes `cd x` land in another directory and print it.
        if AGENT_VARS.contains(name.as_str())
            || name == "CDPATH"
            || SECRET_NAME.is_match(name)
            || auth_unless_author(name)
            || CREDENTIAL_URL.is_match(value)
        {
            continue;
        }
        env.insert(name.clone(), value.clone());
    }
    env.insert(
        "PATH".to_owned(),
        source
            .get("PATH")
            .cloned()
            .unwrap_or_else(|| "/usr/bin:/bin:/usr/sbin:/sbin".to_owned()),
    );
    env.insert(
        "HOME".to_owned(),
        source
            .get("HOME")
            .cloned()
            .unwrap_or_else(|| scratch.to_owned()),
    );
    env.insert(
        "LANG".to_owned(),
        source
            .get("LANG")
            .cloned()
            .unwrap_or_else(|| "C.UTF-8".to_owned()),
    );
    env.insert(
        "TERM".to_owned(),
        source
            .get("TERM")
            .cloned()
            .unwrap_or_else(|| "dumb".to_owned()),
    );
    env.insert("TMPDIR".to_owned(), scratch.to_owned());
    env
}

/// Process environment with Node's lossy-UTF-8 decode of every inherited
/// entry. `pub(crate)` so the standing-approval key path can read the same
/// effective environment the spawn path sanitizes and execs with.
pub(crate) fn process_env() -> HashMap<String, String> {
    // Node exposes every inherited entry with a lossy UTF-8 decode; Rust's
    // `vars()` silently DROPS non-UTF-8 pairs, so the child would lack them.
    std::env::vars_os()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// Clears the pre-spawn execution intent unless disarmed at handoff to the
/// driver. Covers every pre-handoff exit: an acquisition error (explicit
/// `clear`) and the tool future being dropped at any await (`Drop` spawns
/// the clear), so a command that never reached a driver leaves no ownership
/// record behind.
struct IntentGuard {
    coordinator: Arc<dyn crate::coordination::WorkspaceCoordinator>,
    root: String,
    execution_id: String,
    armed: bool,
}

impl IntentGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    async fn clear(&mut self) {
        if self.armed {
            let _ = self
                .coordinator
                .clear_execution_intent(&self.root, &self.execution_id)
                .await;
            // Disarmed only AFTER the clear finished: a future dropped
            // mid-clear still reaches `Drop`, which retries.
            self.armed = false;
        }
    }
}

impl Drop for IntentGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let coordinator = Arc::clone(&self.coordinator);
        let root = std::mem::take(&mut self.root);
        let execution_id = std::mem::take(&mut self.execution_id);
        runtime.spawn(async move {
            let _ = coordinator
                .clear_execution_intent(&root, &execution_id)
                .await;
            // A `record_execution_intent` dropped mid-flight may still land
            // its file write after the clear above (the write runs on the
            // blocking pool and is not cancelled with the future). Let it
            // settle, then clear once more so no intent outlives the call.
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let _ = coordinator
                .clear_execution_intent(&root, &execution_id)
                .await;
        });
    }
}

/// JS `String.prototype.slice(0, n)` counts UTF-16 code units.
fn slice_utf16(value: &str, max_units: usize) -> String {
    let units: Vec<u16> = value.encode_utf16().take(max_units).collect();
    String::from_utf16_lossy(&units)
}

struct ShellRequest {
    tool: &'static str,
    command: String,
    cwd: Option<String>,
    timeout_sec: u64,
}

#[path = "command_authority.rs"]
mod command_authority;
use command_authority::spawn_authorization;

async fn run_shell(
    env: Arc<PackEnv>,
    ctx: ToolContext,
    request: ShellRequest,
) -> Result<Outcome, CodingError> {
    let mut handed_to_driver = false;
    match run_shell_inner(env, ctx, request, &mut handed_to_driver).await {
        Err(error) if !handed_to_driver => Ok(command_not_started(&format!(
            "{}: {}",
            error.code, error.message,
        ))),
        outcome => outcome,
    }
}

fn command_not_started(message: &str) -> Outcome {
    Outcome {
        ok: false,
        text: slice_utf16(message, 500),
        summary: Some("command did not start; fresh authorization required".into()),
        truncated: false,
        warnings: vec![],
        details: Some(json!({
            "errorCode": "command_not_started", "errorMessage": message,
            "started": false, "phase": "before_spawn", "retryable": false,
            "freshApprovalRequired": true,
        })),
    }
}

async fn run_shell_inner(
    env: Arc<PackEnv>,
    ctx: ToolContext,
    request: ShellRequest,
    handed_to_driver: &mut bool,
) -> Result<Outcome, CodingError> {
    if env.is_closed() {
        return Err(CodingError::new(
            "command_not_started",
            "coding pack is closed",
        ));
    }
    let sandboxed = env.sandbox == SandboxMode::Required;
    let engine = if sandboxed {
        sandbox_engine(&SandboxEnvironment {
            platform: env.platform.clone(),
            sandbox_exec_path: env.sandbox_exec_path.clone(),
        })
    } else {
        SandboxEngine::Unavailable
    };
    if sandboxed && engine == SandboxEngine::Unavailable {
        return Err(CodingError::new(
            "shell_isolation_unavailable",
            if env.platform == "linux" {
                format!(
                    "the Linux sandbox (Landlock and seccomp) is not available on this host ({}); refusing to run an unsandboxed command. Set sandbox: \"off\" explicitly to accept that.",
                    linux_unavailable_reason()
                )
            } else {
                format!(
                    "sandbox-exec is not available on this host ({}); refusing to run an unsandboxed command. Set sandbox: \"off\" explicitly to accept that.",
                    env.platform
                )
            },
        ));
    }
    let root = env.root().await?;
    let cwd = confine(
        &root,
        request.cwd.as_deref().unwrap_or("."),
        ConfineOptions {
            access: PathAccess::Read,
            allow_sensitive: env.allow_sensitive,
        },
    )
    .await?;
    let info = tokio::fs::metadata(&cwd.path).await.ok();
    if !info.is_some_and(|info| info.is_dir()) {
        return Err(CodingError::new(
            "not_a_directory",
            "cwd is not a directory",
        ));
    }
    let scratch = env.scratch().await?;
    // Explicit pack environment, else the host's: the same choice the
    // standing-approval key makes for `StandingApprovalWorkspace::environment`.
    let base = env
        .environment
        .as_deref()
        .cloned()
        .unwrap_or_else(process_env);
    let policy = || SandboxPolicy {
        root: root.clone(),
        scratch: scratch.clone(),
        network: env.network,
        allow_git_writes: env.allow_git_writes,
        readable: toolchain_paths(&base),
        read_only: env.read_only_roots.clone(),
        allow_sensitive: env.allow_sensitive,
    };
    let bash = || {
        (
            "/bin/bash".to_owned(),
            vec!["-c".to_owned(), request.command.clone()],
        )
    };
    let (file, args, confinement) = match engine {
        SandboxEngine::Seatbelt => {
            let profile = sandbox_profile(&policy())?;
            (
                env.sandbox_exec_path.clone(),
                vec![
                    "-p".to_owned(),
                    profile,
                    "/bin/bash".to_owned(),
                    "-c".to_owned(),
                    request.command.clone(),
                ],
                None,
            )
        }
        SandboxEngine::Landlock { .. } => {
            // Built before the lease: a policy the kernel cannot enforce
            // refuses the command before anything is recorded or spawned.
            let confinement =
                landlock_confinement(&policy(), base.get("HOME").map(String::as_str))?;
            let (file, args) = bash();
            (file, args, Some(confinement))
        }
        SandboxEngine::Unavailable => {
            let (file, args) = bash();
            (file, args, None)
        }
    };
    let authorization = spawn_authorization(
        env.clone(),
        ctx.clone(),
        root.clone(),
        cwd.path.clone(),
        request.command.clone(),
        base.clone(),
        scratch.clone(),
    );
    // Every command may write, so every command takes the exclusive lease; it
    // is held from before spawn until the process tree has been torn down
    // (and, if survivors remain, until they are gone or a short re-check
    // gives up). The execution identity is minted BEFORE the lease: the same
    // id names the `AGENTKIT_EXEC_ID` marker inherited by the whole process
    // tree and the durable ownership record, so cleanup evidence names the
    // exact execution, not a pid that can be recycled (ADR 0020).
    let execution_id = format!("{}:{}", process_id(), uuid::Uuid::new_v4());
    // A crashed agent never ran its teardown: no modifying effect starts
    // before the once-per-process startup sweep has completed (ADR 0020).
    startup_recovery().await;
    let holder = LeaseHolder {
        chat_id: ctx.chat_id.clone(),
        run_id: ctx.run_id.clone(),
        // The host supplies the model call's stable identity; the
        // durable intent binds run + tool call + attempt (ADR 0020).
        tool_call_id: ctx.tool_call_id.clone(),
        tool: request.tool.to_owned(),
        label: slice_utf16(&request.command, 200),
    };
    // B5: durable PRE-SPAWN / PRE-ADMISSION intent, written before the
    // lease is admitted and long before the child spawns. A crash at any
    // point of admit → spawn → effect → completion therefore leaves an
    // identifiable ownership record — stable execution nonce, owner pid,
    // and (once the driver confirms the spawn) the process group and
    // spawn time — so the next boot can reconcile the crashed run's
    // process group instead of guessing from a bare pid. No durable
    // intent, no spawn: the failure is returned and the workspace stays
    // unmodified. The pre-spawn record anchors `spawned_at_ms` at its own
    // publication: any process the command could still spawn is younger
    // than this stamp, so the suspect window of the cleanup scan can
    // exclude the same-user long-lived daemons whose environ is
    // permanently unreadable (an unanchored 0 would make every one of them
    // a permanent suspect and the record unsatisfiable). The driver
    // upgrades the stamp to the real spawn time together with the pgid.
    let mut intent_guard = IntentGuard {
        coordinator: Arc::clone(&env.coordinator),
        root: root.clone(),
        execution_id: execution_id.clone(),
        armed: true,
    };
    let recorded = env
        .coordinator
        .record_execution_intent(&crate::coordination::ExecutionIntent {
            root: root.clone(),
            identity: crate::coordination::CommandCleanupIdentity {
                execution_id: execution_id.clone(),
                owner_pid: i64::from(process_id()),
                pgid: None,
                spawned_at_ms: crate::coordination::now_ms_u64(),
            },
            holder: holder.clone(),
            spawned: false,
        })
        .await;
    if let Err(error) = recorded {
        intent_guard.clear().await;
        return Err(error);
    }
    let acquiring = env.coordinator.acquire_workspace(AcquireWorkspaceInput {
        root: root.clone(),
        holder: holder.clone(),
        cancellation: Some(ctx.cancellation.clone()),
        max_wait_ms: Some(env.coordination_wait_ms),
        execution_id: Some(execution_id.clone()),
    });
    let acquired = tokio::select! { biased;
        _ = env.closed() => Err(CodingError::new("cancelled", "coding pack closed before command spawn")),
        result = acquiring => result,
    };
    let lease = match acquired {
        Ok(lease) => lease,
        Err(error) => {
            // Busy, quarantined or aborted: nothing was handed to a driver,
            // so the pre-spawn intent must not outlive this call.
            intent_guard.clear().await;
            return Err(error);
        }
    };
    let log_name = format!(
        "command-{}-{}.log",
        (env.clock)(),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    // The lease and every cleanup step (teardown, survivor recheck,
    // quarantine, release) are owned by the detached driver task, never by
    // this awaitable future: the core harness drops a tool future outright
    // when its budget `select!` completes, and a lease dropped here would
    // release the gate through `WorkspaceLease::drop` while the command was
    // still running, skipping quarantine (B1). Awaiting the driver is the
    // normal path; being dropped here only stops us from listening.
    // From here the driver owns the intent (it clears it on clean cleanup
    // or keeps it beside the quarantine).
    intent_guard.disarm();
    *handed_to_driver = true;
    let execution = spawn_owned_execution_authorized(
        RunSpec {
            file,
            args,
            cwd: cwd.path.clone(),
            env: sanitized_env(&base, &scratch),
            timeout_ms: request.timeout_sec * 1000,
            cancellation: Some(ctx.cancellation.clone()),
            scratch: scratch.clone(),
            log_name,
            limits: env.limits.clone(),
            execution_id,
            pgid_slot: None,
            reaped_slot: None,
        },
        lease,
        Arc::clone(&env.coordinator),
        root.clone(),
        holder,
        None,
        Some(authorization),
        confinement,
    );
    let outcome = execution.await_result().await;
    let run = outcome.run;
    let cleanup = outcome.cleanup;
    if let Some(error) = outcome.quarantine_error {
        return Err(error);
    }
    if let Some(spawn_error) = &run.spawn_error {
        if spawn_error.starts_with("command_not_started:") {
            return Ok(command_not_started(spawn_error));
        }
        return Err(CodingError::new(
            "spawn_failed",
            slice_utf16(spawn_error, 500),
        ));
    }
    let footer = if run.timed_out {
        format!(
            "[timed out after {}s; process group killed{}]",
            request.timeout_sec,
            run.signal
                .as_ref()
                .map(|signal| format!(" ({signal})"))
                .unwrap_or_default()
        )
    } else if run.aborted {
        "[aborted; process group killed]".to_owned()
    } else if let Some(signal) = &run.signal {
        format!("[killed by {signal}]")
    } else {
        format!(
            "[exit code {}]",
            run.exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "null".to_owned())
        )
    };
    let parts = [
        run.output.trim_end_matches('\n').to_owned(),
        run.notice.clone(),
        footer,
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>();
    let ok = run.exit_code == Some(0) && !run.timed_out && !run.aborted;
    let mut details = Map::new();
    details.insert("exitCode".to_owned(), json!(run.exit_code));
    details.insert("signal".to_owned(), json!(run.signal));
    details.insert("timedOut".to_owned(), json!(run.timed_out));
    details.insert(
        "teardown".to_owned(),
        serde_json::to_value(&run.teardown).unwrap_or(Value::Null),
    );
    if let Some(log_path) = &run.log_path {
        details.insert("fullLog".to_owned(), json!(log_path));
    }
    Ok(Outcome {
        ok,
        text: parts.join("\n"),
        summary: Some(if run.timed_out {
            format!("timed out after {}s", request.timeout_sec)
        } else if run.aborted {
            "aborted".to_owned()
        } else if let Some(signal) = &run.signal {
            format!("killed by {signal}")
        } else {
            format!(
                "exit code {}",
                run.exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "null".to_owned())
            )
        }),
        truncated: run.truncated,
        warnings: [
            if sandboxed {
                vec![]
            } else {
                vec!["sandbox is off: the command ran unconfined".to_owned()]
            },
            if run.teardown.survivors.is_empty() {
                vec![]
            } else {
                vec![format!(
                    "process_survivors: {}",
                    run.teardown
                        .survivors
                        .iter()
                        .map(|pid| pid.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                )]
            },
            if run.teardown.suspects.is_empty() {
                // Suspects are never killed (they may be unrelated); they
                // surface here as uncertainty and in the quarantine.
                vec![]
            } else {
                vec![format!(
                    "environ_denied_suspects: {} (unreadable environ, possibly this command's \
                     children; not killed, cleanup stays uncertain until they exit or recovery \
                     is recorded)",
                    run.teardown
                        .suspects
                        .iter()
                        .map(|pid| pid.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                )]
            },
            // The driver's explicit verdict — not a survivors-emptiness
            // guess — decides these two warnings: uncertainty is never
            // reported as a released-and-settled cleanup.
            if cleanup.is_clean() {
                vec![]
            } else {
                vec![format!(
                    "lease released while cleanup was not positively established: {}",
                    cleanup.uncertainty().describe()
                )]
            },
            if cleanup.is_clean() {
                vec![]
            } else {
                vec![format!(
                    "workspace quarantined until cleanup is positively established or recovery \
                     is recorded: {}",
                    cleanup.uncertainty().describe()
                )]
            },
        ]
        .concat(),
        details: Some(Value::Object(details)),
    })
}

fn shell_effect_context(
    env: &PackEnv,
    sandboxed: bool,
    network: bool,
    test_commands: Option<&[String]>,
) -> Value {
    let mut context = Map::new();
    context.insert("workspace".into(), env.workspace_root.clone().into());
    context.insert("platform".into(), env.platform.clone().into());
    context.insert(
        "sandbox".into(),
        if sandboxed { "required" } else { "off" }.into(),
    );
    context.insert("network".into(), network.into());
    if sandboxed {
        if env.platform == "linux" {
            context.insert("sandboxEngine".into(), "landlock+seccomp".into());
        } else {
            context.insert(
                "sandboxExecPath".into(),
                env.sandbox_exec_path.clone().into(),
            );
        }
    }
    context.insert("runner".into(), "bash".into());
    if let Some(commands) = test_commands {
        context.insert("testCommands".into(), json!(commands));
    }
    Value::Object(context)
}

pub fn run_command_tool(env: &Arc<PackEnv>) -> Arc<dyn Tool> {
    let l = env.limits.clone();
    let sandboxed = env.sandbox == SandboxMode::Required;
    let network = env.network;
    let description = format!(
        "Run a shell command (bash -c) in the workspace{}. Use it for builds, tests and tooling. Do NOT use it to read or search files, list directories or inspect git: use read_file, list_dir, find_files, code_search, repo_map and git_inspect, which are cheaper and safer. Output keeps the last {} lines / {} KB. Default timeout {}s, max {}s; timeout is in milliseconds.",
        if sandboxed && env.platform == "linux" {
            format!(
                ", inside a Linux sandbox (Landlock and seccomp): writes only in the workspace and its temp folder, no network{}, no access to the home folder or other folders outside the workspace",
                if network { " restrictions lifted" } else { "" },
            )
        } else if sandboxed {
            format!(
                ", inside a macOS sandbox: writes only in the workspace, no network{}{}, no access to credentials",
                if network { " restrictions lifted" } else { "" },
                "",
            )
        } else {
            " WITHOUT a sandbox".to_owned()
        },
        l.command_tail_max_lines,
        // JS interpolates `bytes / 1024` as an IEEE-754 number rendered by
        // Number-to-string; match it, not integer division.
        l.command_tail_max_bytes as f64 / 1024.0,
        l.command_default_timeout_sec,
        l.command_max_timeout_sec,
    );
    let input_schema = json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_COMMAND_CHARS,
                "description": "Shell command line."
            },
            "directory": {
                "type": "string",
                "description": "Directory inside the workspace. Default: the root."
            },
            "timeout": {
                "type": "integer",
                "minimum": 1000,
                "maximum": l.command_max_timeout_sec * 1000,
                "description": format!(
                    "Timeout in milliseconds. Default {}.",
                    l.command_default_timeout_sec * 1000
                )
            }
        },
        "required": ["command"],
        "additionalProperties": false
    });
    let env = Arc::clone(env);
    let effect = shell_effect_context(&env, sandboxed, network, None);
    define_tool_with_effect_context(
        ToolSpec {
            name: "run_command",
            effect: ToolEffect::Write,
            capability: "process.exec",
            description,
            input_schema,
            timeout_ms: (l.command_max_timeout_sec + 30) * 1000,
            examples: vec![
                json!({ "command": "cargo build --workspace" }),
                json!({ "command": "npm run lint", "directory": "web", "timeout": 120000 }),
            ],
            constraints: vec![],
            aliases: &[("timeoutMs", "timeout")],
        },
        effect,
        move |ctx: ToolContext, raw: Value| {
            let env = Arc::clone(&env);
            let l = l.clone();
            async move {
                let input = as_record(&raw)?;
                run_shell(
                    env,
                    ctx,
                    ShellRequest {
                        tool: "run_command",
                        command: req_string(input, "command", MAX_COMMAND_CHARS)?,
                        cwd: opt_string(input, "directory", 4096)?,
                        // Milliseconds in the schema; the runner counts whole
                        // seconds, so a partial second rounds up.
                        timeout_sec: opt_int(
                            input,
                            "timeout",
                            1000,
                            l.command_max_timeout_sec as i64 * 1000,
                        )?
                        .map_or(l.command_default_timeout_sec, |ms| {
                            (ms as u64).div_ceil(1000)
                        }),
                    },
                )
                .await
            }
        },
    )
}

pub fn run_tests_tool(env: &Arc<PackEnv>) -> Arc<dyn Tool> {
    let l = env.limits.clone();
    let test_commands = env.test_commands.clone();
    let allowed = if !test_commands.is_empty() {
        test_commands
            .iter()
            .map(|command| format!("\"{command}\""))
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        "(none configured)".to_owned()
    };
    let description = format!(
        "Run one of the project's configured test commands, exactly as written: {allowed}. Use it to check your change; for any other command use run_command. Same sandbox and output limits as run_command, and the run is limited to {}s. The result is the command's output tail and exit status.",
        l.command_max_timeout_sec
    );
    // The configured commands are the only valid values, so the schema says
    // so; with none configured there is nothing to enumerate.
    let command_schema = if test_commands.is_empty() {
        json!({
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_COMMAND_CHARS,
            "description": "One of the allowed test commands, verbatim."
        })
    } else {
        json!({
            "type": "string",
            "enum": test_commands,
            "description": "One of the allowed test commands, verbatim."
        })
    };
    let input_schema = json!({
        "type": "object",
        "properties": { "command": command_schema },
        "required": ["command"],
        "additionalProperties": false
    });
    let example_command = test_commands
        .first()
        .cloned()
        .unwrap_or_else(|| "cargo test".to_owned());
    let env = Arc::clone(env);
    let effect = shell_effect_context(
        &env,
        env.sandbox == SandboxMode::Required,
        env.network,
        Some(&test_commands),
    );
    define_tool_with_effect_context(
        ToolSpec {
            name: "run_tests",
            effect: ToolEffect::Write,
            capability: "process.exec",
            description,
            input_schema,
            timeout_ms: (l.command_max_timeout_sec + 30) * 1000,
            examples: vec![json!({ "command": example_command })],
            constraints: vec![],
            aliases: &[],
        },
        effect,
        move |ctx: ToolContext, raw: Value| {
            let env = Arc::clone(&env);
            let l = l.clone();
            let test_commands = test_commands.clone();
            let allowed = allowed.clone();
            async move {
                let command = req_string(as_record(&raw)?, "command", MAX_COMMAND_CHARS)?;
                if !test_commands.contains(&command) {
                    return Err(CodingError::new(
                        "test_command_not_allowed",
                        format!(
                            "\"{}\" is not a configured test command. Allowed: {allowed}",
                            slice_utf16(&command, 200)
                        ),
                    ));
                }
                run_shell(
                    env,
                    ctx,
                    ShellRequest {
                        tool: "run_tests",
                        command,
                        cwd: None,
                        timeout_sec: l.command_max_timeout_sec,
                    },
                )
                .await
            }
        },
    )
}

#[cfg(all(test, unix))]
#[path = "exec_lease_tests.rs"]
mod lease_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::default_in_process_coordinator;
    use crate::limits::CodingLimits;
    use crate::types::system_clock;
    use agentkit_core::{ToolLimits, ToolResult};
    use std::path::PathBuf;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    struct TempRoot {
        root: PathBuf,
    }

    impl TempRoot {
        async fn new(tag: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("ak-exec-tools-{tag}-{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&root).await.unwrap();
            let root = tokio::fs::canonicalize(&root).await.unwrap();
            Self { root }
        }

        async fn put_dir(&self, rel: &str) {
            tokio::fs::create_dir_all(self.root.join(rel))
                .await
                .unwrap();
        }

        async fn put(&self, rel: &str, content: &str) {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await.unwrap();
            }
            tokio::fs::write(&path, content).await.unwrap();
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn env_for(
        root: &std::path::Path,
        sandbox: SandboxMode,
        test_commands: Vec<String>,
    ) -> Arc<PackEnv> {
        env_on(root, sandbox, test_commands, "linux")
    }

    fn env_on(
        root: &std::path::Path,
        sandbox: SandboxMode,
        test_commands: Vec<String>,
        platform: &str,
    ) -> Arc<PackEnv> {
        Arc::new(PackEnv::new(crate::context::EnvInit {
            workspace_root: root.to_string_lossy().into_owned(),
            limits: CodingLimits::default(),
            allow_sensitive: false,
            clock: system_clock(),
            sandbox,
            network: false,
            allow_git_writes: false,
            test_commands,
            platform: platform.to_owned(),
            sandbox_exec_path: String::new(),
            coordinator: default_in_process_coordinator(),
            coordination_wait_ms: 20_000,
            environment: None,
        }))
    }

    fn context() -> ToolContext {
        ToolContext {
            suspension: None,
            run_id: "test-run".to_owned(),
            tool_call_id: None,
            attempt_id: None,
            chat_id: None,
            scope_id: None,
            user_id: None,
            bindings: vec![],
            limits: ToolLimits::default(),
            cancellation: agentkit_core::CancellationToken::new(),
            dispatch_guard: None,
            metadata: serde_json::Map::new(),
        }
    }

    fn text(result: &ToolResult) -> String {
        match &result.model_data {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        }
    }

    async fn run(tool: &Arc<dyn Tool>, input: Value) -> ToolResult {
        tool.execute(context(), input).await.unwrap()
    }

    async fn run_with(tool: &Arc<dyn Tool>, input: Value, token: CancellationToken) -> ToolResult {
        let mut ctx = context();
        ctx.cancellation = token;
        tool.execute(ctx, input).await.unwrap()
    }

    /// Pids whose /proc cmdline contains `needle` (Linux stand-in for the TS
    /// `alive()` pgrep probe).
    fn alive(needle: &str) -> Vec<i32> {
        let mut found = vec![];
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                    continue;
                };
                if String::from_utf8_lossy(&cmdline).contains(needle) {
                    found.push(name.parse().unwrap());
                }
            }
        }
        found
    }

    fn map(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn sanitized_env_fills_defaults_and_points_tmpdir_at_scratch() {
        let env = sanitized_env(&map(&[("FOO", "1"), ("GITHUB_TOKEN", "x")]), "/scratch");
        assert_eq!(env.get("FOO").map(String::as_str), Some("1"));
        assert!(!env.contains_key("GITHUB_TOKEN"));
        assert_eq!(
            env.get("PATH").map(String::as_str),
            Some("/usr/bin:/bin:/usr/sbin:/sbin")
        );
        assert_eq!(env.get("TERM").map(String::as_str), Some("dumb"));
        assert_eq!(env.get("TMPDIR").map(String::as_str), Some("/scratch"));
    }

    #[test]
    fn sanitized_env_drops_cdpath() {
        let env = sanitized_env(&map(&[("CDPATH", "/"), ("FOO", "1")]), "/scratch");
        assert!(!env.contains_key("CDPATH"));
        assert_eq!(env.get("FOO").map(String::as_str), Some("1"));
    }

    #[test]
    fn sanitized_env_keeps_git_commit_identity() {
        let env = sanitized_env(
            &map(&[
                ("GIT_AUTHOR_NAME", "a"),
                ("GIT_AUTHOR_EMAIL", "a@x"),
                ("OAUTH_CLIENT", "s"),
            ]),
            "/scratch",
        );
        assert_eq!(env.get("GIT_AUTHOR_NAME").map(String::as_str), Some("a"));
        assert_eq!(env.get("GIT_AUTHOR_EMAIL").map(String::as_str), Some("a@x"));
        assert!(!env.contains_key("OAUTH_CLIENT"));
    }

    #[test]
    fn sanitized_env_drops_agent_sockets_auth_names_and_credential_urls() {
        let env = sanitized_env(
            &map(&[
                ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
                ("GPG_AGENT_INFO", "x"),
                ("MY_COOKIE", "c"),
                ("SESSION_ID", "s"),
                ("DB_PASSWD", "p"),
                ("MY_PRIVATE_THING", "k"),
                ("REMOTE", "https://user:pw@example.com/repo.git"),
                ("PLAIN_URL", "https://example.com/repo.git"),
                ("ALSO_OK", "ssh://git@example.com/x"),
                ("LANG", "en_US.UTF-8"),
                ("FOO", "1"),
            ]),
            "/scratch",
        );
        for key in [
            "SSH_AUTH_SOCK",
            "GPG_AGENT_INFO",
            "MY_COOKIE",
            "SESSION_ID",
            "DB_PASSWD",
            "MY_PRIVATE_THING",
            "REMOTE",
        ] {
            assert!(!env.contains_key(key), "{key} must be dropped");
        }
        assert_eq!(
            env.get("PLAIN_URL").map(String::as_str),
            Some("https://example.com/repo.git")
        );
        assert_eq!(
            env.get("ALSO_OK").map(String::as_str),
            Some("ssh://git@example.com/x")
        );
        assert_eq!(env.get("LANG").map(String::as_str), Some("en_US.UTF-8"));
        assert_eq!(env.get("FOO").map(String::as_str), Some("1"));
    }

    #[tokio::test]
    async fn kill_process_tree_on_a_dead_pid_does_not_panic() {
        assert!(
            crate::process::kill_process_tree(2_000_000_000)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn runs_reports_the_exit_code_and_warns_that_the_sandbox_is_off() {
        let h = TempRoot::new("ok").await;
        let tool = run_command_tool(&env_for(&h.root, SandboxMode::Off, vec![]));
        let ok = run(&tool, json!({ "command": "echo hello; echo oops >&2" })).await;
        assert!(ok.ok);
        assert_eq!(text(&ok), "hello\noops\n[exit code 0]");
        assert_eq!(
            ok.warnings,
            vec!["sandbox is off: the command ran unconfined".to_owned()]
        );
        let details = ok.data.clone().unwrap();
        assert_eq!(details["exitCode"], json!(0));
        assert_eq!(details["signal"], Value::Null);
        assert_eq!(details["timedOut"], json!(false));
        assert_eq!(details["teardown"]["escalated"], json!(false));
        assert_eq!(details["teardown"]["survivors"], json!([]));

        let bad = run(&tool, json!({ "command": "false" })).await;
        assert!(!bad.ok);
        assert_eq!(text(&bad), "[exit code 1]");
        assert_eq!(bad.summary.as_deref(), Some("exit code 1"));
        let bad = run(&tool, json!({ "command": "exit 3" })).await;
        assert!(!bad.ok);
        assert_eq!(text(&bad), "[exit code 3]");
        assert_eq!(bad.summary.as_deref(), Some("exit code 3"));
    }

    #[tokio::test]
    async fn cwd_is_confined_and_must_be_a_directory() {
        let h = TempRoot::new("cwd").await;
        h.put_dir("sub").await;
        let tool = run_command_tool(&env_for(&h.root, SandboxMode::Off, vec![]));
        let ok = run(
            &tool,
            json!({ "command": "basename \"$PWD\"", "cwd": "sub" }),
        )
        .await;
        assert!(text(&ok).contains("sub"));
        let out = run(&tool, json!({ "command": "pwd", "cwd": ".." })).await;
        assert!(text(&out).contains("path_outside_root"));
        h.put("f.txt", "").await;
        let out = run(&tool, json!({ "command": "pwd", "cwd": "f.txt" })).await;
        assert!(text(&out).contains("not_a_directory"));
    }

    #[tokio::test]
    async fn directory_is_the_parameter_and_cwd_still_maps_onto_it() {
        let h = TempRoot::new("directory").await;
        h.put_dir("sub").await;
        let tool = run_command_tool(&env_for(&h.root, SandboxMode::Off, vec![]));
        let ok = run(
            &tool,
            json!({ "command": "basename \"$PWD\"", "directory": "sub" }),
        )
        .await;
        assert!(text(&ok).contains("sub"));
        let old = run_with(
            &tool,
            json!({ "command": "basename \"$PWD\"", "workdir": "sub" }),
            CancellationToken::new(),
        )
        .await;
        assert!(text(&old).contains("sub"));
        assert!(
            old.warnings
                .iter()
                .any(|warning| warning.contains("workdir->directory"))
        );
    }

    #[tokio::test]
    async fn timeout_is_milliseconds_with_whole_second_bounds() {
        let h = TempRoot::new("timeoutms").await;
        let tool = run_command_tool(&env_for(&h.root, SandboxMode::Off, vec![]));
        let schema = &tool.definition().input_schema["properties"]["timeout"];
        assert_eq!(schema["minimum"], json!(1000));
        assert_eq!(schema["maximum"], json!(600_000));
        for bad in [0, 999, 600_001] {
            assert!(
                !run(&tool, json!({ "command": "true", "timeout": bad }))
                    .await
                    .ok,
                "timeout {bad}"
            );
        }
        assert!(
            run(&tool, json!({ "command": "true", "timeout": 1500 }))
                .await
                .ok
        );
        // The old seconds spelling is converted, and the conversion is said.
        let old = run(&tool, json!({ "command": "true", "timeoutSec": 2 })).await;
        assert!(old.ok);
        assert!(
            old.warnings
                .iter()
                .any(|warning| warning.contains("timeoutSec->timeout*1000"))
        );
    }

    #[tokio::test]
    async fn bad_arguments_fail_without_throwing() {
        let h = TempRoot::new("badargs").await;
        let tool = run_command_tool(&env_for(&h.root, SandboxMode::Off, vec![]));
        assert!(!run(&tool, json!({ "command": "" })).await.ok);
        assert!(
            !run(&tool, json!({ "command": "x", "timeoutSec": 0 }))
                .await
                .ok
        );
        assert!(
            !run(&tool, json!({ "command": "x", "timeoutSec": 601 }))
                .await
                .ok
        );
    }

    #[tokio::test]
    #[ignore = "slow: exercises the 1s timeout and group teardown"]
    async fn timeout_kills_the_whole_process_group() {
        let h = TempRoot::new("timeout").await;
        let tool = run_command_tool(&env_for(&h.root, SandboxMode::Off, vec![]));
        let r = run(
            &tool,
            json!({ "command": "sleep 7001 & sleep 7002 & wait", "timeoutSec": 1 }),
        )
        .await;
        assert!(!r.ok);
        assert!(text(&r).contains("[timed out after 1s; process group killed"));
        assert_eq!(r.summary.as_deref(), Some("timed out after 1s"));
        assert!(alive("sleep 7001").is_empty());
        assert!(alive("sleep 7002").is_empty());
    }

    #[tokio::test]
    #[ignore = "slow: exercises cancellation teardown"]
    async fn abort_kills_the_group_and_reports_it() {
        let h = TempRoot::new("abort").await;
        let tool = run_command_tool(&env_for(&h.root, SandboxMode::Off, vec![]));
        let token = CancellationToken::new();
        let watcher = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            watcher.cancel();
        });
        let r = run_with(
            &tool,
            json!({ "command": "sleep 7003 & sleep 7004 & wait" }),
            token,
        )
        .await;
        assert!(!r.ok);
        assert_eq!(r.summary.as_deref(), Some("aborted"));
        assert!(alive("sleep 7003").is_empty());
        assert!(alive("sleep 7004").is_empty());
    }

    #[tokio::test]
    async fn required_on_a_host_without_any_sandbox_is_refused() {
        // Linux now has its own sandbox (see `required_on_linux_runs_*`), so
        // the refusal is pinned on a platform with none.
        let h = TempRoot::new("refuse").await;
        let tool = run_command_tool(&env_on(&h.root, SandboxMode::Required, vec![], "freebsd"));
        let r = run(&tool, json!({ "command": "echo hi" })).await;
        assert!(!r.ok);
        assert_eq!(
            text(&r),
            "shell_isolation_unavailable: sandbox-exec is not available on this host (freebsd); refusing to run an unsandboxed command. Set sandbox: \"off\" explicitly to accept that."
        );
        let t = run_tests_tool(&env_on(
            &h.root,
            SandboxMode::Required,
            vec!["echo hi".to_owned()],
            "freebsd",
        ));
        let r = run(&t, json!({ "command": "echo hi" })).await;
        assert!(text(&r).contains("shell_isolation_unavailable"));
    }

    /// `Required` on Linux runs under Landlock + seccomp when the kernel
    /// supports it and refuses (never runs unconfined) when it does not.
    #[tokio::test]
    async fn required_on_linux_runs_confined_or_refuses() {
        let h = TempRoot::new("landlock").await;
        let outside = TempRoot::new("landlock-outside").await;
        outside.put("secret.txt", "outside-secret").await;
        let tool = run_command_tool(&env_for(&h.root, SandboxMode::Required, vec![]));
        let r = run(&tool, json!({ "command": "echo hi > f && cat f" })).await;
        let supported = cfg!(target_os = "linux") && agentkit_sys::confinement_support().is_ok();
        if !supported {
            assert!(!r.ok);
            assert!(
                text(&r).contains("shell_isolation_unavailable: the Linux sandbox (Landlock and seccomp) is not available"),
                "{}",
                text(&r)
            );
            return;
        }
        assert!(r.ok, "{}", text(&r));
        assert!(text(&r).starts_with("hi\n"), "{}", text(&r));
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        let secret = outside.root.join("secret.txt");
        for (what, command) in [
            (
                "a read outside the root",
                format!("cat '{}'", secret.display()),
            ),
            (
                "a write outside the root",
                format!("echo x > '{}'", outside.root.join("new").display()),
            ),
            (
                "the host's environment",
                "cat /proc/$PPID/environ".to_owned(),
            ),
            (
                "a write to /tmp",
                "echo x > /tmp/ak-landlock-escape".to_owned(),
            ),
        ] {
            let r = run(&tool, json!({ "command": command })).await;
            assert!(!r.ok, "{what} must be refused: {}", text(&r));
        }
        assert!(!outside.root.join("new").exists());
        assert!(!std::path::Path::new("/tmp/ak-landlock-escape").exists());
    }

    #[tokio::test]
    async fn required_with_a_missing_sandbox_exec_path_is_refused() {
        let h = TempRoot::new("refuse-darwin").await;
        let env = Arc::new(PackEnv::new(crate::context::EnvInit {
            workspace_root: h.root.to_string_lossy().into_owned(),
            limits: CodingLimits::default(),
            allow_sensitive: false,
            clock: system_clock(),
            sandbox: SandboxMode::Required,
            network: false,
            allow_git_writes: false,
            test_commands: vec![],
            platform: "darwin".to_owned(),
            sandbox_exec_path: "/nonexistent/sandbox-exec".to_owned(),
            coordinator: default_in_process_coordinator(),
            coordination_wait_ms: 20_000,
            environment: None,
        }));
        let r = run(&run_command_tool(&env), json!({ "command": "echo hi" })).await;
        assert!(!r.ok);
        assert!(text(&r).contains("shell_isolation_unavailable"));
    }

    #[tokio::test]
    async fn descriptions_follow_each_packs_own_configuration() {
        // Two packs in one process: TS builds the description inside each
        // `runCommandTool(env)` closure, so an `Off` pack must NEVER
        // advertise the other pack's sandbox posture or test commands.
        let a = TempRoot::new("desc-a").await;
        let b = TempRoot::new("desc-b").await;
        let required = run_command_tool(&env_for(&a.root, SandboxMode::Required, vec![]));
        let off = run_command_tool(&env_for(&b.root, SandboxMode::Off, vec![]));
        let required_text = required.definition().description.clone();
        let off_text = off.definition().description.clone();
        assert!(
            required_text.contains("inside a Linux sandbox (Landlock and seccomp)"),
            "{required_text}"
        );
        assert!(
            !required_text.contains("no access to credentials"),
            "{required_text}"
        );
        let darwin = run_command_tool(&env_on(&a.root, SandboxMode::Required, vec![], "darwin"));
        let darwin_text = darwin.definition().description.clone();
        assert!(
            darwin_text.contains("inside a macOS sandbox"),
            "{darwin_text}"
        );
        assert!(!darwin_text.contains("WITHOUT a sandbox"), "{darwin_text}");
        assert!(
            !required_text.contains("WITHOUT a sandbox"),
            "{required_text}"
        );
        assert!(off_text.contains("WITHOUT a sandbox"), "{off_text}");
        assert!(!off_text.contains("no network"), "{off_text}");

        let tests_a = run_tests_tool(&env_for(
            &a.root,
            SandboxMode::Off,
            vec!["bun test".to_owned()],
        ));
        let tests_b = run_tests_tool(&env_for(
            &b.root,
            SandboxMode::Off,
            vec!["cargo test".to_owned()],
        ));
        assert!(tests_a.definition().description.contains("\"bun test\""));
        assert!(!tests_a.definition().description.contains("cargo test"));
        assert!(tests_b.definition().description.contains("\"cargo test\""));
        assert!(!tests_b.definition().description.contains("bun test"));
    }

    #[tokio::test]
    async fn command_description_renders_kb_like_js_numbers() {
        // TS interpolates `commandTailMaxBytes / 1024` as an IEEE-754 number
        // rendered by Number-to-string: 100_000 must advertise
        // "97.65625 KB", not integer-division "97 KB". Defaults (51200)
        // still render "50 KB".
        let h = TempRoot::new("desc-kb").await;
        let env = Arc::new(PackEnv::new(crate::context::EnvInit {
            workspace_root: h.root.to_string_lossy().into_owned(),
            limits: CodingLimits {
                command_tail_max_bytes: 100_000,
                ..CodingLimits::default()
            },
            allow_sensitive: false,
            clock: system_clock(),
            sandbox: SandboxMode::Off,
            network: false,
            allow_git_writes: false,
            test_commands: vec![],
            platform: "linux".to_owned(),
            sandbox_exec_path: String::new(),
            coordinator: default_in_process_coordinator(),
            coordination_wait_ms: 20_000,
            environment: None,
        }));
        let text = run_command_tool(&env).definition().description.clone();
        assert!(text.contains("97.65625 KB"), "{text}");
        let default_env = env_for(&h.root, SandboxMode::Off, vec![]);
        assert!(
            run_command_tool(&default_env)
                .definition()
                .description
                .contains("50 KB")
        );
    }

    #[tokio::test]
    async fn keeps_the_tail_with_a_notice_and_a_full_log_in_scratch() {
        let h = TempRoot::new("tail").await;
        let tool = run_command_tool(&env_for(&h.root, SandboxMode::Off, vec![]));
        let r = run(&tool, json!({ "command": "seq 1 5000" })).await;
        let text = text(&r);
        assert!(r.truncated);
        assert!(text.contains("5000\n"));
        assert!(!text.starts_with("1\n"));
        assert!(text.contains("[Output truncated: showing the last 2000 lines"));
        let log = Regex::new(
            r"Full output \(scratch, outside the workspace; open it with read_file\): (\S+)\]",
        )
        .expect("notice pattern")
        .captures(&text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .expect("full log path in notice");
        let full = tokio::fs::read_to_string(&log).await.unwrap();
        assert!(full.starts_with("1\n2\n"));
        assert!(full.trim_end().ends_with("5000"));
        assert!(!log.starts_with(h.root.to_str().unwrap()));
        let details = r.data.clone().unwrap();
        assert_eq!(details["fullLog"], json!(log));
    }

    #[tokio::test]
    async fn runs_an_allowed_test_command_exactly_as_configured() {
        let h = TempRoot::new("tests-ok").await;
        let tool = run_tests_tool(&env_for(
            &h.root,
            SandboxMode::Off,
            vec!["echo tests-ok".to_owned()],
        ));
        let r = run(&tool, json!({ "command": "echo tests-ok" })).await;
        assert!(r.ok);
        assert_eq!(text(&r), "tests-ok\n[exit code 0]");
    }

    #[tokio::test]
    async fn refuses_anything_that_is_not_an_exact_configured_command() {
        let h = TempRoot::new("tests-refuse").await;
        let tool = run_tests_tool(&env_for(
            &h.root,
            SandboxMode::Off,
            vec!["echo tests-ok".to_owned()],
        ));
        for command in [
            "echo tests-ok; id",
            "echo tests-ok ",
            "ECHO tests-ok",
            "rm -rf x",
            "bun test",
        ] {
            let r = run(&tool, json!({ "command": command })).await;
            assert!(!r.ok, "{command} must be refused");
            assert!(text(&r).contains("test_command_not_allowed"));
        }
        let none = run_tests_tool(&env_for(&h.root, SandboxMode::Off, vec![]));
        let r = run(&none, json!({ "command": "bun test" })).await;
        assert!(text(&r).contains("(none configured)"));
    }

    #[tokio::test]
    async fn a_failing_test_command_is_reported_with_its_output() {
        let h = TempRoot::new("tests-fail").await;
        let tool = run_tests_tool(&env_for(
            &h.root,
            SandboxMode::Off,
            vec!["echo FAIL; exit 1".to_owned()],
        ));
        let r = run(&tool, json!({ "command": "echo FAIL; exit 1" })).await;
        assert!(!r.ok);
        assert_eq!(text(&r), "FAIL\n[exit code 1]");
    }

    #[tokio::test]
    async fn a_failed_acquisition_leaves_no_execution_intent() {
        let h = TempRoot::new("intent-guard").await;
        let mut env = env_for(&h.root, SandboxMode::Off, vec![]);
        Arc::get_mut(&mut env).unwrap().coordination_wait_ms = 100;
        let root = env.root().await.unwrap();
        // Hold the workspace so the command's acquisition times out busy.
        let mut held = env
            .coordinator
            .acquire_workspace(AcquireWorkspaceInput {
                root: root.clone(),
                holder: LeaseHolder {
                    chat_id: None,
                    run_id: "holder".to_owned(),
                    tool_call_id: None,
                    tool: "test".to_owned(),
                    label: "holder".to_owned(),
                },
                cancellation: None,
                max_wait_ms: Some(1000),
                execution_id: None,
            })
            .await
            .unwrap();
        let tool = run_command_tool(&env);
        let refused = run(&tool, json!({ "command": "echo never" })).await;
        assert!(!refused.ok, "busy workspace must refuse the command");
        let key = crate::coordination::canonical_root_key(&root).await;
        let intents = crate::coordination::read_intent_files(&key).await.unwrap();
        assert!(intents.is_empty(), "stale pre-spawn intent: {intents:?}");
        held.release().await;
    }

    #[tokio::test]
    async fn spawn_runs_under_exactly_the_pack_environment() {
        let h = TempRoot::new("pack-env").await;
        let probe = json!({ "command": "echo \"[${AK_PACK_ENV:-unset}][$HOME]\"" });
        let host = process_env();
        let mut env = env_for(&h.root, SandboxMode::Off, vec![]);
        // No HOME in the map: a replacing env gets the scratch default, an
        // overlaid one would leak the host's HOME.
        Arc::get_mut(&mut env).unwrap().environment = Some(Arc::new(HashMap::from([
            (
                "PATH".to_owned(),
                host.get("PATH").cloned().unwrap_or_default(),
            ),
            ("AK_PACK_ENV".to_owned(), "from-pack".to_owned()),
        ])));
        let out = text(&run(&run_command_tool(&env), probe.clone()).await);
        assert!(out.starts_with("[from-pack]["), "pack var missing: {out}");
        if let Some(host_home) = host.get("HOME") {
            assert!(!out.contains(host_home.as_str()), "host HOME leaked: {out}");
        }

        let unset = env_for(&h.root, SandboxMode::Off, vec![]);
        let out = text(&run(&run_command_tool(&unset), probe).await);
        assert!(out.starts_with("[unset]["), "unexpected pack var: {out}");
    }

    #[tokio::test]
    async fn a_dropped_tool_future_leaves_no_execution_intent() {
        let h = TempRoot::new("intent-drop").await;
        // Default 20 s wait: the timeout below drops the future mid-acquire.
        let env = env_for(&h.root, SandboxMode::Off, vec![]);
        let root = env.root().await.unwrap();
        let mut held = env
            .coordinator
            .acquire_workspace(AcquireWorkspaceInput {
                root: root.clone(),
                holder: LeaseHolder {
                    chat_id: None,
                    run_id: "holder".to_owned(),
                    tool_call_id: None,
                    tool: "test".to_owned(),
                    label: "holder".to_owned(),
                },
                cancellation: None,
                max_wait_ms: Some(1000),
                execution_id: None,
            })
            .await
            .unwrap();
        let tool = run_command_tool(&env);
        let dropped = tokio::time::timeout(
            Duration::from_millis(200),
            tool.execute(context(), json!({ "command": "echo never" })),
        )
        .await;
        assert!(dropped.is_err(), "the call must still be waiting");
        // The guard's spawned clear (plus its settle retry) runs after drop.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let key = crate::coordination::canonical_root_key(&root).await;
        let intents = crate::coordination::read_intent_files(&key).await.unwrap();
        assert!(intents.is_empty(), "stale pre-spawn intent: {intents:?}");
        held.release().await;
    }
}
