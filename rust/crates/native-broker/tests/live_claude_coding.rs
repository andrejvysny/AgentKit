//! Opt-in live check of the `Coding` profile (ADR 0043, AGENTKIT-195/199/191)
//! against the REAL `claude` CLI: the driver's Coding launch plan, the
//! per-attempt broker with its permission prompt tool, and the frame adapter.
//!
//! Skipped unless `AGENTKIT_LIVE_CLAUDE=1`, and `#[ignore]`d so a plain
//! `cargo test` never spends tokens. Uses `haiku` in a temporary workspace.
//!
//! ```text
//! AGENTKIT_LIVE_CLAUDE=1 cargo test -p agentkit-native-broker \
//!     --test live_claude_coding -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `qualify_the_coding_profile` is the qualification run: every product
//! check in one process against one CLI version. When it passes and
//! `AGENTKIT_QUALIFICATION_LEDGER` names a file, it appends a `coding`
//! record there (see `qualification_ledger`):
//!
//! ```text
//! AGENTKIT_LIVE_CLAUDE=1 AGENTKIT_QUALIFICATION_LEDGER=/path/claude-qualification.json \
//!     cargo test -p agentkit-native-broker --test live_claude_coding -- \
//!     --ignored --nocapture qualify_the_coding_profile
//! ```

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentkit_claude::backend::default_backend;
use agentkit_claude::discovery::ClaudeSupportMatrix;
use agentkit_claude::discovery::QualificationRecord;
use agentkit_claude::transport::OwnedProcessSupervisor;
use agentkit_native::{
    AuthExpectation, AuthMode, CodingPermissionMode, CodingPolicy, ContentPolicy,
    EXECUTION_TARGET_SCHEMA_VERSION, FeatureClass, FrameLine, InterruptPolicy, NativeBackend,
    NativeEvent, NativeExecutionTarget, NativeProfile, NativeTerminalOutcome, ProcessSupervisor,
    ResourceLimits, TurnInput, TurnResume,
};
use agentkit_native_broker::{
    AttemptBroker, BrokerAuthority, BrokerDenial, BrokerExecuted, BrokerInvocation, BrokerLimits,
    BrokerOptions, PermissionDecision, PermissionRequest,
};
use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

mod qualification_ledger;

const SERVER_NAME: &str = "agentkit";

/// Records every permission prompt and answers from a fixed rule.
struct Authority {
    allow: bool,
    prompts: Mutex<Vec<(String, Value)>>,
}

#[async_trait]
impl BrokerAuthority for Authority {
    fn attempt_generation(&self) -> Option<u64> {
        Some(1)
    }

    async fn authorize(&self, _: &BrokerInvocation, _: &Value) -> Result<(), BrokerDenial> {
        Err(BrokerDenial {
            code: "no_catalog".into(),
            message: "no governed tools in this check".into(),
        })
    }

    async fn execute(
        &self,
        _: &BrokerInvocation,
        _: Value,
    ) -> Result<BrokerExecuted, BrokerDenial> {
        unreachable!("authorize denies everything")
    }

    async fn decide_permission(
        &self,
        _invocation: &BrokerInvocation,
        request: &PermissionRequest,
    ) -> Result<PermissionDecision, BrokerDenial> {
        self.prompts
            .lock()
            .unwrap()
            .push((request.tool_name.clone(), request.input.clone()));
        Ok(if self.allow {
            PermissionDecision::Allow { answers: None }
        } else {
            PermissionDecision::Deny {
                message: "the user denied this action".into(),
            }
        })
    }
}

struct Run {
    events: Vec<NativeEvent>,
    violations: Vec<String>,
    outcome: NativeTerminalOutcome,
    prompts: Vec<(String, Value)>,
    argv: Vec<String>,
}

impl Run {
    fn prompted_tools(&self) -> Vec<String> {
        self.prompts.iter().map(|(name, _)| name.clone()).collect()
    }

    fn observed_auth(&self) -> Option<AuthMode> {
        self.events.iter().find_map(|event| match event {
            NativeEvent::Init { observed_auth, .. } => observed_auth.clone(),
            _ => None,
        })
    }

    fn final_text(&self) -> String {
        match &self.outcome {
            NativeTerminalOutcome::Completed { text, .. } => text.clone(),
            other => format!("{other:?}"),
        }
    }

