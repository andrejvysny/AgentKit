//! Vendor advisor blocks in the stream (ADR 0049). Fixture shapes follow
//! the public Messages API types (`server_tool_use` named `advisor`,
//! `advisor_tool_result`, `usage.iterations` entries of type
//! `advisor_message`). The live 2.1.340 capture is replayed by
//! `tests/live_fixture_replay_2_1_340.rs`.

use agentkit_native::{
    AdvisorOutcome, NativeEvent, NativeTerminalOutcome, ProcessExit, StreamFrameAdapter,
};
use serde_json::{Value, json};

use super::{ClaudeStreamAdapter, MAX_TOOL_RESULT_BYTES, TOOL_RESULT_TRUNCATION_MARKER};

const INIT: &str =
    r#"{"type":"system","subtype":"init","session_id":"sess-1","model":"claude-sonnet-4-5"}"#;
const RESULT_OK: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.","session_id":"sess-1","usage":{"input_tokens":11,"output_tokens":5,"iterations":[]}}"#;

const CALL: &str = r#"{"type":"server_tool_use","id":"srvtoolu_1","name":"advisor","input":{}}"#;
const ADVICE: &str = r#"{"type":"advisor_tool_result","tool_use_id":"srvtoolu_1","content":{"type":"advisor_result","text":"Check the lock order first.","stop_reason":"end_turn"}}"#;

fn assistant(blocks: &[&str], parent: Option<&str>) -> String {
    let parent = parent.map_or("null".to_owned(), |p| format!("{p:?}"));
    format!(
        r#"{{"type":"assistant","message":{{"id":"msg_1","content":[{}]}},"session_id":"sess-1","parent_tool_use_id":{parent}}}"#,
        blocks.join(",")
    )
}

fn stream(event: Value) -> String {
    json!({"type": "stream_event", "event": event, "session_id": "sess-1"}).to_string()
}

fn push(adapter: &mut ClaudeStreamAdapter, line: &str) -> Vec<NativeEvent> {
    adapter
        .push_line(line.as_bytes())
        .expect("advisor frames are never a protocol violation")
}

fn consults(events: &[NativeEvent]) -> Vec<&NativeEvent> {
    events
        .iter()
        .filter(|e| matches!(e, NativeEvent::AdvisorConsulted { .. }))
        .collect()
}

fn exit_ok() -> ProcessExit {
    ProcessExit {
        pid: 1,
        generation: 1,
        exit_code: Some(0),
        signal: None,
        after_interrupt: false,
    }
}

fn advice_event(parent: Option<&str>) -> NativeEvent {
    NativeEvent::AdvisorConsulted {
        vendor_tool_use_id: "srvtoolu_1".into(),
        outcome: AdvisorOutcome::Advice,
        text: Some("Check the lock order first.".into()),
        error_code: None,
        stop_reason: Some("end_turn".into()),
        parent_tool_use_id: parent.map(str::to_owned),
    }
}

#[test]
fn full_message_reports_one_consult_and_keeps_root_text() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, INIT);
    let text = r#"{"type":"text","text":"Done."}"#;
    let events = push(&mut adapter, &assistant(&[CALL, ADVICE, text], None));
    assert_eq!(
        events,
        vec![
            advice_event(None),
            NativeEvent::MessageCompleted {
                text: "Done.".into()
            },
        ]
    );
    push(&mut adapter, RESULT_OK);
    assert!(
        adapter.ignored_frames().is_empty(),
        "{:?}",
        adapter.ignored_frames()
    );
    // The advice is never root text.
    assert_eq!(adapter.partial_text().as_deref(), Some("Done."));
    assert!(matches!(
        adapter.terminal_outcome(&exit_ok()),
        NativeTerminalOutcome::Completed { ref text, .. } if text == "Done."
    ));
}

#[test]
fn blocks_split_across_messages_report_one_consult() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, INIT);
    let mut events = push(&mut adapter, &assistant(&[CALL], None));
    events.extend(push(&mut adapter, &assistant(&[ADVICE], None)));
    assert_eq!(events, vec![advice_event(None)]);
}

