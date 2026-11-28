use super::reads::{MAX_LIVE_READS, ReadIndex};
use super::*;
use agentkit_core::ToolCall;
use agentkit_store::MessageRecord;

fn plain(id: &str, role: &str, text: &str) -> Entry {
    (ChatMessage::text(role, text), Some(id.into()))
}

fn call(id: &str, name: &str) -> Entry {
    let mut message = ChatMessage::text("assistant", "");
    message.tool_calls.push(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments_json: "{}".into(),
    });
    (message, Some(format!("a-{id}")))
}

fn result(id: &str, bytes: usize) -> Entry {
    let mut message = ChatMessage::text("tool", &"x".repeat(bytes));
    message.tool_call_id = Some(id.into());
    (message, Some(format!("t-{id}")))
}

/// `turns` turns of user, call, 4000-byte result (about 1000 tokens), answer.
/// Turn `t` holds its user at `4t` and its result at `4t + 2`.
fn session(turns: usize, tool: impl Fn(usize) -> &'static str) -> Vec<Entry> {
    let mut entries = vec![];
    for turn in 0..turns {
        let id = format!("c{turn}");
        entries.push(plain(&format!("u{turn}"), "user", &format!("q{turn}")));
        entries.push(call(&id, tool(turn)));
        entries.push(result(&id, 4000));
        entries.push(plain(&format!("d{turn}"), "assistant", "done"));
    }
    entries
}

fn indexes(found: &[Candidate]) -> Vec<usize> {
    found.iter().map(|candidate| candidate.index).collect()
}

fn reach(with_store: bool, reasoning_sent: bool) -> Reach<'static> {
    Reach {
        with_store,
        reasoning_sent,
        placeable: None,
    }
}

#[test]
fn in_pass_a_batch_picks_only_what_the_overlay_can_place() {
    let mut entries = session(7, |_| "read_file");
    entries[0].0.content = json!([{"type":"text","text":"q0"},
        {"type":"image","source":{"kind":"ref","ref":"att-1"}}]);
    let settings = MaskSettings {
        keep_recent_turns: 1,
        ..MaskSettings::default()
    };
    let before = entries_tokens(&entries);
    let open = plan(&entries, before, 0, &settings, 7000, reach(true, false));
    assert_eq!(indexes(&open.picks)[..2], [0, 2], "the image, then c0");
    // The first result's request bytes differ from the store's, and the
    // image is listed but never placed: neither is picked.
    let placeable: HashSet<String> = ["u0", "t-c1", "t-c2", "t-c3", "t-c4", "t-c5"]
        .map(str::to_owned)
        .into();
    let in_pass = Reach {
        placeable: Some(&placeable),
        ..reach(true, false)
    };
    let planned = plan(&entries, before, 0, &settings, 7000, in_pass);
    assert!(!planned.compact);
    assert_eq!(indexes(&planned.picks), vec![6, 10, 14, 18, 22]);
}

#[test]
fn defaults_are_the_spec_and_a_profile_overrides_them() {
    let defaults = MaskSettings::resolve(None);
    assert_eq!(
        (
            defaults.trigger_ratio,
            defaults.target_ratio,
            defaults.min_gain_ratio,
            defaults.keep_recent_turns,
            defaults.image_max_age_turns
        ),
        (0.80, 0.50, 0.20, 3, 6)
    );
    assert!(defaults.enabled);
    let custom = MaskSettings::resolve(Some(&json!({"triggerRatio":0.9,"keepRecentTurns":5})));
    assert_eq!((custom.trigger_ratio, custom.keep_recent_turns), (0.9, 5));
    // Thresholds are validated once, by the descriptor grammar; here they
    // are taken as given.
    let off = MaskSettings::resolve(Some(&json!({"enabled":false})));
    assert!(!off.enabled);
}

#[test]
fn recent_turns_and_excluded_tools_are_never_candidates() {
    let entries = session(6, |turn| match turn {
        0 => "edit_file",
        1 => "memory_search",
        _ => "read_file",
    });
    let found = candidates(&entries, 0, &MaskSettings::default(), true);
    // Turns 3, 4 and 5 are the last three; 0 and 1 are excluded tools.
    assert_eq!(indexes(&found), vec![10]);
    assert!(candidates(&entries, 0, &MaskSettings::default(), false).is_empty());
    // Nothing at or before a summary's first kept message may change.
    assert!(candidates(&entries, 11, &MaskSettings::default(), true).is_empty());
}