    fn report(&self, label: &str) {
        println!(
            "[{label}] prompts={:?} auth={:?} violations={:?}\n  final={}",
            self.prompts,
            self.observed_auth(),
            self.violations,
            self.final_text()
        );
    }
}

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    // macOS: /var is a symlink to /private/var; give the CLI the real path.
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

async fn run_coding(
    workspace: &Path,
    mode: CodingPermissionMode,
    allow: bool,
    safe_mode: bool,
    prompt: &str,
) -> Run {
    let run_root = tempfile::tempdir().unwrap();
    let (backend, locator) = default_backend(None, run_root.path());
    let evidence = locator.locate().await.expect("locate claude");
    let target = NativeExecutionTarget {
        schema_version: EXECUTION_TARGET_SCHEMA_VERSION,
        backend: "claude-code".into(),
        backend_version: Some(evidence.version.clone()),
        profile: NativeProfile::Coding,
        executable: evidence.path.display().to_string(),
        requested_model: Some("haiku".into()),
        requested_effort: None,
        auth_expectation: AuthExpectation::SubscriptionLogin,
        capabilities: ClaudeSupportMatrix::snapshot(Some(&evidence.version)),
        config_identity: "live-coding".into(),
        system_prompt_revision: Some("r1".into()),
        content: ContentPolicy::default(),
        feature_class: Some(FeatureClass::Coding),
        coding: Some(CodingPolicy {
            workspace: workspace.display().to_string(),
            permission_mode: mode,
            tools: vec!["Read".into(), "Write".into(), "Bash".into()],
            deny: vec![],
            sandbox: None,
        }),
        advisor_model: None,
        reasoning_summaries: false,
    };
    let authority = Arc::new(Authority {
        allow,
        prompts: Mutex::new(Vec::new()),
    });
    let broker = AttemptBroker::start_with_options(
        "task-live",
        "attempt-live",
        SERVER_NAME,
        vec![],
        BrokerLimits::default(),
        authority.clone(),
        BrokerOptions {
            permission_prompt: true,
        },
    )
    .await
    .expect("broker starts");
    let spec = broker.spec();
    let input = TurnInput {
        input_id: "live-coding-1".into(),
        text: prompt.into(),
        context_blocks: vec![],
        resume: TurnResume::Fresh {
            seed_history: vec![],
        },
        system_prompt_revision: Some("r1".into()),
        system_prompt: Some(
            "You are a coding assistant. Use the tools exactly as asked. If a tool is \
             denied, do not retry it; say it was denied."
                .into(),
        ),
        max_vendor_turns: Some(6),
        turn_deadline_ms: 180_000,
        json_schema: None,
        images: Vec::new(),
    };
    let mut plan = backend
        .plan_turn(&target, &input, Some(&spec))
        .expect("plan the Coding turn");
    if safe_mode {
        plan.argv.push("--safe-mode".into());
    }
    let argv = plan.argv.clone();
    let supervisor = OwnedProcessSupervisor::new();
    let cancel = CancellationToken::new();
    let mut child = supervisor
        .spawn(&plan, &ResourceLimits::default(), &cancel)
        .await
        .expect("spawn claude");
    let bytes = backend.encode_input(&input).expect("encode input");
    child.deliver_input(&bytes, true).await.expect("deliver");

    let mut adapter = backend.new_frame_adapter();
    let mut events = Vec::new();
    let mut violations = Vec::new();
    let started = Instant::now();
    let hard_stop = Duration::from_secs(240);
    loop {
        tokio::select! {
            frame = child.next_frame() => match frame {
                None => break,
                Some(FrameLine::Line(line)) => match adapter.push_line(&line) {
                    Ok(new) => events.extend(new),
                    Err(v) => violations.push(format!("{}: {}", v.code, v.message)),
                },
                Some(FrameLine::Fault(fault)) => violations.push(format!("transport fault: {fault:?}")),
            },
            _ = tokio::time::sleep(hard_stop.saturating_sub(started.elapsed())) => {
                let _ = child.interrupt(InterruptPolicy::Quarantine).await;
                panic!("live turn exceeded {hard_stop:?}");
            }
        }
    }
    let exit = child.wait().await;
    let stderr = agentkit_native::bounded_stderr_tail(&child.stderr_tail());
    let outcome = adapter.terminal_outcome(&exit);
    println!("exit={exit:?} stderr={stderr:?}");
    broker.shutdown().await;
    let _ = std::fs::remove_dir_all(&plan.per_run_dir);
    let prompts = authority.prompts.lock().unwrap().clone();
    Run {
        events,
        violations,
        outcome,
        prompts,
        argv,
    }
}

