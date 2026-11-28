//! Applying stored `context_masks` records: identity by source hash, and the
//! replacement each record makes in the provider view.
use super::{Entry, HASH_TAG, Hashes, Positions, mask_images, masked_body};
use agentkit_core::{ChatMessage, REASONING_METADATA_KEY};
use agentkit_kernel::sha256_hex;
use serde_json::{Value, json};

pub(super) fn index_of(entries: &[Entry]) -> Positions {
    let mut positions = Positions::new();
    for (at, (_, id)) in entries.iter().enumerate() {
        if let Some(id) = id {
            positions.entry(id.clone()).or_insert(at);
        }
    }
    positions
}

fn message_hash(message: &ChatMessage, id: &str) -> Option<String> {
    let row = json!([id, message.role, message.content, message.tool_call_id]);
    agentkit_contracts::stringify_javascript_value(&row)
        .ok()
        .map(sha256_hex)
}

/// One hash over the covered messages, built from per-message hashes so each
/// message is hashed once per assembly however many records mention it.
pub(super) fn source_hash(
    entries: &[Entry],
    indexes: &[usize],
    hashes: &mut Hashes,
) -> Option<String> {
    let mut parts = Vec::with_capacity(indexes.len());
    for &index in indexes {
        let (message, id) = entries.get(index)?;
        let id = id.as_ref()?;
        if !hashes.contains_key(id) {
            hashes.insert(id.clone(), message_hash(message, id)?);
        }
        parts.push(hashes[id].clone());
    }
    let encoded = agentkit_contracts::stringify_javascript_value(&json!([HASH_TAG, parts])).ok()?;
    Some(sha256_hex(encoded))
}

/// Applies one record in place. Nothing changes unless every covered message
/// is present and its bytes still hash to the recorded source.
pub(super) fn apply_record(
    entries: &mut [Entry],
    record: &Value,
    positions: &Positions,
    hashes: &mut Hashes,
) -> bool {
    let Some(changes) = replacements(entries, record, positions, hashes) else {
        return false;
    };
    for (index, content) in changes.contents {
        if let Some(id) = &entries[index].1 {
            hashes.remove(id);
        }
        entries[index].0.content = content;
    }
    // The message hash leaves metadata out, so no cached hash goes stale.
    for index in changes.reasoning {
        drop_reasoning(&mut entries[index].0);
    }
    true
}

/// What one record changes in the view.
struct Changes {
    /// New contents, by entry index.
    contents: Vec<(usize, Value)>,
    /// Entries whose replayed reasoning goes.
    reasoning: Vec<usize>,
}

fn replacements(
    entries: &[Entry],
    record: &Value,
    positions: &Positions,
    hashes: &mut Hashes,
) -> Option<Changes> {
    let mut out: Vec<(usize, Value)> = vec![];
    for mask in record["masks"].as_array()? {
        let (id, call) = (mask["messageId"].as_str()?, mask["callId"].as_str()?);
        let index = *positions.get(id)?;
        let message = &entries[index].0;
        if message.role != "tool" || message.tool_call_id.as_deref() != Some(call) {
            return None;
        }
        let body = masked_body(mask["bytes"].as_u64()?, mask["handle"].as_str()?);
        out.push((index, Value::String(body)));
    }
    for image in record["images"].as_array()? {
        let index = *positions.get(image["messageId"].as_str()?)?;
        if entries[index].0.role != "user" {
            return None;
        }
        let names = image["names"]
            .as_array()?
            .iter()
            .map(|name| name.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        out.push((index, mask_images(&entries[index].0.content, &names)?));
    }
    let (reasoned, drops) = reasoning_drops(entries, record, positions)?;
    out.sort_by_key(|(index, _)| *index);
    let mut indexes: Vec<usize> = out.iter().map(|(index, _)| *index).collect();
    indexes.extend(reasoned);
    indexes.sort_unstable();
    (source_hash(entries, &indexes, hashes)? == record["sourceHash"].as_str()?).then_some(Changes {
        contents: out,
        reasoning: drops,
    })
}

/// A record's reasoning entries (none in records older than them): the
/// messages they cover, and those whose reasoning is still the dropped text.
/// The source hash pins every covered message as the masks do; one whose
/// reasoning changed keeps it rather than voiding the whole record, since
/// the dropped text cannot be checked any other way.
fn reasoning_drops(
    entries: &[Entry],
    record: &Value,
    positions: &Positions,
) -> Option<(Vec<usize>, Vec<usize>)> {
    let listed = match &record["reasoning"] {
        Value::Null => &[][..],
        listed => listed.as_array()?.as_slice(),
    };
    let (mut covered, mut drops) = (vec![], vec![]);
    for entry in listed {
        let index = *positions.get(entry["messageId"].as_str()?)?;
        let message = &entries[index].0;
        if message.role != "assistant" {
            return None;
        }
        let sha256 = entry["sha256"].as_str()?;
        covered.push(index);
        if reasoning_text(message).is_some_and(|text| sha256_hex(text) == sha256) {
            drops.push(index);
        }
    }
    Some((covered, drops))
}

/// The reasoning a `send_back` profile replays with an assistant message.
pub(super) fn reasoning_text(message: &ChatMessage) -> Option<&str> {
    message
        .metadata
        .as_ref()?
        .get(REASONING_METADATA_KEY)?
        .as_str()
        .filter(|text| !text.is_empty())
}

/// Removes the reasoning only: the wire calls stay, since the request shows
/// the calls in the form the model emitted them.
pub(in crate::chat) fn drop_reasoning(message: &mut ChatMessage) {
    if let Some(metadata) = message.metadata.as_mut() {
        metadata.remove(REASONING_METADATA_KEY);
        if metadata.is_empty() {
            message.metadata = None;
        }
    }
}

/// Takes stored reasoning out of a view whose request never renders it, so
/// the estimate counts only what the provider gets: history carries it on
/// every assistant message, whatever the lane or profile.
pub(in crate::chat) fn strip_unsent_reasoning(entries: &mut [Entry]) {
    for (message, _) in entries {
        drop_reasoning(message);
    }
}

/// The stored masks in creation order. A record whose source no longer
/// matches (edited or re-branched history) is not applied, never half-applied;
/// its mask ids come back so the caller can report the break.
pub(super) fn apply_records(
    entries: &mut [Entry],
    records: &[Value],
    positions: &Positions,
    hashes: &mut Hashes,
) -> Vec<String> {
    let mut skipped = vec![];
    for record in records.iter().rev() {
        if !apply_record(entries, record, positions, hashes) {
            skipped.push(record["maskId"].as_str().unwrap_or_default().to_owned());
        }
    }
    skipped
}