fn deferred(id: &str, inner: &str) -> Entry {
    let mut entry = call(id, "tool_call");
    entry.0.tool_calls[0].arguments_json = json!({"name":inner,"arguments":{}}).to_string();
    entry
}

fn turn_of(id: &str, call: Entry) -> Vec<Entry> {
    vec![
        plain(&format!("u-{id}"), "user", "q"),
        call,
        result(id, 4000),
        plain(&format!("d-{id}"), "assistant", "done"),
    ]
}

#[test]
fn a_deferred_call_is_excluded_by_the_tool_it_runs() {
    let mut entries = vec![];
    entries.extend(turn_of("a", deferred("a", "edit_file")));
    entries.extend(turn_of("b", deferred("b", "memory_save")));
    entries.extend(turn_of("c", deferred("c", "read_file")));
    entries.extend(turn_of("d", deferred("d", "toolset_load")));
    entries.extend(turn_of("e", call("e", "toolset_load")));
    for recent in ["r1", "r2", "r3"] {
        entries.extend(turn_of(recent, call(recent, "read_file")));
    }
    let found = candidates(&entries, 0, &MaskSettings::default(), true);
    // Only the deferred read_file result (turn c, index 10) is a candidate:
    // the others are edit_file, memory_*, and toolset_load, deferred or not.
    assert_eq!(indexes(&found), vec![10]);
    assert_eq!(
        found[0].kind,
        Kind::Tool {
            call_id: "c".into(),
            name: "read_file".into()
        }
    );
}

#[test]
fn a_batch_masks_oldest_first_until_the_target() {
    let entries = session(6, |_| "read_file");
    let settings = MaskSettings {
        keep_recent_turns: 1,
        ..MaskSettings::default()
    };
    // B = 7000: E is about 6030, target 3500, so three results (about 2930
    // tokens) bring it low enough and the fourth is left alone.
    let planned = plan(
        &entries,
        entries_tokens(&entries),
        0,
        &settings,
        7000,
        reach(true, false),
    );
    assert!(!planned.compact);
    assert_eq!(indexes(&planned.picks), vec![2, 6, 10]);
}

#[test]
fn too_little_to_free_signals_compaction_instead() {
    let entries = session(6, |_| "read_file");
    // The three maskable results free about 2930 tokens, under 0.20 of 20000.
    let planned = plan(
        &entries,
        entries_tokens(&entries),
        0,
        &MaskSettings::default(),
        20_000,
        reach(true, false),
    );
    assert!(planned.compact);
    assert!(planned.picks.is_empty());
    // Without an output store no result may be masked at all.
    let planned = plan(
        &entries,
        entries_tokens(&entries),
        0,
        &MaskSettings::default(),
        7000,
        reach(false, false),
    );
    assert!(planned.compact);
}

/// One user turn of `rounds` read_file call/result pairs, the way an
/// autonomous run looks: pair `n` holds its call at `2n + 1`, its result at
/// `2n + 2`, and the last pair is the open batch.
fn long_turn(rounds: usize, tool: impl Fn(usize) -> &'static str) -> Vec<Entry> {
    let mut entries = vec![plain("u0", "user", "fix the build")];
    for round in 0..rounds {
        let id = format!("c{round}");
        entries.push(call(&id, tool(round)));
        entries.push(result(&id, 4000));
    }
    entries
}

fn every_call_has_a_result(entries: &[Entry]) -> bool {
    entries
        .iter()
        .flat_map(|(message, _)| message.tool_calls.iter())
        .all(|call| {
            entries.iter().any(|(message, _)| {
                message.role == "tool" && message.tool_call_id.as_deref() == Some(&call.id)
            })
        })
}

