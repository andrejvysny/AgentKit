//! Replays sanitized captures of the real Claude Code CLI 2.1.336 recorded
//! by the ADR 0043 spikes (2026-12-03) in a clean, Finder-like environment:
//! the exact `Generation` argv with `--json-schema` (prompt on stdin), the
//! permission prompt tool's deny and `AskUserQuestion` paths, SIGINT while
//! the prompt tool was parked, and an invalid API key. Paths and
//! `credential_expires_at` are redacted; frames are otherwise verbatim.

use agentkit_claude::ClaudeStreamAdapter;
use agentkit_native::{
    NativeEvent, NativeTerminalOutcome, ProcessExit, StreamFrameAdapter, VendorToolPhase,
};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/live-2.1.336");

fn exit(code: Option<i32>, after_interrupt: bool) -> ProcessExit {
    ProcessExit {
        pid: 1,
        generation: 1,
        exit_code: code,
        signal: None,
        after_interrupt,
    }
}

fn replay(name: &str) -> (ClaudeStreamAdapter, Vec<NativeEvent>) {
    let path = format!("{DIR}/{name}.ndjson");
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut adapter = ClaudeStreamAdapter::new();
    let mut events = Vec::new();
    for (n, line) in raw.lines().enumerate() {
        match adapter.push_line(line.as_bytes()) {
            Ok(mut evs) => events.append(&mut evs),
            Err(v) => panic!("{name}:{}: protocol violation {v:?}", n + 1),
        }
    }
    (adapter, events)
}

fn tool_results(events: &[NativeEvent]) -> Vec<(String, Option<bool>, Option<String>)> {
    events
        .iter()
        .filter_map(|e| match e {
            NativeEvent::ToolObservation {
                phase: VendorToolPhase::Result,
                name,
                is_error,
                result,
                ..
            } => Some((name.clone(), *is_error, result.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn structured_output_completes_with_json_result_text() {
    let (adapter, events) = replay("generation-structured-output");
    let text = match adapter.terminal_outcome(&exit(Some(0), false)) {
        NativeTerminalOutcome::Completed { text, .. } => text,
        other => panic!("expected Completed, got {other:?}"),
    };
    // The CLI injects its own `StructuredOutput` tool even with
    // `--tools ""` and `--max-turns 1`; the result text is the JSON object.
    let value: serde_json::Value = serde_json::from_str(&text).expect("result text is JSON");
    assert_eq!(value["label"], "spam");
    let results = tool_results(&events);
    assert!(
        results
            .iter()
            .any(|(name, _, _)| name == "StructuredOutput"),
        "{results:?}"
    );
}

#[test]
fn prompt_tool_deny_is_recorded_as_a_permission_denial() {
    let (adapter, events) = replay("prompt-tool-deny");
    assert!(matches!(
        adapter.terminal_outcome(&exit(Some(0), false)),
        NativeTerminalOutcome::Completed { .. }
    ));
    let evidence = adapter.result_evidence().expect("result evidence");
    assert_eq!(evidence.permission_denials, vec!["Bash".to_owned()]);
    let results = tool_results(&events);
    assert!(
        results
            .iter()
            .any(|(name, is_error, _)| name == "Bash" && *is_error == Some(true)),
        "{results:?}"
    );
}

#[test]
fn ask_user_question_answer_returns_through_the_tool_result() {
    let (adapter, events) = replay("prompt-tool-ask-user-question");
    assert!(matches!(
        adapter.terminal_outcome(&exit(Some(0), false)),
        NativeTerminalOutcome::Completed { .. }
    ));
    let results = tool_results(&events);
    let (_, _, result) = results
        .iter()
        .find(|(name, _, _)| name == "AskUserQuestion")
        .unwrap_or_else(|| panic!("{results:?}"));
    assert!(result.as_deref().unwrap_or_default().contains("Red"));
}

#[test]
fn interrupt_while_parked_never_completes() {
    let (adapter, _) = replay("interrupt-while-parked");
    // The CLI exited 0 after SIGINT with an `error_during_execution` result.
    let outcome = adapter.terminal_outcome(&exit(Some(0), true));
    assert!(
        !matches!(outcome, NativeTerminalOutcome::Completed { .. }),
        "interrupted turn must not complete: {outcome:?}"
    );
    let evidence = adapter.result_evidence().expect("result evidence");
    assert_eq!(evidence.subtype, "error_during_execution");
}

#[test]
fn invalid_api_key_success_subtype_with_is_error_never_completes() {
    // The CLI reports `subtype: success` with `is_error: true` and exits 1.
    let (adapter, _) = replay("invalid-api-key");
    let evidence = adapter.result_evidence().expect("result evidence");
    assert!(evidence.is_error);
    for code in [Some(0), Some(1)] {
        let outcome = adapter.terminal_outcome(&exit(code, false));
        assert!(
            !matches!(outcome, NativeTerminalOutcome::Completed { .. }),
            "exit {code:?}: {outcome:?}"
        );
    }
}

fn init_auth(events: &[NativeEvent]) -> Option<agentkit_native::AuthMode> {
    events.iter().find_map(|e| match e {
        NativeEvent::Init { observed_auth, .. } => observed_auth.clone(),
        _ => None,
    })
}

#[test]
fn init_reports_the_serving_auth_route() {
    let (_, subscription) = replay("generation-structured-output");
    assert!(matches!(
        init_auth(&subscription),
        Some(agentkit_native::AuthMode::Subscription { .. })
    ));
    let (_, api_key) = replay("invalid-api-key");
    assert_eq!(init_auth(&api_key), Some(agentkit_native::AuthMode::ApiKey));
}