#[test]
fn streamed_blocks_are_tolerated_and_reported_once_from_the_message() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, INIT);
    let call: Value = serde_json::from_str(CALL).unwrap();
    let advice: Value = serde_json::from_str(ADVICE).unwrap();
    let partials = [
        stream(json!({"type": "message_start", "message": {"id": "msg_1"}})),
        stream(json!({"type": "content_block_start", "index": 0, "content_block": call})),
        stream(json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": ""}})),
        stream(json!({"type": "content_block_stop", "index": 0})),
        stream(json!({"type": "content_block_start", "index": 1, "content_block": advice})),
        stream(json!({"type": "content_block_stop", "index": 1})),
        stream(json!({"type": "content_block_start", "index": 2,
            "content_block": {"type": "text", "text": ""}})),
        stream(json!({"type": "content_block_delta", "index": 2,
            "delta": {"type": "text_delta", "text": "Done."}})),
        stream(json!({"type": "content_block_stop", "index": 2})),
    ];
    let mut events = Vec::new();
    for line in &partials {
        events.extend(push(&mut adapter, line));
    }
    assert!(consults(&events).is_empty(), "partials carry no consult");
    assert_eq!(
        events,
        vec![NativeEvent::TextDelta {
            text: "Done.".into()
        }]
    );
    let text = r#"{"type":"text","text":"Done."}"#;
    let events = push(&mut adapter, &assistant(&[CALL, ADVICE, text], None));
    assert_eq!(consults(&events), vec![&advice_event(None)]);
    push(&mut adapter, RESULT_OK);
    assert_eq!(adapter.partial_text().as_deref(), Some("Done."));
}

#[test]
fn redacted_and_failed_consults_carry_no_advice_text() {
    let mut adapter = ClaudeStreamAdapter::new();
    let redacted = r#"{"type":"advisor_tool_result","tool_use_id":"srvtoolu_2","content":{"type":"advisor_redacted_result","encrypted_content":"OPAQUE-BLOB","stop_reason":"max_tokens"}}"#;
    let failed = r#"{"type":"advisor_tool_result","tool_use_id":"srvtoolu_3","content":{"type":"advisor_tool_result_error","error_code":"max_uses_exceeded"}}"#;
    let events = push(&mut adapter, &assistant(&[redacted, failed], None));
    assert_eq!(
        events,
        vec![
            NativeEvent::AdvisorConsulted {
                vendor_tool_use_id: "srvtoolu_2".into(),
                outcome: AdvisorOutcome::Redacted,
                text: None,
                error_code: None,
                stop_reason: Some("max_tokens".into()),
                parent_tool_use_id: None,
            },
            NativeEvent::AdvisorConsulted {
                vendor_tool_use_id: "srvtoolu_3".into(),
                outcome: AdvisorOutcome::Error,
                text: None,
                error_code: Some("max_uses_exceeded".into()),
                stop_reason: None,
                parent_tool_use_id: None,
            },
        ]
    );
    let wire = serde_json::to_string(&events).unwrap();
    assert!(!wire.contains("OPAQUE-BLOB"), "{wire}");
}