#[test]
fn one_long_turn_masks_its_oldest_results_and_keeps_the_tail() {
    // 30 pairs of about 1000 tokens: E is about 30_100, over the trigger of
    // 0.80 * 36_000. The tail of 5000 tokens holds the last five pairs
    // (from index 51).
    let entries = long_turn(30, |_| "read_file");
    let settings = MaskSettings::resolve(Some(&json!({"keepRecentTokens": 5000})));
    let budget = 36_000;
    let before = entries_tokens(&entries);
    assert!(before > scaled(budget, settings.trigger_ratio));
    let planned = plan(&entries, before, 0, &settings, budget, reach(true, false));
    assert!(!planned.compact);
    let found = indexes(&candidates(&entries, 0, &settings, true));
    assert_eq!(found.last(), Some(&50));
    let picked = indexes(&planned.picks);
    // Oldest first, as many as it takes to reach the target and no more: the
    // target is 18_000, and each mask frees about 980 tokens.
    assert_eq!(picked, (0..13).map(|n| 2 * n + 2).collect::<Vec<_>>());
    let mut masked = entries.clone();
    assert!(apply_one(&mut masked, &record_for(&entries, &picked)));
    assert!(entries_tokens(&masked) <= scaled(budget, settings.target_ratio));
    assert!(every_call_has_a_result(&masked));
    // The recent tail, and the last batch in it, reach the model whole.
    for index in (50..masked.len()).filter(|index| masked[*index].0.role == "tool") {
        assert!(!is_masked(&masked[index].0.content), "{index}");
    }
}

#[test]
fn the_token_tail_defaults_to_20000_and_a_profile_overrides_it() {
    assert_eq!(MaskSettings::default().keep_recent_tokens, 20_000);
    let custom = MaskSettings::resolve(Some(&json!({"keepRecentTokens": 0})));
    assert_eq!(custom.keep_recent_tokens, 0);
}

#[test]
fn an_excluded_tool_inside_the_turn_is_never_masked() {
    let entries = long_turn(
        30,
        |round| if round == 0 { "edit_file" } else { "read_file" },
    );
    let settings = MaskSettings {
        keep_recent_tokens: 5000,
        ..MaskSettings::default()
    };
    let found = indexes(&candidates(&entries, 0, &settings, true));
    assert!(!found.contains(&2));
    assert_eq!(found.first(), Some(&4));
}

#[test]
fn a_zero_tail_still_keeps_the_last_batch_whole() {
    let mut entries = long_turn(3, |_| "read_file");
    // The last assistant message runs two calls at once.
    let (mut last, _) = call("c3", "read_file");
    last.tool_calls.extend(call("c4", "read_file").0.tool_calls);
    entries.push((last, Some("a-last".into())));
    entries.push(result("c3", 4000));
    entries.push(result("c4", 4000));
    let settings = MaskSettings {
        keep_recent_tokens: 0,
        ..MaskSettings::default()
    };
    assert_eq!(
        indexes(&candidates(&entries, 0, &settings, true)),
        vec![2, 4, 6]
    );
}

#[test]
fn the_newest_batch_stays_whole_when_later_turns_pass_it() {
    // One kept turn, and a steer after the last call: the turn rule alone
    // would set the boundary past the batch the model has not answered yet.
    let mut entries = long_turn(4, |_| "read_file");
    entries[7] = reasoned(entries[7].clone(), 400, false);
    entries.push(plain("s1", "user", "also check the tests"));
    let settings = MaskSettings {
        keep_recent_turns: 1,
        keep_recent_tokens: 0,
        ..MaskSettings::default()
    };
    assert_eq!(tool_boundary(&entries, &settings), 9);
    assert_eq!(
        indexes(&candidates(&entries, 0, &settings, true)),
        vec![2, 4, 6]
    );
    assert!(reasoning_candidates(&entries, 0, &settings).is_empty());
}

#[test]
fn several_short_turns_mask_exactly_as_the_turn_rule_alone() {
    let entries = session(6, |_| "read_file");
    let turn_rule_only = MaskSettings {
        keep_recent_turns: 1,
        keep_recent_tokens: u64::MAX,
        ..MaskSettings::default()
    };
    let before = entries_tokens(&entries);
    let expected = plan(
        &entries,
        before,
        0,
        &turn_rule_only,
        7000,
        reach(true, false),
    );
    // The default tail, and one that reaches into the fourth newest turn, both
    // start before the kept turn: the turn rule alone decides.
    for tokens in [20_000, 3500] {
        let settings = MaskSettings {
            keep_recent_tokens: tokens,
            ..turn_rule_only
        };
        assert_eq!(
            plan(&entries, before, 0, &settings, 7000, reach(true, false)),
            expected
        );
    }
    assert_eq!(indexes(&expected.picks), vec![2, 6, 10]);
}

fn hash(entries: &[Entry], covered: &[usize]) -> String {
    source_hash(entries, covered, &mut Hashes::new()).unwrap()
}

fn apply_one(entries: &mut [Entry], record: &Value) -> bool {
    let positions = index_of(entries);
    apply_record(entries, record, &positions, &mut Hashes::new())
}