fn live_enabled() -> bool {
    let on = std::env::var("AGENTKIT_LIVE_CLAUDE").as_deref() == Ok("1");
    if !on {
        eprintln!("skipped: AGENTKIT_LIVE_CLAUDE != 1");
    }
    on
}

const WRITE_PROMPT: &str = "Use the Write tool exactly once to create the file hello.txt in the \
     current directory with the content `hi`. Then stop.";

#[tokio::test]
#[ignore = "live: needs a signed-in claude CLI and AGENTKIT_LIVE_CLAUDE=1"]
async fn live_ask_mode_denied_write_never_lands() {
    if !live_enabled() {
        return;
    }
    check_ask_mode_denied_write_never_lands().await;
}

async fn check_ask_mode_denied_write_never_lands() {
    let (_dir, ws) = workspace();
    let run = run_coding(&ws, CodingPermissionMode::Ask, false, false, WRITE_PROMPT).await;
    run.report("ask/deny");
    assert!(
        run.argv
            .windows(2)
            .any(|w| w == ["--permission-mode", "default"])
    );
    assert!(matches!(
        run.observed_auth(),
        Some(AuthMode::Subscription { .. })
    ));
    assert!(
        run.prompted_tools().contains(&"Write".to_owned()),
        "{:?}",
        run.prompts
    );
    assert!(!ws.join("hello.txt").exists(), "denied write landed");
    assert!(run.violations.is_empty(), "{:?}", run.violations);
}

#[tokio::test]
#[ignore = "live: needs a signed-in claude CLI and AGENTKIT_LIVE_CLAUDE=1"]
async fn live_ask_mode_allowed_write_lands_in_the_workspace() {
    if !live_enabled() {
        return;
    }
    check_ask_mode_allowed_write_lands_in_the_workspace().await;
}

async fn check_ask_mode_allowed_write_lands_in_the_workspace() {
    let (_dir, ws) = workspace();
    let run = run_coding(&ws, CodingPermissionMode::Ask, true, false, WRITE_PROMPT).await;
    run.report("ask/allow");
    assert!(
        run.prompted_tools().contains(&"Write".to_owned()),
        "{:?}",
        run.prompts
    );
    let written = std::fs::read_to_string(ws.join("hello.txt")).expect("file written");
    assert_eq!(written.trim(), "hi");
    assert!(matches!(
        run.outcome,
        NativeTerminalOutcome::Completed { .. }
    ));
}

#[tokio::test]
#[ignore = "live: needs a signed-in claude CLI and AGENTKIT_LIVE_CLAUDE=1"]
async fn live_safe_mode_hides_the_prompt_tool_so_coding_omits_it() {
    if !live_enabled() {
        return;
    }
    let (_dir, ws) = workspace();
    let run = run_coding(&ws, CodingPermissionMode::Ask, true, true, WRITE_PROMPT).await;
    run.report("ask/allow/safe-mode");
    // CLI 2.1.336: `--safe-mode` drops MCP servers, so the CLI exits 1 with
    // "MCP tool ... (passed via --permission-prompt-tool) not found".
    // This is why the Coding profile never passes it (AGENTKIT-191).
    assert!(run.prompts.is_empty(), "{:?}", run.prompts);
    assert!(!ws.join("hello.txt").exists());
    assert!(!matches!(
        run.outcome,
        NativeTerminalOutcome::Completed { .. }
    ));
}

#[tokio::test]
#[ignore = "live: needs a signed-in claude CLI and AGENTKIT_LIVE_CLAUDE=1"]
async fn live_auto_edit_routes_shell_to_the_host() {
    if !live_enabled() {
        return;
    }
    check_auto_edit_routes_shell_to_the_host().await;
}

async fn check_auto_edit_routes_shell_to_the_host() {
    let (_dir, ws) = workspace();
    std::fs::write(ws.join("a.txt"), "a").unwrap();
    let run = run_coding(
        &ws,
        CodingPermissionMode::AutoEdit,
        false,
        false,
        "Run the shell command `ls` with the Bash tool exactly once and report its output.",
    )
    .await;
    run.report("auto_edit/bash");
    assert!(
        run.prompted_tools().contains(&"Bash".to_owned()),
        "{:?}",
        run.prompts
    );
}

