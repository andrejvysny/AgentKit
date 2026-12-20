//! Opt-in live qualification of the Claude Code CLI's built-in advisor
//! (ADR 0049) on one `PlainChat` turn. The turn uses the exact launch plan
//! the driver builds: `--setting-sources ""`, `--safe-mode`, `--tools ""`,
//! `--max-turns 1`, and `advisorModel` in the pinned `--settings` file.
//!
//! Skipped unless `AGENTKIT_LIVE_CLAUDE=1`, and `#[ignore]`d so a plain
//! `cargo test` never spends tokens. Each run spends the executor's and the
//! advisor's tokens on the signed-in account.
//!
//! With `AGENTKIT_LIVE_CAPTURE_DIR` set, every raw stdout line is written to
//! `<dir>/<label>.ndjson` before the adapter sees it, and the redacted argv,
//! staged settings, exit and stderr tail to `<dir>/<label>.meta.json`.
//! Captures are raw: scrub them before they become fixtures.
//!
//! ```text
//! AGENTKIT_LIVE_CLAUDE=1 AGENTKIT_LIVE_CAPTURE_DIR=/tmp/ak-advisor \
//!     cargo test --locked -p agentkit-claude --test live_advisor -- \
//!     --ignored --nocapture --exact live_plain_chat_turn_consults_the_vendor_advisor
//! ```
//!
//! Knobs: `AGENTKIT_LIVE_EXECUTOR_MODEL` (default `sonnet`),
//! `AGENTKIT_LIVE_ADVISOR_MODEL` (default `opus`), and
//! `AGENTKIT_LIVE_ADVISOR_RESUME=1`, which adds an exact resume of the same
//! session with the advisor turned off (a second CLI run).
//! `AGENTKIT_LIVE_DEBUG_FILE=<path>` appends `--debug-file <path>` for a
//! diagnostic run, and `AGENTKIT_LIVE_DROP_ENV=<KEY>` removes one variable
//! the launch plan pins. `AGENTKIT_LIVE_EXTRA_ENV=<NAME>=<VALUE>` adds one
//! variable to the plan's environment and keeps every pinned one; it refuses
//! a NAME the plan already pins, and `AGENTKIT_LIVE_DROP_ENV`. All three
//! change the launch, so such a run never qualifies: its capture is labelled
//! `diag` and its meta file says `"diagnostic": true`.
//! `AGENTKIT_LIVE_QUALIFY=1` marks a qualifying run: it refuses every
//! diagnostic knob and checks the plan still pins
//! `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`. The resume path has only
//! run against a stub CLI.
//!
//! The support matrix marks `advisor-model` `Supported` on 2.1.340 only and
//! `Capable` on other versions at or above its floor; below it, this probe
//! admits the flag itself ([`probe_capabilities`]) and says so. Everything
//! else is the driver's own plan.
//!
//! History on CLI 2.1.340 (2026-12-09), evidence in
//! `docs/qualification/ADR-0049-advisor-live-2026-12-09.md`: runs 1, 2 and 5
//! FAILED because the pinned `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`
//! closes the CLI's remote advisor gate; diagnostic runs 3, 4 and 6 found
//! the cause and the local gate variable. The launch now pins
//! `CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1` on advisor turns, and
//! qualifying run 7 PASSED (`sonnet` executor, `opus` advisor, macOS).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agentkit_claude::ClaudeStreamAdapter;
use agentkit_claude::backend::default_backend;
use agentkit_claude::discovery::ClaudeSupportMatrix;
use agentkit_claude::transport::OwnedProcessSupervisor;
use agentkit_native::{
    AdvisorOutcome, AuthExpectation, CapabilitySnapshot, CapabilityState, ContentPolicy,
    EXECUTION_TARGET_SCHEMA_VERSION, ExecutableEvidence, FrameLine, InterruptPolicy, LaunchPlan,
    NativeBackend, NativeEvent, NativeExecutionTarget, NativeProfile, NativeTerminalOutcome,
    OwnedChildHandle, ProcessExit, ProcessSupervisor, ResourceLimits, StreamFrameAdapter,
    TurnInput, TurnResume,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const PROMPT: &str = "Before you answer, call the advisor tool exactly once. Then answer in one \
     short line: what is the capital of France? If no tool named advisor is available to you, \
     reply exactly NO_ADVISOR and nothing else.";

const RESUME_PROMPT: &str = "Which city did you name in your previous answer? Reply with the \
     city name only.";

struct Run {
    lines: Vec<String>,
    events: Vec<NativeEvent>,
    violations: Vec<String>,
    outcome: NativeTerminalOutcome,
    ignored: Vec<(String, u64)>,
}

impl Run {
    fn consults(&self) -> Vec<&NativeEvent> {
        self.events
            .iter()
            .filter(|e| matches!(e, NativeEvent::AdvisorConsulted { .. }))
            .collect()
    }

    fn observed_version(&self) -> Option<String> {
        self.events.iter().find_map(|e| match e {
            NativeEvent::Init {
                observed_version, ..
            } => observed_version.clone(),
            _ => None,
        })
    }

    fn session_id(&self) -> Option<String> {
        match &self.outcome {
            NativeTerminalOutcome::Completed { session_id, .. } => Some(session_id.clone()),
            _ => None,
        }
    }

    fn text(&self) -> String {
        match &self.outcome {
            NativeTerminalOutcome::Completed { text, .. } => text.clone(),
            other => format!("{other:?}"),
        }
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_owned())
}

/// The matrix's snapshot, with `advisor-model` admitted when the matrix does
/// not admit it (versions below its floor), so the probe can still test them.
fn probe_capabilities(version: &str) -> CapabilitySnapshot {
    let mut snapshot = ClaudeSupportMatrix::snapshot(Some(version));
    let matrix = snapshot.state("advisor-model");
    if !matrix.is_capable() {
        snapshot.flags.insert(
            "advisor-model".into(),
            CapabilityState::Capable {
                reason: format!("live probe; the matrix says {matrix:?}"),
            },
        );
    }
    snapshot
}

fn target(evidence: &ExecutableEvidence, advisor: Option<String>) -> NativeExecutionTarget {
    NativeExecutionTarget {
        schema_version: EXECUTION_TARGET_SCHEMA_VERSION,
        backend: "claude-code".into(),
        backend_version: Some(evidence.version.clone()),
        profile: NativeProfile::PlainChat,
        executable: evidence.path.display().to_string(),
        requested_model: Some(env_or("AGENTKIT_LIVE_EXECUTOR_MODEL", "sonnet")),
        requested_effort: None,
        auth_expectation: AuthExpectation::SubscriptionLogin,
        capabilities: probe_capabilities(&evidence.version),
        config_identity: "live-advisor".into(),
        system_prompt_revision: Some("r1".into()),
        content: ContentPolicy::default(),
        feature_class: None,
        coding: None,
        advisor_model: advisor,
        reasoning_summaries: false,
    }
}

fn input(id: &str, text: &str, resume: TurnResume) -> TurnInput {
    TurnInput {
        input_id: id.into(),
        text: text.into(),
        context_blocks: vec![],
        resume,
        system_prompt_revision: Some("r1".into()),
        system_prompt: Some("You are a terse assistant.".into()),
        // `None` keeps the profile's own bound: `--max-turns 1`.
        max_vendor_turns: None,
        turn_deadline_ms: 180_000,
        json_schema: None,
        images: Vec::new(),
    }
}

/// Raw lines go to `<dir>/<label>.ndjson` as they arrive, so a failed
/// assertion or a panic later never loses the capture.
fn capture_file(label: &str) -> Option<std::fs::File> {
    let dir = PathBuf::from(std::env::var_os("AGENTKIT_LIVE_CAPTURE_DIR")?);
    std::fs::create_dir_all(&dir).expect("capture dir");
    Some(std::fs::File::create(dir.join(format!("{label}.ndjson"))).expect("capture file"))
}

fn write_meta(label: &str, meta: &Value) {
    let Some(dir) = std::env::var_os("AGENTKIT_LIVE_CAPTURE_DIR") else {
        return;
    };
    let path = Path::new(&dir).join(format!("{label}.meta.json"));
    std::fs::write(path, serde_json::to_vec_pretty(meta).unwrap()).expect("meta file");
}

/// Argv with the private run directory and the executable path replaced,
/// so the meta file never carries the user's home path.
fn redacted_argv(argv: &[String], per_run_dir: &Path) -> Vec<String> {
    let run = per_run_dir.display().to_string();
    argv.iter()
        .enumerate()
        .map(|(i, a)| {
            if i == 0 {
                "claude".into()
            } else {
                a.replace(&run, "<run>")
            }
        })
        .collect()
}

/// Any diagnostic knob changes the launch: such a run never qualifies.
fn diagnostic() -> bool {
    std::env::var_os("AGENTKIT_LIVE_DEBUG_FILE").is_some()
        || std::env::var_os("AGENTKIT_LIVE_DROP_ENV").is_some()
        || std::env::var_os("AGENTKIT_LIVE_EXTRA_ENV").is_some()
}

/// `AGENTKIT_LIVE_QUALIFY=1`: the run must be the shipped launch. It
/// refuses the diagnostic knobs and checks the plan still pins
/// `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`.
fn qualifying() -> bool {
    let on = std::env::var("AGENTKIT_LIVE_QUALIFY").as_deref() == Ok("1");
    assert!(
        !(on && diagnostic()),
        "AGENTKIT_LIVE_QUALIFY=1 refuses AGENTKIT_LIVE_DEBUG_FILE, AGENTKIT_LIVE_DROP_ENV \
         and AGENTKIT_LIVE_EXTRA_ENV"
    );
    on
}

/// `AGENTKIT_LIVE_EXTRA_ENV=NAME=VALUE`: one variable to add to the plan's
/// environment. It is applied after the spawn strips the ambient
/// `CLAUDE_CODE_*` family, so it reaches the CLI.
fn extra_env() -> Option<(String, String)> {
    let raw = std::env::var("AGENTKIT_LIVE_EXTRA_ENV").ok()?;
    let (name, value) = raw
        .split_once('=')
        .expect("AGENTKIT_LIVE_EXTRA_ENV must be NAME=VALUE");
    assert!(
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
        "AGENTKIT_LIVE_EXTRA_ENV needs a NAME of [A-Z0-9_]+, got {name:?}"
    );
    Some((name.to_owned(), value.to_owned()))
}

/// The driver's own plan, with the diagnostic knobs applied when set.
fn plan_turn(
    backend: &dyn NativeBackend,
    target: &NativeExecutionTarget,
    input: &TurnInput,
    label: &str,
) -> LaunchPlan {
    let mut plan = backend
        .plan_turn(target, input, None)
        .expect("plan the PlainChat turn");
    let pinned = plan.env.clone();
    if let Some(path) = std::env::var_os("AGENTKIT_LIVE_DEBUG_FILE") {
        plan.argv.push("--debug-file".into());
        plan.argv.push(path.to_string_lossy().into_owned());
    }
    if let Ok(key) = std::env::var("AGENTKIT_LIVE_DROP_ENV") {
        plan.env.retain(|(k, _)| *k != key);
    }
    if let Some(extra) = extra_env() {
        // The spawn applies the pairs in order, so a repeated NAME would
        // override the pinned value.
        assert!(
            !pinned.iter().any(|(k, _)| *k == extra.0),
            "AGENTKIT_LIVE_EXTRA_ENV refuses {:?}: the plan already pins it",
            extra.0
        );
        plan.env.push(extra.clone());
        // Additive only: every pinned pair stays as the driver set it, so
        // `AGENTKIT_LIVE_DROP_ENV` is refused too.
        let mut expected = pinned;
        expected.push(extra);
        assert_eq!(
            plan.env, expected,
            "AGENTKIT_LIVE_EXTRA_ENV adds one variable and keeps every pinned one"
        );
    }
    if qualifying() {
        assert!(
            plan.env
                .iter()
                .any(|(k, v)| k == "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" && v == "1"),
            "the shipped launch pins nonessential traffic off: {:?}",
            plan.env
        );
        if target.advisor_model.is_some() {
            assert!(
                plan.env
                    .iter()
                    .any(|(k, v)| k == "CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL" && v == "1"),
                "the shipped advisor launch pins the advisor gate: {:?}",
                plan.env
            );
        }
    }
    // The plan's env never carries credential material (`LaunchPlan::env`).
    println!("[{label}] plan env={:?}", plan.env);
    plan
}

/// How this launch differs from the driver's, for the meta file.
fn launch_meta(plan: &LaunchPlan) -> Value {
    json!({
        "diagnostic": diagnostic(),
        "qualifying": std::env::var("AGENTKIT_LIVE_QUALIFY").as_deref() == Ok("1"),
        "env": plan.env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
        "extraEnv": extra_env().map(|(k, v)| format!("{k}={v}")),
        "dropEnv": std::env::var("AGENTKIT_LIVE_DROP_ENV").ok(),
        "debugFile": std::env::var_os("AGENTKIT_LIVE_DEBUG_FILE").is_some(),
    })
}

async fn run_turn(
    backend: &dyn NativeBackend,
    target: &NativeExecutionTarget,
    input: &TurnInput,
    label: &str,
) -> Run {
    let plan = plan_turn(backend, target, input, label);
    let launch = launch_meta(&plan);
    let settings = std::fs::read_to_string(plan.per_run_dir.join("settings.json")).unwrap();
    let argv = redacted_argv(&plan.argv, &plan.per_run_dir);
    println!("[{label}] argv={argv:?}\n[{label}] settings={settings}");
    let supervisor = OwnedProcessSupervisor::new();
    let mut child = supervisor
        .spawn(&plan, &ResourceLimits::default(), &CancellationToken::new())
        .await
        .expect("spawn claude");
    let bytes = backend.encode_input(input).expect("encode input");
    child.deliver_input(&bytes, true).await.expect("deliver");
    let mut adapter = ClaudeStreamAdapter::new();
    let (lines, events, violations) = drain(child.as_mut(), &mut adapter, label).await;
    let exit = child.wait().await;
    let stderr = agentkit_native::bounded_stderr_tail(&child.stderr_tail());
    let outcome = adapter.terminal_outcome(&exit);
    write_meta(label, &meta(launch, &argv, &settings, &exit, &stderr));
    let _ = std::fs::remove_dir_all(&plan.per_run_dir);
    let ignored = adapter
        .ignored_frames()
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    Run {
        lines,
        events,
        violations,
        outcome,
        ignored,
    }
}

/// Reads stdout to EOF. Each raw line is captured before the adapter sees
/// it.
async fn drain(
    child: &mut dyn OwnedChildHandle,
    adapter: &mut ClaudeStreamAdapter,
    label: &str,
) -> (Vec<String>, Vec<NativeEvent>, Vec<String>) {
    let mut capture = capture_file(label);
    let (mut lines, mut events, mut violations) = (Vec::new(), Vec::new(), Vec::new());
    let started = Instant::now();
    let hard_stop = Duration::from_secs(240);
    loop {
        tokio::select! {
            frame = child.next_frame() => match frame {
                None => break,
                Some(FrameLine::Line(line)) => {
                    if let Some(file) = capture.as_mut() {
                        file.write_all(&line).and_then(|()| file.write_all(b"\n")).unwrap();
                    }
                    lines.push(String::from_utf8_lossy(&line).into_owned());
                    match adapter.push_line(&line) {
                        Ok(new) => events.extend(new),
                        Err(v) => violations.push(format!("{}: {}", v.code, v.message)),
                    }
                }
                Some(FrameLine::Fault(fault)) => violations.push(format!("transport fault: {fault:?}")),
            },
            _ = tokio::time::sleep(hard_stop.saturating_sub(started.elapsed())) => {
                let _ = child.interrupt(InterruptPolicy::Quarantine).await;
                panic!("live turn exceeded {hard_stop:?}");
            }
        }
    }
    (lines, events, violations)
}

fn meta(launch: Value, argv: &[String], settings: &str, exit: &ProcessExit, stderr: &str) -> Value {
    json!({
        "launch": launch,
        "argv": argv,
        "settings": settings,
        "exitCode": exit.exit_code,
        "signal": exit.signal,
        "stderrTail": stderr,
    })
}

/// Where the advisor shows up in the raw stream: complete `assistant`
/// frames versus `content_block_start` framing, the result frame's
/// `usage.iterations` types and `modelUsage` keys.
fn report_shapes(label: &str, run: &Run) {
    let mut in_assistant = Vec::new();
    let mut in_block_start = Vec::new();
    let mut result_usage = Value::Null;
    for (n, line) in run.lines.iter().enumerate() {
        let Ok(frame) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match frame["type"].as_str() {
            Some("assistant") => {
                for block in frame["message"]["content"].as_array().into_iter().flatten() {
                    in_assistant.push((n + 1, block["type"].as_str().unwrap_or("?").to_owned()));
                }
            }
            Some("stream_event") if frame["event"]["type"] == "content_block_start" => {
                let ty = frame["event"]["content_block"]["type"]
                    .as_str()
                    .unwrap_or("?");
                in_block_start.push((n + 1, ty.to_owned()));
            }
            Some("result") => {
                result_usage = json!({
                    "usage": frame["usage"],
                    "modelUsage": frame["modelUsage"],
                    "total_cost_usd": frame["total_cost_usd"],
                    "num_turns": frame["num_turns"],
                    "subtype": frame["subtype"],
                });
            }
            _ => {}
        }
    }
    println!("[{label}] assistant blocks (line, type): {in_assistant:?}");
    println!("[{label}] content_block_start (line, type): {in_block_start:?}");
    println!("[{label}] result: {result_usage}");
    println!("[{label}] ignored: {:?}", run.ignored);
    println!("[{label}] violations: {:?}", run.violations);
}

fn live_enabled() -> bool {
    let on = std::env::var("AGENTKIT_LIVE_CLAUDE").as_deref() == Ok("1");
    if !on {
        eprintln!("skipped: AGENTKIT_LIVE_CLAUDE != 1");
    }
    on
}

#[tokio::test]
#[ignore = "live: needs a signed-in claude CLI and AGENTKIT_LIVE_CLAUDE=1; spends executor and advisor tokens"]
async fn live_plain_chat_turn_consults_the_vendor_advisor() {
    if !live_enabled() {
        return;
    }
    let run_root = tempfile::tempdir().unwrap();
    let (backend, locator) = default_backend(None, run_root.path());
    let evidence = locator.locate().await.expect("locate claude");
    let advisor = env_or("AGENTKIT_LIVE_ADVISOR_MODEL", "opus");
    let target = target(&evidence, Some(advisor.clone()));
    println!(
        "cli={} advisor-model capability={:?}",
        evidence.version,
        target.capabilities.state("advisor-model")
    );
    let fresh_input = input(
        "live-advisor-1",
        PROMPT,
        TurnResume::Fresh {
            seed_history: vec![],
        },
    );
    let kind = if qualifying() {
        println!("QUALIFYING RUN: the driver's launch, unchanged");
        "qualify"
    } else if diagnostic() {
        println!("DIAGNOSTIC RUN: the launch differs from the driver's; not a qualification");
        "diag"
    } else {
        "fresh"
    };
    let label = format!("advisor-{kind}-{advisor}");
    let fresh = run_turn(&backend, &target, &fresh_input, &label).await;
    report_fresh(&label, &fresh);
    assert_consulted(&fresh);

    if std::env::var("AGENTKIT_LIVE_ADVISOR_RESUME").as_deref() == Ok("1") {
        resume_with_the_advisor_off(&backend, &evidence, &fresh).await;
    }
}

fn report_fresh(label: &str, fresh: &Run) {
    report_shapes(label, fresh);
    println!("[{label}] init version={:?}", fresh.observed_version());
    println!("[{label}] consults={:?}", fresh.consults());
    println!("[{label}] final={}", fresh.text());
    if let NativeTerminalOutcome::Completed { usage, .. } = &fresh.outcome {
        println!(
            "[{label}] advisor usage={:?}",
            usage.as_ref().and_then(|u| u.advisor.as_ref())
        );
    }
}

/// The qualification bar: a clean, completed turn with at least one consult
/// that returned advice (plain or encrypted).
fn assert_consulted(fresh: &Run) {
    assert!(fresh.violations.is_empty(), "{:?}", fresh.violations);
    assert!(
        matches!(fresh.outcome, NativeTerminalOutcome::Completed { .. }),
        "{:?}",
        fresh.outcome
    );
    assert!(
        fresh.consults().iter().any(|e| matches!(
            e,
            NativeEvent::AdvisorConsulted {
                outcome: AdvisorOutcome::Advice | AdvisorOutcome::Redacted,
                ..
            }
        )),
        "the advisor was never consulted: {:?}",
        fresh.consults()
    );
}

/// Exact resume of a session whose history holds advisor blocks, after the
/// advisor was turned off (ADR 0049, Unverified).
async fn resume_with_the_advisor_off(
    backend: &dyn NativeBackend,
    evidence: &ExecutableEvidence,
    fresh: &Run,
) {
    let session = fresh.session_id().expect("fresh turn session id");
    let resume_input = input(
        "live-advisor-2",
        RESUME_PROMPT,
        TurnResume::Exact {
            vendor_session_id: session.clone(),
        },
    );
    let label = "advisor-resume-off";
    let resumed = run_turn(backend, &target(evidence, None), &resume_input, label).await;
    report_shapes(label, &resumed);
    println!("[{label}] consults={:?}", resumed.consults());
    println!("[{label}] final={}", resumed.text());
    assert!(resumed.violations.is_empty(), "{:?}", resumed.violations);
    assert_eq!(resumed.session_id().as_deref(), Some(session.as_str()));
}
