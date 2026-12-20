//! Root reasoning from `thinking_delta` stream events and complete
//! `thinking` blocks (`showThinkingSummaries`). The scripted fixtures in
//! `tests/fixtures/scripted` follow the live frame order (see the README
//! there): deltas first, then the complete block of the same message.

use agentkit_native::{NativeEvent, StreamFrameAdapter};
use serde_json::{Value, json};

use super::ClaudeStreamAdapter;

const SUMMARIES_ON: &str =
    include_str!("../../tests/fixtures/scripted/thinking_summaries_on.ndjson");
const SUMMARIES_OFF: &str =
    include_str!("../../tests/fixtures/scripted/thinking_summaries_off.ndjson");
const LIVE_DEFAULT: &str =
    include_str!("../../tests/fixtures/live-2.1.322/plain_thinking_default_model.ndjson");

fn replay(lines: &str) -> (ClaudeStreamAdapter, Vec<NativeEvent>) {
    let mut adapter = ClaudeStreamAdapter::new();
    let mut events = Vec::new();
    for (n, line) in lines.lines().enumerate() {
        match adapter.push_line(line.as_bytes()) {
            Ok(mut evs) => events.append(&mut evs),
            Err(v) => panic!("line {}: protocol violation {v:?}", n + 1),
        }
    }
    (adapter, events)
}

fn reasoning(events: &[NativeEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            NativeEvent::ReasoningDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn push(adapter: &mut ClaudeStreamAdapter, line: &str) -> Vec<NativeEvent> {
    adapter.push_line(line.as_bytes()).expect("frame accepted")
}

fn stream(event: Value) -> String {
    json!({"type": "stream_event", "event": event, "session_id": "s", "parent_tool_use_id": null})
        .to_string()
}

fn start(id: &str) -> String {
    stream(json!({"type": "message_start", "message": {"id": id, "content": []}}))
}

fn open_thinking(index: u64) -> String {
    stream(json!({"type": "content_block_start", "index": index,
        "content_block": {"type": "thinking", "thinking": "", "signature": ""}}))
}

fn delta(index: u64, text: &str) -> String {
    stream(json!({"type": "content_block_delta", "index": index,
        "delta": {"type": "thinking_delta", "thinking": text}}))
}

fn complete(id: &str, text: &str) -> String {
    json!({"type": "assistant", "message": {"id": id, "content": [
        {"type": "thinking", "thinking": text, "signature": "sig"}]},
        "session_id": "s", "parent_tool_use_id": null})
    .to_string()
}

#[test]
fn summaries_on_stream_deltas_then_only_the_missing_remainder() {
    let (adapter, events) = replay(SUMMARIES_ON);
    assert_eq!(
        reasoning(&events),
        vec![
            // msg_t1: the deltas carry the whole block; the complete block adds nothing.
            "Counting the sheep:",
            " all but 9 run away,",
            " so 9 remain.",
            // msg_t2: one delta, then the complete block's remainder.
            "Buying twice that:",
            " 9 + 18 = 27.",
        ],
        "no reasoning is emitted twice and the child stream adds none"
    );
    assert_eq!(
        reasoning(&events).concat(),
        "Counting the sheep: all but 9 run away, so 9 remain.Buying twice that: 9 + 18 = 27."
    );
    assert_eq!(
        adapter.partial_text().as_deref(),
        Some("The farmer has 27 sheep."),
        "reasoning never reaches the visible text"
    );
    assert!(adapter.saw_root_result());
    assert!(adapter.ignored_frames().get("thinking:diverged").is_none());
}

#[test]
fn summaries_off_empty_thinking_is_never_an_event() {
    for (name, lines) in [("scripted", SUMMARIES_OFF), ("live 2.1.322", LIVE_DEFAULT)] {
        let (adapter, events) = replay(lines);
        assert!(reasoning(&events).is_empty(), "{name}: {events:?}");
        assert!(adapter.saw_root_result(), "{name}");
        assert!(adapter.partial_text().is_some(), "{name}");
    }
}

#[test]
fn child_stream_reasoning_is_ignored() {
    let mut adapter = ClaudeStreamAdapter::new();
    let child_delta = json!({"type": "stream_event", "event": {"type": "content_block_delta",
        "index": 0, "delta": {"type": "thinking_delta", "thinking": "child"}},
        "session_id": "s", "parent_tool_use_id": "toolu_1"})
    .to_string();
    let child_block = json!({"type": "assistant", "message": {"id": "msg_c", "content": [
        {"type": "thinking", "thinking": "child", "signature": "sig"}]},
        "session_id": "s", "parent_tool_use_id": "toolu_1"})
    .to_string();
    assert!(push(&mut adapter, &child_delta).is_empty());
    assert!(push(&mut adapter, &child_block).is_empty());
    // A root block of the same text afterwards is not mistaken for streamed.
    assert_eq!(
        reasoning(&push(&mut adapter, &complete("msg_r", "child"))),
        vec!["child"]
    );
}

#[test]
fn signature_delta_is_ignored() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    push(&mut adapter, &open_thinking(0));
    let signature = stream(json!({"type": "content_block_delta", "index": 0,
        "delta": {"type": "signature_delta", "signature": "c2ln"}}));
    assert!(push(&mut adapter, &signature).is_empty());
    assert!(adapter.ignored_frames().is_empty());
    // The signature contributed no streamed text: the block arrives whole.
    assert_eq!(
        reasoning(&push(&mut adapter, &complete("msg_1", "whole"))),
        vec!["whole"]
    );
}

#[test]
fn complete_block_without_deltas_is_emitted_whole() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    assert_eq!(
        reasoning(&push(&mut adapter, &complete("msg_1", "all of it"))),
        vec!["all of it"]
    );
}