fn apply_all(entries: &mut [Entry], records: &[Value]) -> Vec<String> {
    let positions = index_of(entries);
    apply_records(entries, records, &positions, &mut Hashes::new())
}

fn record_for(entries: &[Entry], covered: &[usize]) -> Value {
    let masks: Vec<Value> = covered
        .iter()
        .map(|&index| {
            let (message, id) = &entries[index];
            json!({"messageId":id,"callId":message.tool_call_id,"handle":"out_0123456789abcdef0123456789abcdef","bytes":4000})
        })
        .collect();
    json!({"maskId":"m1","sessionId":"s","coveredCallIds":["c0","c1"],"masks":masks,"images":[],
        "sourceHash":hash(entries, covered),"tokensBefore":1,"tokensAfter":1,"createdAt":"2026-11-15T00:00:00.000Z"})
}

#[test]
fn a_record_masks_the_body_and_keeps_the_tool_pairing() {
    let mut entries = session(2, |_| "read_file");
    let record = record_for(&entries, &[2, 6]);
    assert!(apply_one(&mut entries, &record));
    for index in [2, 6] {
        assert_eq!(
            entries[index].0.content,
            json!(
                "[result masked to save context · 4000 bytes · handle out_0123456789abcdef0123456789abcdef]"
            )
        );
        assert_eq!(entries[index].0.role, "tool");
        assert!(entries[index].0.tool_call_id.is_some());
    }
    // Idempotent over its own output is not required; a second pass over the
    // masked history must simply not apply (the source no longer matches).
    assert!(!apply_one(&mut entries, &record));
}

#[test]
fn a_record_over_changed_history_is_skipped_whole() {
    let mut entries = session(2, |_| "read_file");
    let record = record_for(&entries, &[2, 6]);
    entries[6].0.content = json!("edited");
    let before = entries.clone();
    assert!(!apply_one(&mut entries, &record));
    assert_eq!(entries, before);
    // The caller learns which record was dropped, to report the break.
    assert_eq!(
        apply_all(&mut entries, std::slice::from_ref(&record)),
        vec!["m1"]
    );
    assert_eq!(entries, before);
    let mut missing = session(1, |_| "read_file");
    assert!(!apply_one(&mut missing, &record));
}

#[test]
fn records_apply_in_creation_order_and_mask_the_same_bytes_every_time() {
    let original = session(4, |_| "read_file");
    let first = record_for(&original, &[2]);
    let mut once = original.clone();
    apply_one(&mut once, &first);
    let second = record_for(&once, &[6]);
    // The store lists newest first.
    let records = vec![second, first];
    let mut a = original.clone();
    let mut b = original.clone();
    assert!(apply_all(&mut a, &records).is_empty());
    assert!(apply_all(&mut b, &records).is_empty());
    assert_eq!(a, b);
    // A restart re-assembles the original history and replays the stored
    // records: the provider view is identical.
    let mut restarted = original.clone();
    apply_all(&mut restarted, &records);
    assert_eq!(restarted, a);
    assert!(is_masked(&a[2].0.content) && is_masked(&a[6].0.content));
    assert!(!is_masked(&a[10].0.content));
}

fn image_entry(id: &str, source: Value) -> Entry {
    let mut message = ChatMessage::text("user", "");
    message.content = json!([{"type":"text","text":"look"},{"type":"image","source":source}]);
    (message, Some(id.into()))
}

#[test]
fn images_older_than_six_turns_become_a_placeholder_naming_the_attachment() {
    let mut entries = vec![image_entry("u0", json!({"kind":"ref","ref":"shot.png"}))];
    for turn in 1..6 {
        entries.push(plain(&format!("u{turn}"), "user", "next"));
    }
    // Six turns in all: the image is still inside the last six.
    assert!(candidates(&entries, 0, &MaskSettings::default(), true).is_empty());
    entries.push(plain("u6", "user", "next"));
    let found = candidates(&entries, 0, &MaskSettings::default(), true);
    assert_eq!(indexes(&found), vec![0]);
    assert_eq!(
        found[0].kind,
        Kind::Images {
            names: vec!["shot.png".into()]
        }
    );
    let masked = mask_images(&entries[0].0.content, &["shot.png".to_owned()]).unwrap();
    assert_eq!(
        masked,
        json!([{"type":"text","text":"look"},{"type":"text","text":"[image omitted to save context · attachment shot.png]"}])
    );
    assert!(mask_images(&entries[0].0.content, &[]).is_none());
}

