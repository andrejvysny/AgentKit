//! Replays a sanitized capture of the real Claude Code CLI 2.1.353 with
//! `"showThinkingSummaries": true` in the pinned `--settings` file
//! (2026-12-20): one `-p` turn on the default model with `--effort max`,
//! the `PlainChat` isolation flags and pinned environment, and
//! `--max-turns 1`. Session ids and uuids are replaced with distinct
//! placeholders; paths, the usage-scope key, thinking signatures and
//! `credential_expires_at` are redacted; frames are otherwise verbatim.
//!
//! What the capture shows: one thinking block streamed as `thinking_delta`s
//! whose concatenation equals the complete block's text exactly, then a
//! `signature_delta`, the complete `assistant` thinking block, and only
//! then `content_block_stop`. Message ids are on `message_start` and the
//! `assistant` frame.

use agentkit_claude::ClaudeStreamAdapter;
use agentkit_native::{NativeEvent, StreamFrameAdapter};
use serde_json::Value;

const CAPTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/live-2.1.353/thinking_summaries_on.ndjson"
);

fn frames() -> Vec<Value> {
    let raw = std::fs::read_to_string(CAPTURE).unwrap_or_else(|e| panic!("{CAPTURE}: {e}"));
    raw.lines()
        .map(|line| serde_json::from_str(line).expect("capture line is JSON"))
        .collect()
}

/// The complete root thinking blocks, as the capture itself carries them.
fn complete_thinking(frames: &[Value]) -> Vec<String> {
    frames
        .iter()
        .filter(|f| f["type"] == "assistant" && f["parent_tool_use_id"].is_null())
        .flat_map(|f| {
            f["message"]["content"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|block| block["type"] == "thinking")
        .map(|block| {
            block["thinking"]
                .as_str()
                .expect("thinking text")
                .to_owned()
        })
        .collect()
}

fn non_empty_thinking_deltas(frames: &[Value]) -> usize {
    frames
        .iter()
        .filter(|f| f["event"]["delta"]["type"] == "thinking_delta")
        .filter(|f| f["event"]["delta"]["thinking"].as_str() != Some(""))
        .count()
}

#[test]
fn streamed_reasoning_equals_the_final_thinking_block_exactly_once() {
    let frames = frames();
    let raw = std::fs::read_to_string(CAPTURE).unwrap();
    let mut adapter = ClaudeStreamAdapter::new();
    let mut events = Vec::new();
    for (n, line) in raw.lines().enumerate() {
        match adapter.push_line(line.as_bytes()) {
            Ok(mut evs) => events.append(&mut evs),
            Err(v) => panic!("line {}: protocol violation {v:?}", n + 1),
        }
    }
    let reasoning: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            NativeEvent::ReasoningDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();

    let thinking = complete_thinking(&frames);
    assert_eq!(thinking.len(), 1, "the capture has one thinking block");
    assert!(!thinking[0].is_empty(), "the model thought");
    assert_eq!(
        reasoning.concat(),
        thinking[0],
        "the reader sees the final thinking text exactly once"
    );
    // Every reasoning event is one streamed delta: the complete block added
    // nothing, so nothing was emitted twice.
    assert_eq!(reasoning.len(), non_empty_thinking_deltas(&frames));
    assert!(
        adapter.ignored_frames().get("thinking:diverged").is_none(),
        "{:?}",
        adapter.ignored_frames()
    );
    assert!(
        adapter
            .ignored_frames()
            .get("delta:thinking_delta")
            .is_none()
    );
    assert_eq!(adapter.partial_text().as_deref(), Some("357"));
    assert!(adapter.saw_root_result());
}