#[test]
fn diverged_complete_block_is_not_emitted_again() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    push(&mut adapter, &open_thinking(0));
    assert_eq!(
        reasoning(&push(&mut adapter, &delta(0, "draft"))),
        vec!["draft"]
    );
    assert!(reasoning(&push(&mut adapter, &complete("msg_1", "rewritten"))).is_empty());
    assert_eq!(adapter.ignored_frames().get("thinking:diverged"), Some(&1));
}

#[test]
fn two_thinking_blocks_of_one_message_are_claimed_in_order() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    push(&mut adapter, &open_thinking(0));
    push(&mut adapter, &delta(0, "first"));
    assert!(reasoning(&push(&mut adapter, &complete("msg_1", "first"))).is_empty());
    push(&mut adapter, &open_thinking(2));
    push(&mut adapter, &delta(2, "second"));
    assert_eq!(
        reasoning(&push(&mut adapter, &complete("msg_1", "second, done"))),
        vec![", done"]
    );
}

#[test]
fn a_new_message_drops_unclaimed_streamed_blocks() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    push(&mut adapter, &open_thinking(0));
    push(&mut adapter, &delta(0, "abandoned"));
    push(&mut adapter, &start("msg_2"));
    // msg_1's streamed text does not swallow msg_2's block.
    assert_eq!(
        reasoning(&push(&mut adapter, &complete("msg_2", "abandoned too"))),
        vec!["abandoned too"]
    );
}

#[test]
fn delta_without_block_start_still_streams_and_dedupes() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    assert_eq!(reasoning(&push(&mut adapter, &delta(0, "a"))), vec!["a"]);
    assert_eq!(reasoning(&push(&mut adapter, &delta(0, "b"))), vec!["b"]);
    assert!(reasoning(&push(&mut adapter, &complete("msg_1", "ab"))).is_empty());
}

#[test]
fn malformed_thinking_delta_is_counted_not_fatal() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    let bad = stream(json!({"type": "content_block_delta", "index": 0,
        "delta": {"type": "thinking_delta", "thinking": 7}}));
    assert!(push(&mut adapter, &bad).is_empty());
    assert_eq!(
        adapter.ignored_frames().get("delta:thinking_delta"),
        Some(&1)
    );
}

/// A complete block whose `assistant` frame carries no message id.
fn complete_without_id(text: &str) -> String {
    json!({"type": "assistant", "message": {"content": [
        {"type": "thinking", "thinking": text, "signature": "sig"}]},
        "session_id": "s", "parent_tool_use_id": null})
    .to_string()
}

fn api_retry() -> String {
    json!({"type": "system", "subtype": "api_retry", "attempt": 1, "max_retries": 10,
        "error": "overloaded", "session_id": "s"})
    .to_string()
}