#[test]
fn an_image_placeholder_carries_the_attachment_id_when_it_differs_from_the_name() {
    let content =
        json!([{"type":"image","name":"design.png","source":{"kind":"ref","ref":"att_42"}}]);
    assert_eq!(
        mask_images(&content, &["design.png".to_owned()]).unwrap(),
        json!([{"type":"text","text":"[image omitted to save context · attachment design.png · id att_42]"}])
    );
}

#[test]
fn image_names_come_from_the_source() {
    let url = json!({"type":"image","source":{"kind":"url","url":"https://x.test/a/b.png?sig=1"}});
    let data =
        json!({"type":"image","source":{"kind":"data","base64":"AA==","mediaType":"image/png"}});
    let named = json!({"type":"image","name":"design.png","source":{"kind":"ref","ref":"r"}});
    assert_eq!(image_name(&url), "b.png");
    assert_eq!(image_name(&data), "inline image/png");
    assert_eq!(image_name(&named), "design.png");
}

#[test]
fn a_preview_footer_yields_its_handle() {
    let text = "head\n[output stored: 9,000 bytes, 3 lines · handle out_0123456789abcdef0123456789abcdef\n read_output(handle, start_line, max_lines)]";
    assert_eq!(
        find_handle(text).unwrap().as_str(),
        "out_0123456789abcdef0123456789abcdef"
    );
    assert!(find_handle("handle out_short").is_none());
    assert!(find_handle("nothing here").is_none());
}

fn stored(id: &str, role: &str, order_key: u64, metadata: Value) -> MessageRecord {
    MessageRecord {
        id: id.into(),
        chat_id: "c1".into(),
        run_id: Some("r1".into()),
        role: role.into(),
        content: json!(""),
        parent_message_id: None,
        tool_call_id: None,
        tool_calls: None,
        model_result_json: None,
        metadata,
        order_key,
        depth: 0,
        branch_index: 0,
        active: true,
        archived: false,
        created_at: agentkit_store::ConversationTimestamp::from_epoch_millis(1_700_000_000_000)
            .unwrap(),
    }
}

fn read_details(path: &str, complete: bool) -> Value {
    json!({
        "path": path, "canonicalPath": format!("/w/{path}"), "sha256": "ab".repeat(32),
        "offset": 1, "limit": null, "lines": 3, "complete": complete,
    })
}

/// A `read_file` result in the view: tool message `id` carrying `call_id`.
fn read_result(id: &str, call_id: &str, body: &str) -> Entry {
    let mut message = ChatMessage::text("tool", body);
    message.tool_call_id = Some(call_id.into());
    (message, Some(id.into()))
}

const INTACT: &str = r#"{"ok":true,"status":"ok","warnings":[],"truncated":false,"data":"1\ta"}"#;

fn index_of_reads(reads: &[(&str, Value)]) -> ReadIndex {
    reads
        .iter()
        .enumerate()
        .map(|(turn, (id, details))| ((*id).to_owned(), (details.clone(), turn as u64)))
        .collect()
}

#[test]
fn a_result_still_shown_whole_is_a_live_read() {
    let index = index_of_reads(&[("m1", read_details("a.rs", true))]);
    let live = live_reads(&[read_result("m1", "call_0", INTACT)], &index);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["path"], "/w/a.rs");
    assert_eq!(live[0]["messageId"], "m1");
    assert_eq!(live[0]["lines"], 3);
    assert_eq!(live[0]["limit"], Value::Null);
}

#[test]
fn colliding_call_ids_are_told_apart_by_message_id() {
    // Two results of different runs share the fallback id `call_0`; the
    // older one was masked. Only the message that is still shown is live.
    let index = index_of_reads(&[
        ("m1", read_details("a.rs", true)),
        ("m2", read_details("b.rs", true)),
    ]);
    let masked =
        "[result masked to save context · 900 bytes · handle out_00000000000000000000000000000000]";
    let live = live_reads(
        &[
            read_result("m1", "call_0", masked),
            read_result("m2", "call_0", INTACT),
        ],
        &index,
    );
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["messageId"], "m2");
}

#[test]
fn a_shaped_cut_or_unpersisted_read_is_never_live() {
    let index = index_of_reads(&[
        ("shaped", read_details("a.rs", false)),
        ("cut", read_details("b.rs", true)),
    ]);
    let cut = r#"{"ok":true,"status":"ok","warnings":[],"truncated":true,"data":"x"}"#;
    let live = live_reads(
        &[
            read_result("shaped", "c1", INTACT),
            read_result("cut", "c2", cut),
            // Synthesised or foreign result: no persisted details.
            read_result("other", "c3", INTACT),
            (ChatMessage::text("tool", INTACT), None),
        ],
        &index,
    );
    assert!(live.is_empty());
}