#[test]
fn malformed_advisor_blocks_are_never_a_violation() {
    let mut adapter = ClaudeStreamAdapter::new();
    let no_id = r#"{"type":"advisor_tool_result","content":{"type":"advisor_result","text":"x"}}"#;
    let no_content = r#"{"type":"advisor_tool_result","tool_use_id":"srvtoolu_4"}"#;
    let future = r#"{"type":"advisor_tool_result","tool_use_id":"srvtoolu_5","content":{"type":"advisor_hologram"}}"#;
    let call_without_id = r#"{"type":"server_tool_use","name":"advisor"}"#;
    let text = r#"{"type":"text","text":"Still here."}"#;
    let events = push(
        &mut adapter,
        &assistant(&[call_without_id, no_id, no_content, future, text], None),
    );
    let outcomes: Vec<(String, AdvisorOutcome)> = events
        .iter()
        .filter_map(|e| match e {
            NativeEvent::AdvisorConsulted {
                vendor_tool_use_id,
                outcome,
                ..
            } => Some((vendor_tool_use_id.clone(), *outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![
            ("srvtoolu_4".to_owned(), AdvisorOutcome::Unknown),
            ("srvtoolu_5".to_owned(), AdvisorOutcome::Unknown),
        ]
    );
    assert_eq!(
        events.last(),
        Some(&NativeEvent::MessageCompleted {
            text: "Still here.".into()
        })
    );
    assert_eq!(
        adapter.ignored_frames().get("block:advisor_tool_result"),
        Some(&1)
    );
}

#[test]
fn other_server_tools_stay_counted_as_ignored() {
    let mut adapter = ClaudeStreamAdapter::new();
    let search = r#"{"type":"server_tool_use","id":"srvtoolu_9","name":"web_search","input":{}}"#;
    assert!(push(&mut adapter, &assistant(&[search], None)).is_empty());
    assert_eq!(
        adapter.ignored_frames().get("block:server_tool_use"),
        Some(&1)
    );
}

#[test]
fn child_scoped_consult_keeps_its_parent() {
    let mut adapter = ClaudeStreamAdapter::new();
    let events = push(
        &mut adapter,
        &assistant(&[CALL, ADVICE], Some("toolu_task")),
    );
    assert_eq!(events, vec![advice_event(Some("toolu_task"))]);
}

#[test]
fn long_advice_is_clipped_with_a_marker() {
    let mut adapter = ClaudeStreamAdapter::new();
    let long = "a".repeat(MAX_TOOL_RESULT_BYTES + 10);
    let block = json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_1",
        "content": {"type": "advisor_result", "text": long, "stop_reason": null}})
    .to_string();
    let events = push(&mut adapter, &assistant(&[&block], None));
    let Some(NativeEvent::AdvisorConsulted {
        text: Some(text),
        stop_reason,
        ..
    }) = events.first()
    else {
        panic!("expected a consult: {events:?}");
    };
    assert!(text.ends_with(TOOL_RESULT_TRUNCATION_MARKER));
    assert_eq!(
        text.len(),
        MAX_TOOL_RESULT_BYTES + TOOL_RESULT_TRUNCATION_MARKER.len()
    );
    assert_eq!(*stop_reason, None);
}

fn consult_fields(content: Value) -> (Option<String>, Option<String>) {
    let mut adapter = ClaudeStreamAdapter::new();
    let block = json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_1",
        "content": content})
    .to_string();
    let events = push(&mut adapter, &assistant(&[&block], None));
    let Some(NativeEvent::AdvisorConsulted {
        error_code,
        stop_reason,
        ..
    }) = events.first()
    else {
        panic!("expected a consult: {events:?}");
    };
    (error_code.clone(), stop_reason.clone())
}

fn error_content(code: &str) -> Value {
    json!({"type": "advisor_tool_result_error", "error_code": code})
}

#[test]
fn valid_error_code_passes_through() {
    let (code, _) = consult_fields(error_content("too_many_requests"));
    assert_eq!(code.as_deref(), Some("too_many_requests"));
    let max = "a".repeat(64);
    let (code, _) = consult_fields(error_content(&max));
    assert_eq!(code.as_deref(), Some(max.as_str()));
}

#[test]
fn invalid_error_codes_become_unavailable() {
    let too_long = "a".repeat(65);
    for bad in [
        "",
        too_long.as_str(),
        "Overloaded",
        "has space",
        "<b>x</b>",
        "kebab-case",
        "caf\u{e9}",
        "\u{202e}rtl",
        "line\nbreak",
    ] {
        let (code, _) = consult_fields(error_content(bad));
        assert_eq!(code.as_deref(), Some("unavailable"), "input {bad:?}");
    }
    let (code, _) = consult_fields(json!({"type": "advisor_tool_result_error"}));
    assert_eq!(code.as_deref(), Some("unavailable"));
}