#[test]
fn a_complete_block_of_another_message_does_not_claim_streamed_text() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    push(&mut adapter, &open_thinking(0));
    push(&mut adapter, &delta(0, "mine"));
    // Both ids known and different: emitted whole, nothing claimed.
    assert_eq!(
        reasoning(&push(&mut adapter, &complete("msg_other", "mine too"))),
        vec!["mine too"]
    );
    // The streamed block still belongs to its own complete block.
    assert!(reasoning(&push(&mut adapter, &complete("msg_1", "mine"))).is_empty());
    assert!(adapter.ignored_frames().get("thinking:diverged").is_none());
}

#[test]
fn complete_block_without_id_claims_only_a_streamed_prefix() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    push(&mut adapter, &open_thinking(0));
    push(&mut adapter, &delta(0, "draft"));
    // Identity unproven and the text is not a continuation: emitted whole,
    // never dropped as diverged, and the streamed block stays unclaimed.
    assert_eq!(
        reasoning(&push(&mut adapter, &complete_without_id("other"))),
        vec!["other"]
    );
    assert!(adapter.ignored_frames().get("thinking:diverged").is_none());
    // A continuation of the streamed text claims it: only the rest is new.
    assert_eq!(
        reasoning(&push(&mut adapter, &complete_without_id("draft, done"))),
        vec![", done"]
    );
}

#[test]
fn streamed_block_without_id_is_claimed_only_by_a_continuation() {
    let mut adapter = ClaudeStreamAdapter::new();
    // No `message_start` id yet: the streamed block has no message id.
    assert_eq!(
        reasoning(&push(&mut adapter, &delta(0, "early"))),
        vec!["early"]
    );
    assert_eq!(
        reasoning(&push(&mut adapter, &complete("msg_1", "unrelated"))),
        vec!["unrelated"]
    );
    assert_eq!(
        reasoning(&push(&mut adapter, &complete("msg_1", "early and late"))),
        vec![" and late"]
    );
    assert!(adapter.ignored_frames().get("thinking:diverged").is_none());
}

#[test]
fn blocks_without_any_id_still_match_each_other() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &delta(0, "streamed"));
    assert!(reasoning(&push(&mut adapter, &complete_without_id("streamed"))).is_empty());
    push(&mut adapter, &delta(1, "draft"));
    assert!(reasoning(&push(&mut adapter, &complete_without_id("rewritten"))).is_empty());
    assert_eq!(adapter.ignored_frames().get("thinking:diverged"), Some(&1));
}

#[test]
fn a_delta_finds_its_block_by_index_after_another_block_opened() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    push(&mut adapter, &open_thinking(0));
    push(&mut adapter, &delta(0, "a"));
    push(&mut adapter, &open_thinking(2));
    // Index 0 again: it extends block 0, not a new block behind block 2.
    assert_eq!(reasoning(&push(&mut adapter, &delta(0, "b"))), vec!["b"]);
    assert_eq!(reasoning(&push(&mut adapter, &delta(2, "x"))), vec!["x"]);
    assert!(reasoning(&push(&mut adapter, &complete("msg_1", "ab"))).is_empty());
    assert!(reasoning(&push(&mut adapter, &complete("msg_1", "x"))).is_empty());
    assert!(adapter.ignored_frames().get("thinking:diverged").is_none());
}

#[test]
fn api_retry_abandons_the_failed_attempts_deltas() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    push(&mut adapter, &open_thinking(0));
    push(&mut adapter, &delta(0, "failed attempt"));
    push(&mut adapter, &api_retry());
    // The retried attempt's block, with no `message_start` in between, is
    // not deduplicated against the failed attempt's deltas.
    assert_eq!(
        reasoning(&push(&mut adapter, &complete("msg_1", "retried"))),
        vec!["retried"]
    );
    assert!(adapter.ignored_frames().get("thinking:diverged").is_none());
}

#[test]
fn api_retry_then_new_deltas_are_emitted_once() {
    let mut adapter = ClaudeStreamAdapter::new();
    push(&mut adapter, &start("msg_1"));
    push(&mut adapter, &open_thinking(0));
    push(&mut adapter, &delta(0, "lost"));
    push(&mut adapter, &api_retry());
    push(&mut adapter, &open_thinking(0));
    assert_eq!(
        reasoning(&push(&mut adapter, &delta(0, "kept"))),
        vec!["kept"]
    );
    assert!(reasoning(&push(&mut adapter, &complete("msg_1", "kept"))).is_empty());
    assert!(adapter.ignored_frames().get("thinking:diverged").is_none());
}