#[test]
fn a_multi_path_result_contributes_only_its_complete_files() {
    let whole = read_details("a.rs", true);
    let details =
        json!({"files": [whole, read_details("b.rs", false), {"path":"c.rs","error":"x"}]});
    let index = index_of_reads(&[("m1", details)]);
    let live = live_reads(&[read_result("m1", "c1", INTACT)], &index);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["path"], "/w/a.rs");
}

#[test]
fn the_turn_comes_from_the_stored_order_not_the_view() {
    let details = json!({"readDetails": read_details("a.rs", true)});
    let records = [
        stored("u1", "user", 1, json!({})),
        stored("u2", "user", 10, json!({})),
        stored("steer", "user", 12, json!({"steering": true})),
        stored("t1", "tool", 5, details.clone()),
        stored("t2", "tool", 20, details),
        stored("plain", "tool", 21, json!({})),
    ];
    let index = read_index(&records);
    assert_eq!(index["t1"].1, 1);
    assert_eq!(index["t2"].1, 2);
    assert!(!index.contains_key("plain"));
}

#[test]
fn only_the_newest_reads_are_kept() {
    let reads: Vec<(String, Value)> = (0..MAX_LIVE_READS + 5)
        .map(|n| (format!("m{n}"), read_details(&format!("f{n}.rs"), true)))
        .collect();
    let index: ReadIndex = reads
        .iter()
        .map(|(id, details)| (id.clone(), (details.clone(), 0)))
        .collect();
    let entries: Vec<Entry> = reads
        .iter()
        .map(|(id, _)| read_result(id, "call_0", INTACT))
        .collect();
    let live = live_reads(&entries, &index);
    assert_eq!(live.len(), MAX_LIVE_READS);
    assert_eq!(live[0]["messageId"], "m5");
}

const HANDLE: &str = "out_0123456789abcdef0123456789abcdef";

/// `entry` carrying `chars` characters of replayed reasoning (about
/// `chars / 4` tokens), beside the wire form of its calls when `wire`.
fn reasoned(mut entry: Entry, chars: usize, wire: bool) -> Entry {
    let mut metadata = serde_json::Map::new();
    metadata.insert(
        agentkit_core::REASONING_METADATA_KEY.into(),
        "r".repeat(chars).into(),
    );
    if wire {
        metadata.insert(
            agentkit_core::WIRE_CALLS_METADATA_KEY.into(),
            json!([{"id":"wire","name":"read_file","arguments_json":"{}"}]),
        );
    }
    entry.0.metadata = Some(metadata);
    entry
}

/// [`long_turn`] whose calls each carry 2000 characters of reasoning: a
/// call is about 503 tokens, 500 of them reasoning.
fn reasoned_turn(rounds: usize) -> Vec<Entry> {
    long_turn(rounds, |_| "read_file")
        .into_iter()
        .map(|entry| match entry.0.role.as_str() {
            "assistant" => reasoned(entry, 2000, true),
            _ => entry,
        })
        .collect()
}

fn has_reasoning(entry: &Entry) -> bool {
    reasoning_text(&entry.0).is_some()
}

/// The record `run_batch` writes for `picks`, with a fixed handle.
fn batch_record(entries: &[Entry], picks: &[Candidate]) -> Value {
    let (mut masks, mut reasoning, mut covered) = (vec![], vec![], vec![]);
    for pick in picks {
        let id = &entries[pick.index].1;
        match &pick.kind {
            Kind::Tool { call_id, .. } => {
                masks.push(json!({"messageId":id,"callId":call_id,"handle":HANDLE,"bytes":4000}))
            }
            Kind::Reasoning { sha256, bytes } => {
                reasoning.push(json!({"messageId":id,"sha256":sha256,"bytes":bytes}));
            }
            Kind::Images { .. } => panic!("no images here"),
        }
        covered.push(pick.index);
    }
    covered.sort_unstable();
    json!({"maskId":"m1","sessionId":"s","coveredCallIds":[],"masks":masks,"images":[],
        "reasoning":reasoning,"sourceHash":hash(entries, &covered),"tokensBefore":1,
        "tokensAfter":1,"createdAt":"2026-11-27T00:00:00.000Z"})
}