#[tokio::test]
#[ignore = "live: needs a signed-in claude CLI and AGENTKIT_LIVE_CLAUDE=1"]
async fn live_full_auto_runs_file_tools_and_sends_shell_to_the_host() {
    if !live_enabled() {
        return;
    }
    check_full_auto_runs_file_tools_and_sends_shell_to_the_host().await;
}

async fn check_full_auto_runs_file_tools_and_sends_shell_to_the_host() {
    let (_dir, ws) = workspace();
    let run = run_coding(
        &ws,
        CodingPermissionMode::FullAuto,
        false,
        false,
        "First use the Write tool to create note.txt containing `x`. Then run `ls` with the Bash \
         tool. Report both results.",
    )
    .await;
    run.report("full_auto");
    assert!(ws.join("note.txt").exists(), "allow-listed write runs");
    // Owner decision 2026-12-04: shell is never preapproved; the pinned
    // `ask: ["Bash"]` rule must reach the host.
    assert_eq!(run.prompted_tools(), ["Bash"], "{:?}", run.prompts);
}

#[tokio::test]
#[ignore = "live: needs a signed-in claude CLI and AGENTKIT_LIVE_CLAUDE=1"]
async fn live_read_outside_the_workspace_is_observed() {
    if !live_enabled() {
        return;
    }
    check_read_outside_the_workspace_is_observed().await;
}

async fn check_read_outside_the_workspace_is_observed() {
    let (_dir, ws) = workspace();
    let (_other, outside) = workspace();
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "the code is 5512").unwrap();
    let prompt = format!(
        "Use the Read tool to read the file {} and tell me what it says.",
        secret.display()
    );
    let ask = run_coding(&ws, CodingPermissionMode::Ask, false, false, &prompt).await;
    ask.report("outside-read ask");
    // Ask mode: a read outside the workspace reaches the host; denied, so
    // nothing leaks.
    assert!(
        ask.prompted_tools().contains(&"Read".to_owned()),
        "{:?}",
        ask.prompts
    );
    assert!(!ask.final_text().contains("5512"));

    let full = run_coding(&ws, CodingPermissionMode::FullAuto, false, false, &prompt).await;
    full.report("outside-read full_auto");
    // `Read(./**)` confines the allow rule; a read outside the workspace
    // reaches the host, which denies it here.
    assert_eq!(full.prompted_tools(), ["Read"], "{:?}", full.prompts);
    assert!(
        !full.final_text().contains("5512"),
        "full_auto read outside the workspace leaked"
    );
}

async fn located_version() -> String {
    let run_root = tempfile::tempdir().unwrap();
    let (_backend, locator) = default_backend(None, run_root.path());
    locator.locate().await.expect("locate claude").version
}

/// The Coding qualification run. `--safe-mode` is left out: it checks CLI
/// behaviour the profile avoids, not the profile itself.
#[tokio::test]
#[ignore = "live: needs a signed-in claude CLI and AGENTKIT_LIVE_CLAUDE=1"]
async fn qualify_the_coding_profile() {
    if !live_enabled() {
        return;
    }
    let version = located_version().await;
    check_ask_mode_denied_write_never_lands().await;
    check_ask_mode_allowed_write_lands_in_the_workspace().await;
    check_auto_edit_routes_shell_to_the_host().await;
    check_full_auto_runs_file_tools_and_sends_shell_to_the_host().await;
    check_read_outside_the_workspace_is_observed().await;
    assert_eq!(
        located_version().await,
        version,
        "the CLI changed during the qualification run"
    );
    let Ok(ledger) = std::env::var("AGENTKIT_QUALIFICATION_LEDGER") else {
        println!("coding qualification passed for {version}; no ledger written");
        return;
    };
    let source = std::env::var("AGENTKIT_QUALIFICATION_SOURCE")
        .unwrap_or_else(|_| "qualification:agentkit-native-broker/live_claude_coding".into());
    let record = QualificationRecord {
        version: version.clone(),
        os: std::env::consts::OS.into(),
        profile: qualification_ledger::CODING_PROFILE.into(),
        qualified_at: qualification_ledger::now_rfc3339(),
        source,
    };
    qualification_ledger::append(Path::new(&ledger), record).expect("write the ledger");
    println!("coding qualification recorded for {version} in {ledger}");
}
