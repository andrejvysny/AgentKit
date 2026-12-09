//! Replays a sanitized capture of the real Claude Code CLI 2.1.340 with the
//! built-in advisor (ADR 0049), recorded by `tests/live_advisor.rs` on
//! 2026-12-09: one `PlainChat` turn, executor `sonnet`, `advisorModel: opus`
//! in the pinned `--settings` file. The launch differed from the driver's in
//! two ways: `--debug-file <path>` was appended to its argv, and its pinned
//! `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` was dropped. With that
//! variable set, the CLI never offers the advisor. It is a diagnostic
//! capture, not a qualification. Paths, `credential_expires_at` and the
//! encrypted advice are redacted; frames are otherwise verbatim.

use agentkit_claude::ClaudeStreamAdapter;
use agentkit_native::{
    AdvisorOutcome, AdvisorUsage, NativeEvent, NativeTerminalOutcome, ProcessExit,
    StreamFrameAdapter, TokenSet,
};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/live-2.1.340");

fn exit_ok() -> ProcessExit {
    ProcessExit {
        pid: 1,
        generation: 1,
        exit_code: Some(0),
        signal: None,
        after_interrupt: false,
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

/// The `server_tool_use` and `advisor_tool_result` blocks arrive in their
/// own `assistant` frames, and the result block also whole in a
/// `content_block_start`: still exactly one consult.
#[test]
fn advisor_consult_is_reported_once_with_redacted_advice() {
    let (adapter, events) = replay("plain_advisor_opus");
    let consults: Vec<&NativeEvent> = events
        .iter()
        .filter(|e| matches!(e, NativeEvent::AdvisorConsulted { .. }))
        .collect();
    assert_eq!(
        consults,
        [&NativeEvent::AdvisorConsulted {
            vendor_tool_use_id: "srvtoolu_019WTYhwCSPTrofjZEF1hSR2".into(),
            outcome: AdvisorOutcome::Redacted,
            text: None,
            error_code: None,
            // The redacted result block carries no `stop_reason`.
            stop_reason: None,
            parent_tool_use_id: None,
        }]
    );
    // The advisor call is no vendor tool card, and no block went unread.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, NativeEvent::ToolObservation { .. }))
    );
    assert!(
        adapter.ignored_frames().is_empty(),
        "{:?}",
        adapter.ignored_frames()
    );
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            NativeEvent::MessageCompleted { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["Paris."]);
}

/// The result frame's top-level counters are the executor's two `message`
/// iterations only; the advisor's tokens are in its `advisor_message`
/// iteration (and `modelUsage`), while `total_cost_usd` includes its cost.
#[test]
fn advisor_tokens_stay_apart_from_the_executor_counters() {
    let (adapter, _) = replay("plain_advisor_opus");
    let NativeTerminalOutcome::Completed {
        text,
        usage: Some(usage),
        ..
    } = adapter.terminal_outcome(&exit_ok())
    else {
        panic!("expected a completed turn with usage");
    };
    assert_eq!(text, "Paris.");
    assert_eq!(
        usage.per_turn,
        Some(TokenSet {
            input_tokens: Some(4),
            output_tokens: Some(32),
            cache_read_tokens: Some(2259),
            cache_write_tokens: Some(2386),
        })
    );
    assert_eq!(
        usage.advisor.as_deref(),
        Some(&AdvisorUsage {
            iterations: 1,
            model: Some("claude-opus-5-5".into()),
            tokens: TokenSet {
                input_tokens: Some(3841),
                output_tokens: Some(165),
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(0),
            },
        })
    );
    // Executor 0.0099074 plus advisor 0.018664 (`modelUsage[*].costUSD`).
    assert_eq!(usage.api_equivalent_estimate_usd, Some(0.0285714));
}

#[test]
fn init_reports_the_capturing_cli_version() {
    let (_, events) = replay("plain_advisor_opus");
    let version = events.iter().find_map(|e| match e {
        NativeEvent::Init {
            observed_version, ..
        } => observed_version.clone(),
        _ => None,
    });
    assert_eq!(version.as_deref(), Some("2.1.340"));
}