/// E is about 45_100 against a trigger of 40_000; the 5000-token tail starts
/// at the result of pair 26 (index 54).
fn reasoned_case() -> (Vec<Entry>, MaskSettings, u64) {
    let settings = MaskSettings {
        keep_recent_tokens: 5000,
        ..MaskSettings::default()
    };
    (reasoned_turn(30), settings, 50_000)
}

#[test]
fn one_long_turn_drops_old_reasoning_before_any_result() {
    let (entries, settings, budget) = reasoned_case();
    let before = entries_tokens(&entries);
    assert!(before > scaled(budget, settings.trigger_ratio));
    let planned = plan(&entries, before, 0, &settings, budget, reach(true, true));
    assert!(!planned.compact);
    let split = planned
        .picks
        .iter()
        .position(|pick| matches!(pick.kind, Kind::Tool { .. }))
        .expect("the reasoning alone does not reach the target");
    // Every call outside the tail loses its reasoning first, oldest first;
    // then results, oldest first, until the target.
    let (reasoning, results) = planned.picks.split_at(split);
    assert_eq!(
        indexes(reasoning),
        (0..27).map(|n| 2 * n + 1).collect::<Vec<_>>()
    );
    assert!(
        reasoning
            .iter()
            .all(|pick| matches!(pick.kind, Kind::Reasoning { bytes: 2000, .. }))
    );
    let results = indexes(results);
    assert_eq!(
        results,
        (0..results.len()).map(|n| 2 * n + 2).collect::<Vec<_>>()
    );
    let mut masked = entries.clone();
    assert!(apply_one(
        &mut masked,
        &batch_record(&entries, &planned.picks)
    ));
    assert!(entries_tokens(&masked) <= scaled(budget, settings.target_ratio));
    for index in (1..=53).step_by(2) {
        let (message, _) = &masked[index];
        assert!(!has_reasoning(&masked[index]), "{index}");
        assert_eq!(
            (message.content.clone(), message.tool_calls.len()),
            (json!(""), 1)
        );
        let metadata = message.metadata.as_ref().unwrap();
        assert_eq!(metadata.len(), 1);
        assert!(metadata.contains_key(agentkit_core::WIRE_CALLS_METADATA_KEY));
    }
    // The tail, and the last call batch in it, keep theirs.
    for index in [55, 57, 59] {
        assert_eq!(masked[index], entries[index], "{index}");
    }
    assert!(every_call_has_a_result(&masked));
}

#[test]
fn without_reasoning_sent_a_batch_masks_results_only() {
    let (entries, settings, budget) = reasoned_case();
    let before = entries_tokens(&entries);
    let planned = plan(&entries, before, 0, &settings, budget, reach(true, false));
    assert!(!planned.compact);
    let tools = candidates(&entries, 0, &settings, true);
    assert_eq!(planned.picks[..], tools[..planned.picks.len()]);
    let mut masked = entries.clone();
    assert!(apply_one(
        &mut masked,
        &batch_record(&entries, &planned.picks)
    ));
    assert!(masked.iter().skip(1).step_by(2).all(has_reasoning));
}

#[test]
fn a_reasoning_batch_replays_to_the_same_view_under_the_trigger() {
    let (entries, settings, budget) = reasoned_case();
    let before = entries_tokens(&entries);
    let planned = plan(&entries, before, 0, &settings, budget, reach(true, true));
    let records = vec![batch_record(&entries, &planned.picks)];
    let mut first = entries.clone();
    assert!(apply_all(&mut first, &records).is_empty());
    // A restart re-assembles the canonical history and replays the record.
    let mut restarted = entries.clone();
    assert!(apply_all(&mut restarted, &records).is_empty());
    assert_eq!(restarted, first);
    // Under the trigger now, so the next assembly runs no second batch.
    assert!(entries_tokens(&first) <= scaled(budget, settings.trigger_ratio));
}

#[test]
fn a_record_without_reasoning_entries_still_applies() {
    let entries = reasoned_turn(4);
    let record = record_for(&entries, &[2, 4]);
    assert!(record.get("reasoning").is_none());
    let mut masked = entries.clone();
    assert!(apply_one(&mut masked, &record));
    assert!(is_masked(&masked[2].0.content) && is_masked(&masked[4].0.content));
    assert!(masked.iter().skip(1).step_by(2).all(has_reasoning));
}