#[test]
fn invalid_stop_reasons_are_dropped() {
    let too_long = "a".repeat(65);
    for bad in [
        "",
        too_long.as_str(),
        "End_Turn",
        "end turn",
        "\u{e9}nd",
        "a\u{0}b",
    ] {
        let (_, stop) =
            consult_fields(json!({"type": "advisor_result", "text": "x", "stop_reason": bad}));
        assert_eq!(stop, None, "input {bad:?}");
    }
    let (_, stop) = consult_fields(
        json!({"type": "advisor_redacted_result", "encrypted_content": "o", "stop_reason": "max_tokens"}),
    );
    assert_eq!(stop.as_deref(), Some("max_tokens"));
}

fn result_with_usage(usage: Value) -> String {
    json!({"type": "result", "subtype": "success", "is_error": false, "result": "Done.",
        "session_id": "sess-1", "usage": usage})
    .to_string()
}

fn usage_of(events: &[NativeEvent]) -> &agentkit_native::NativeUsage {
    events
        .iter()
        .find_map(|e| match e {
            NativeEvent::Usage(usage) => Some(usage),
            _ => None,
        })
        .expect("a result frame reports usage")
}

#[test]
fn advisor_iterations_are_reported_apart_from_executor_usage() {
    let advisor = |input: u64, model: &str| {
        json!({"type": "advisor_message", "model": model, "input_tokens": input,
            "output_tokens": 40, "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 100, "cache_creation": null})
    };
    let usage = json!({"input_tokens": 11, "output_tokens": 5, "iterations": [
        {"type": "message", "model": "claude-sonnet-4-5", "input_tokens": 11,
         "output_tokens": 5, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
        advisor(900, "fable"),
        advisor(1200, "fable"),
    ]});
    let mut adapter = ClaudeStreamAdapter::new();
    let events = push(&mut adapter, &result_with_usage(usage));
    let reported = usage_of(&events);
    let per_turn = reported.per_turn.as_ref().unwrap();
    assert_eq!(
        per_turn.input_tokens,
        Some(11),
        "executor counters unchanged"
    );
    assert_eq!(per_turn.output_tokens, Some(5));
    let advisor_usage = reported.advisor.as_ref().expect("advisor usage");
    assert_eq!(advisor_usage.iterations, 2);
    assert_eq!(advisor_usage.model.as_deref(), Some("fable"));
    assert_eq!(advisor_usage.tokens.input_tokens, Some(2100));
    assert_eq!(advisor_usage.tokens.output_tokens, Some(80));
    assert_eq!(advisor_usage.tokens.cache_read_tokens, Some(0));
    assert_eq!(advisor_usage.tokens.cache_write_tokens, Some(200));
}

#[test]
fn partial_advisor_counters_stay_unknown() {
    let usage = json!({"input_tokens": 1, "output_tokens": 1, "iterations": [
        {"type": "advisor_message", "model": "fable", "input_tokens": 5},
        {"type": "advisor_message", "model": "opus", "input_tokens": 6, "output_tokens": 2},
    ]});
    let mut adapter = ClaudeStreamAdapter::new();
    let events = push(&mut adapter, &result_with_usage(usage));
    let advisor_usage = usage_of(&events).advisor.as_ref().unwrap();
    assert_eq!(advisor_usage.model, None, "models disagree");
    assert_eq!(advisor_usage.tokens.input_tokens, Some(11));
    assert_eq!(advisor_usage.tokens.output_tokens, None);
}

#[test]
fn text_only_usage_has_no_advisor_entry() {
    for usage in [
        json!({"input_tokens": 1, "output_tokens": 1}),
        json!({"input_tokens": 1, "output_tokens": 1, "iterations": []}),
        json!({"input_tokens": 1, "output_tokens": 1, "iterations": null}),
    ] {
        let mut adapter = ClaudeStreamAdapter::new();
        let events = push(&mut adapter, &result_with_usage(usage.clone()));
        assert_eq!(usage_of(&events).advisor, None, "{usage}");
    }
    let mut adapter = ClaudeStreamAdapter::new();
    let events = push(&mut adapter, RESULT_OK);
    assert_eq!(usage_of(&events).advisor, None);
}