#[test]
fn a_reasoning_entry_whose_text_no_longer_matches_is_skipped_alone() {
    let entries = reasoned_turn(4);
    // A zero tail: everything before the last call batch (index 7) may go.
    let settings = MaskSettings {
        keep_recent_tokens: 0,
        ..MaskSettings::default()
    };
    let picks: Vec<Candidate> = reasoning_candidates(&entries, 0, &settings)
        .into_iter()
        .chain(candidates(&entries, 0, &settings, true))
        .collect();
    let mut record = batch_record(&entries, &picks);
    assert_eq!(record["reasoning"].as_array().unwrap().len(), 3);
    record["reasoning"][0]["sha256"] = json!("00".repeat(32));
    let mut masked = entries.clone();
    assert!(apply_one(&mut masked, &record));
    assert_eq!(masked[1], entries[1]);
    assert!(!has_reasoning(&masked[3]) && !has_reasoning(&masked[5]));
    assert!(is_masked(&masked[2].0.content));
    // A reasoning entry naming a message that is gone voids the record, as a
    // missing result does.
    record["reasoning"][0]["messageId"] = json!("gone");
    assert!(!apply_one(&mut entries.clone(), &record));
}

#[test]
fn the_last_call_batch_keeps_its_reasoning_outside_the_kept_turns() {
    let mut entries = vec![];
    for turn in ["0", "1"] {
        entries.push(plain(&format!("u{turn}"), "user", "q"));
        entries.push(reasoned(call(&format!("c{turn}"), "read_file"), 400, true));
        entries.push(result(&format!("c{turn}"), 400));
        entries.push(reasoned(
            plain(&format!("d{turn}"), "assistant", "done"),
            400,
            false,
        ));
    }
    for turn in 2..5 {
        entries.push(plain(&format!("u{turn}"), "user", "next"));
        entries.push(plain(&format!("a{turn}"), "assistant", "ok"));
    }
    let settings = MaskSettings::default();
    // The kept turns start at u2 (index 8): the last call batch (index 5) is
    // older, yet its reasoning stays.
    assert_eq!(tool_boundary(&entries, &settings), 8);
    let found = reasoning_candidates(&entries, 0, &settings);
    assert_eq!(indexes(&found), vec![1, 3, 7]);
    assert!(
        reasoning_candidates(&entries, 4, &settings)
            .iter()
            .all(|pick| pick.index >= 4)
    );
    let mut masked = entries.clone();
    assert!(apply_one(&mut masked, &batch_record(&entries, &found)));
    // A final answer held only its reasoning: no metadata is left.
    assert_eq!(masked[7].0.metadata, None);
    assert!(
        masked[1]
            .0
            .metadata
            .as_ref()
            .unwrap()
            .contains_key(agentkit_core::WIRE_CALLS_METADATA_KEY)
    );
    assert_eq!(masked[5], entries[5]);
}

#[test]
fn reasoning_counts_as_sent_only_for_send_back_on_chat_completions() {
    use agentkit_core::ToolLane;
    let mut profile = agentkit_core::builtin_profile(agentkit_core::GENERIC_PROFILE_ID).unwrap();
    profile.reasoning.send_back = true;
    assert!(reasoning_sent(ToolLane::ChatCompletions, Some(&profile)));
    assert!(!reasoning_sent(ToolLane::Responses, Some(&profile)));
    assert!(!reasoning_sent(ToolLane::ChatCompletions, None));
    profile.reasoning.send_back = false;
    assert!(!reasoning_sent(ToolLane::ChatCompletions, Some(&profile)));
}

#[test]
fn a_view_that_does_not_send_reasoning_stops_counting_it() {
    let mut entries = reasoned_turn(6);
    let wire = entries.iter().any(|entry| {
        entry
            .0
            .metadata
            .as_ref()
            .is_some_and(|m| m.contains_key(agentkit_core::WIRE_CALLS_METADATA_KEY))
    });
    let before = entries_tokens(&entries);
    strip_unsent_reasoning(&mut entries);
    assert!(!entries.iter().any(has_reasoning));
    // Six calls of 500 reasoning tokens each leave the estimate.
    assert_eq!(before - entries_tokens(&entries), 6 * 500);
    let kept = entries.iter().any(|entry| {
        entry
            .0
            .metadata
            .as_ref()
            .is_some_and(|m| m.contains_key(agentkit_core::WIRE_CALLS_METADATA_KEY))
    });
    assert_eq!(wire, kept, "wire calls are not reasoning");
}
