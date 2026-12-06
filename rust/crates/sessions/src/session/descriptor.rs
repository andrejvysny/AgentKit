//! The session descriptor (ADR 0016 §1): what a chat records once it is an
//! agent session. Port of `sessions/descriptor.ts`.
//!
//! Grammar honored (frozen wire authority `packages/host/src/sessions/descriptor.ts`
//! plus `isValidSessionTurnKind` in `packages/host/src/tasks/kinds.ts`):
//!
//! - the descriptor is the record at `metadata["agentkit.session"]` whose
//!   `version` is the number `1` (the TS check is `raw["version"] !== 1`, so any
//!   JSON number equal to `1` — including `1.0` — is accepted);
//! - `profile` is a record; `profile.id` a non-empty string; `profile.digest`
//!   absent or a string; extra profile keys are dropped;
//! - `providerId` / `model` are absent or strings;
//! - `reasoningEffort` is absent or one of [`REASONING_EFFORTS`];
//! - `createdAt` is a required string;
//! - `workspace` is absent, or `{ root: non-empty string, trusted: boolean,
//!   readOnlyRoots?: string[] }`; `readOnlyRoots` (skill bundles, ADR 0047) is at
//!   most 16 absolute paths, none containing NUL or over 4096 UTF-16 units.
//!   Anything else that is present — `null`, a scalar, an array — is malformed
//!   (`isRecord` rejects all three in TS), never silently dropped;
//! - `context` is absent or a record with `policy` ∈ {`final_answers`,
//!   `transcript`}, positive integers (`Number.isInteger(n) && n > 0`) for
//!   `windowTokens` / `reserveTokens` / `keepRecentTokens`, and
//!   `masking` absent or a record of `enabled` (bool, default true), ratios
//!   (`triggerRatio`, `targetRatio`, `minGainRatio`; effective values satisfy
//!   `0 < target < trigger <= 1` and `0 < minGain < 1`) and positive integers
//!   (`keepRecentTurns`, `keepRecentTokens`, `imageMaxAgeTurns`); a retired `toolResultElision`
//!   key is dropped, except `false` reads as `masking.enabled = false`;
//!   `advisor` is absent or a record (ADR 0042), checked by the chat executor;
//!   `autoCompaction` is absent or a bool: the session's own switch for
//!   automatic compaction, which overrides the executor's default (roadmap
//!   2.5), so any profile can turn it on or off;
//! - `skills` is absent or an array of records each carrying string `id` AND
//!   string `revision`;
//! - `turnKind` is absent, exactly `chat.turn`, or a host kind matching the TS
//!   `HOST_TASK_KIND` regex `^[a-z][a-z0-9_-]*(\.[a-z0-9_-]+)*$` — a lowercase
//!   first segment, later segments drawn from `[a-z0-9_-]` and non-empty (so
//!   `project.1` and `project._worker` are legal) — whose root segment is
//!   neither `chat` nor `agentkit`;
//! - `nativeExecution` (Rust-first native lane, no TS ancestor) is absent or a
//!   non-empty record that never carries `turnInput` (per-turn input is frozen
//!   per SEND, never per session). Its inner keys are consumer-frozen
//!   admission material, opaque to the host; every turn's payload inherits
//!   them verbatim so queued, flushed and settlement-promoted turns carry the
//!   identical stanza (AGENTKIT-112: normalization must not drop native
//!   fields).
//!
//! Absent optional fields are accepted and stay omitted with their defaults;
//! any field that is PRESENT but malformed invalidates the whole descriptor —
//! the readers answer through the three-state [`Field`] (`Absent` /
//! `Malformed` / `Valid`), mirroring the TS readers' `undefined`-absent /
//! `null`-malformed split, so a malformed value can never be confused with an
//! absent one.

use crate::SESSION_METADATA_KEY;
use serde_json::{Map, Value};

pub const CHAT_TURN_TASK_KIND: &str = "chat.turn";
pub const REASONING_EFFORTS: [&str; 4] = ["minimal", "low", "medium", "high"];

/// Three-state field read mirroring the TS readers' `undefined` / `null` /
/// value split: `Absent` means the key is not present (valid, default),
/// `Malformed` means the key is present but rejected (invalidates the whole
/// descriptor), `Valid` carries the normalized value.
enum Field<T> {
    Absent,
    Malformed,
    Valid(T),
}

/// The chat's session descriptor, or `None` when it is absent or malformed.
pub fn read_session_descriptor(metadata: &Value) -> Option<Value> {
    let raw = metadata.get(SESSION_METADATA_KEY)?.as_object()?;
    // TS: `raw["version"] !== 1` — a JS number comparison, so `1.0` passes too.
    if as_integral(raw.get("version")?).and_then(Value::as_f64) != Some(1.0) {
        return None;
    }
    let profile = raw.get("profile")?.as_object()?;
    let id = profile
        .get("id")?
        .as_str()
        .filter(|text| !text.is_empty())?;
    let mut profile_next = Map::new();
    profile_next.insert("id".into(), id.into());
    if let Some(digest) = profile.get("digest") {
        // Present-but-non-string (including `null`) invalidates the descriptor.
        profile_next.insert("digest".into(), digest.as_str()?.into());
    }
    let mut next = Map::new();
    if let Some(snapshot) = raw.get("profileSnapshot") {
        let profile: crate::AgentProfile = serde_json::from_value(snapshot.clone()).ok()?;
        profile.validate().ok()?;
        if profile.id != id
            || profile_next.get("digest").and_then(Value::as_str) != Some(profile.digest().as_str())
        {
            return None;
        }
        next.insert("profileSnapshot".into(), snapshot.clone());
    }
    next.insert("version".into(), Value::from(1));
    next.insert("profile".into(), Value::Object(profile_next));
    for key in ["providerId", "model"] {
        if let Some(value) = raw.get(key) {
            next.insert(key.into(), value.as_str()?.into());
        }
    }
    if let Some(effort) = raw.get("reasoningEffort") {
        let effort = effort.as_str()?;
        if !REASONING_EFFORTS.contains(&effort) {
            return None;
        }
        next.insert("reasoningEffort".into(), effort.into());
    }
    next.insert("createdAt".into(), raw.get("createdAt")?.as_str()?.into());
    if let Some(selection) = raw.get("contentSelection") {
        let selection: crate::RunContentSelection =
            serde_json::from_value(selection.clone()).ok()?;
        next.insert(
            "contentSelection".into(),
            serde_json::to_value(selection).ok()?,
        );
    }
    // Absent optional keys stay omitted; a malformed one (present but
    // rejected) invalidates the whole descriptor instead of being dropped.
    for (key, field) in [
        ("workspace", read_workspace(raw.get("workspace"))),
        ("context", read_context(raw.get("context"))),
        ("skills", read_skills(raw.get("skills"))),
    ] {
        match field {
            Field::Absent => {}
            Field::Malformed => return None,
            Field::Valid(value) => {
                next.insert(key.into(), value);
            }
        };
    }
    if let Some(kind) = raw.get("turnKind") {
        let kind = kind.as_str()?;
        if !is_valid_session_turn_kind(kind) {
            return None;
        }
        next.insert("turnKind".into(), kind.into());
    }
    if let Some(native) = raw.get("nativeExecution") {
        match read_native_execution(Some(native)) {
            Field::Absent | Field::Malformed => return None,
            Field::Valid(value) => next.insert("nativeExecution".into(), value),
        };
    }
    Some(Value::Object(next))
}

/// The session-frozen native stanza: a non-empty record, NEVER one that
/// freezes `turnInput` (that is per-turn admission — freezing it at
/// session scope would replay one text across the whole session), and
/// every inner key must already parse against the typed contract
/// (review round-3 F5): a session must not be creatable with an inherited
/// target that its turns could only fail to admit later.
fn read_native_execution(raw: Option<&Value>) -> Field<Value> {
    let Some(value) = raw else {
        return Field::Absent;
    };
    let Some(record) = value.as_object() else {
        return Field::Malformed;
    };
    if record.is_empty() || record.contains_key("turnInput") {
        return Field::Malformed;
    }
    if agentkit_native::validate_frozen_stanza(record).is_err() {
        return Field::Malformed;
    }
    Field::Valid(value.clone())
}

/// The JS integer test behind `raw["version"] !== 1` and
/// `Number.isInteger(n) && n > 0`: any JSON number with an integral value,
/// including floats written as `1.0`. Returns the original number so the
/// normalized descriptor keeps exactly the value TypeScript would store.
fn as_integral(value: &Value) -> Option<&Value> {
    if value.is_i64() || value.is_u64() {
        return Some(value);
    }
    let number = value.as_f64()?;
    (number.is_finite() && number.fract() == 0.0).then_some(value)
}

fn read_positive_int(raw: Option<&Value>) -> Field<Value> {
    let Some(value) = raw else {
        return Field::Absent;
    };
    match as_integral(value) {
        // Non-numbers, non-integers, zero and negatives are malformed-present.
        None => Field::Malformed,
        Some(number) if number.as_f64().is_some_and(|n| n > 0.0) => Field::Valid(number.clone()),
        Some(_) => Field::Malformed,
    }
}

fn read_workspace(raw: Option<&Value>) -> Field<Value> {
    // `null` is not a record in TS (`isRecord`), so an explicit null is
    // malformed, not absent.
    let Some(value) = raw else {
        return Field::Absent;
    };
    let Some(raw) = value.as_object() else {
        return Field::Malformed;
    };
    let Some(root) = raw
        .get("root")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    else {
        return Field::Malformed;
    };
    let Some(trusted) = raw.get("trusted").and_then(Value::as_bool) else {
        return Field::Malformed;
    };
    let mut out = Map::from_iter([
        ("root".to_owned(), Value::from(root)),
        ("trusted".to_owned(), Value::Bool(trusted)),
    ]);
    match raw.get("readOnlyRoots") {
        None => {}
        Some(roots) => match read_read_only_roots(roots) {
            Some(roots) => {
                out.insert("readOnlyRoots".to_owned(), roots);
            }
            None => return Field::Malformed,
        },
    }
    Field::Valid(Value::Object(out))
}

/// At most 16 absolute paths, each free of NUL and at most 4096 UTF-16 units.
fn read_read_only_roots(raw: &Value) -> Option<Value> {
    let items = raw.as_array().filter(|items| items.len() <= 16)?;
    for item in items {
        let path = item.as_str()?;
        if !path.starts_with('/') || path.contains('\0') || path.encode_utf16().count() > 4096 {
            return None;
        }
    }
    Some(raw.clone())
}

fn read_context(raw: Option<&Value>) -> Field<Value> {
    let Some(value) = raw else {
        return Field::Absent;
    };
    let Some(raw) = value.as_object() else {
        return Field::Malformed;
    };
    let mut out = Map::new();
    if let Some(policy) = raw.get("policy") {
        match policy.as_str() {
            Some(policy @ ("final_answers" | "transcript")) => {
                out.insert("policy".into(), policy.into());
            }
            _ => return Field::Malformed,
        }
    }
    for key in ["windowTokens", "reserveTokens", "keepRecentTokens"] {
        match read_positive_int(raw.get(key)) {
            Field::Absent => {}
            Field::Malformed => return Field::Malformed,
            Field::Valid(number) => {
                out.insert(key.into(), number);
            }
        };
    }
    match raw.get("autoCompaction") {
        None => {}
        Some(Value::Bool(auto)) => {
            out.insert("autoCompaction".into(), (*auto).into());
        }
        Some(_) => return Field::Malformed,
    }
    // A frozen advisor (ADR 0042) inherited from a parent turn; the chat
    // executor validates its content and skips a bad one with a warning.
    match raw.get("advisor") {
        None | Some(Value::Null) => {}
        Some(advisor @ Value::Object(_)) => {
            out.insert("advisor".into(), advisor.clone());
        }
        Some(_) => return Field::Malformed,
    }
    // `toolResultElision` is retired (ADR 0034 addendum): the key is dropped,
    // except that the legacy opt-out (`false`) still reads as masking off.
    let legacy_off = raw.get("toolResultElision") == Some(&Value::Bool(false));
    match read_masking(raw.get("masking"), legacy_off) {
        Field::Absent => {}
        Field::Malformed => return Field::Malformed,
        Field::Valid(masking) => {
            out.insert("masking".into(), masking);
        }
    }
    Field::Valid(Value::Object(out))
}

/// Thresholds the executor applies when a key is absent (ADR 0034).
const MASK_TRIGGER: f64 = 0.80;
const MASK_TARGET: f64 = 0.50;
const MASK_MIN_GAIN: f64 = 0.20;

/// `masking` (batched masking, ADR 0034): `enabled` (default true), ratios of
/// the message budget as numbers in (0, 1] and positive integer turn counts.
/// The EFFECTIVE thresholds (given or default) must satisfy
/// `0 < target < trigger <= 1` and `0 < minGain < 1`; this is the one place
/// they are validated. `legacy_off` is a retired `toolResultElision: false`,
/// read as `enabled: false` unless `enabled` is set explicitly.
fn read_masking(raw: Option<&Value>, legacy_off: bool) -> Field<Value> {
    let Some(value) = raw else {
        return if legacy_off {
            Field::Valid(Value::Object(Map::from_iter([(
                "enabled".to_owned(),
                Value::Bool(false),
            )])))
        } else {
            Field::Absent
        };
    };
    let Some(raw) = value.as_object() else {
        return Field::Malformed;
    };
    let mut out = Map::new();
    for key in ["triggerRatio", "targetRatio", "minGainRatio"] {
        let Some(value) = raw.get(key) else {
            continue;
        };
        match value.as_f64() {
            Some(ratio) if ratio > 0.0 && ratio <= 1.0 => {
                out.insert(key.into(), value.clone());
            }
            _ => return Field::Malformed,
        }
    }
    for key in ["keepRecentTurns", "keepRecentTokens", "imageMaxAgeTurns"] {
        match read_positive_int(raw.get(key)) {
            Field::Absent => {}
            Field::Malformed => return Field::Malformed,
            Field::Valid(number) => {
                out.insert(key.into(), number);
            }
        };
    }
    match raw.get("enabled") {
        None => {
            if legacy_off {
                out.insert("enabled".into(), Value::Bool(false));
            }
        }
        Some(enabled @ Value::Bool(_)) => {
            out.insert("enabled".into(), enabled.clone());
        }
        Some(_) => return Field::Malformed,
    }
    let effective =
        |key: &str, default: f64| out.get(key).and_then(Value::as_f64).unwrap_or(default);
    let (trigger, target, min_gain) = (
        effective("triggerRatio", MASK_TRIGGER),
        effective("targetRatio", MASK_TARGET),
        effective("minGainRatio", MASK_MIN_GAIN),
    );
    if !(0.0 < target && target < trigger && trigger <= 1.0 && 0.0 < min_gain && min_gain < 1.0) {
        return Field::Malformed;
    }
    Field::Valid(Value::Object(out))
}

fn read_skills(raw: Option<&Value>) -> Field<Value> {
    let Some(value) = raw else {
        return Field::Absent;
    };
    let Some(entries) = value.as_array() else {
        return Field::Malformed;
    };
    let mut skills = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            return Field::Malformed;
        };
        let id = entry.get("id").and_then(Value::as_str);
        let revision = entry.get("revision").and_then(Value::as_str);
        let (Some(id), Some(revision)) = (id, revision) else {
            return Field::Malformed;
        };
        skills.push(Value::Object(Map::from_iter([
            ("id".to_owned(), Value::from(id)),
            ("revision".to_owned(), Value::from(revision)),
        ])));
    }
    Field::Valid(Value::Array(skills))
}

/// Whether `kind` may name a session's turn tasks: the default, or a host
/// kind in dotted lowercase form outside the reserved `chat.*` /
/// `agentkit.*` prefixes. Grammar is the TS `HOST_TASK_KIND` regex
/// `^[a-z][a-z0-9_-]*(\.[a-z0-9_-]+)*$`: the FIRST segment must begin with an
/// ASCII lowercase letter, later segments must be non-empty and drawn from
/// `[a-z0-9_-]` — so `project.1` and `project._worker` are legal host kinds.
pub fn is_valid_session_turn_kind(kind: &str) -> bool {
    if kind == CHAT_TURN_TASK_KIND {
        return true;
    }
    let is_host_char =
        |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-';
    let mut segments = kind.split('.');
    let first = segments.next().unwrap_or_default();
    let mut chars = first.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_lowercase()) || !chars.all(is_host_char) {
        return false;
    }
    if !segments.all(|segment| !segment.is_empty() && segment.chars().all(is_host_char)) {
        return false;
    }
    let root = kind.split('.').next().unwrap_or(kind);
    root != "chat" && root != "agentkit"
}

/// The task kind this session's turns are created as.
pub fn session_turn_kind(descriptor: &Value) -> String {
    descriptor["turnKind"]
        .as_str()
        .filter(|kind| !kind.is_empty())
        .unwrap_or(CHAT_TURN_TASK_KIND)
        .to_owned()
}

/// The config keys a turn payload carries from the session descriptor. One
/// place spells this list: submission, queue flush, settlement promotion and
/// recovery all stamp the same keys, and nothing else a turn may inherit.
pub const TURN_CONFIG_KEYS: [&str; 3] = ["model", "reasoningEffort", "providerId"];

/// The descriptor half of the staging contract ([`crate::TurnStaging`]):
/// the config a turn created NOW carries. Absent keys stay absent — a session
/// with no `providerId` submits exactly what it always did.
pub fn turn_config(descriptor: &Value) -> serde_json::Map<String, Value> {
    TURN_CONFIG_KEYS
        .iter()
        .filter_map(|key| {
            descriptor
                .get(*key)
                .map(|value| ((*key).to_owned(), value.clone()))
        })
        .collect()
}

/// The run-content selection a session's turns carry: its carried-over
/// Skills. `None` when there are none, so a session without Skills submits
/// exactly the payload it did before.
pub fn session_content_selection(descriptor: &Value) -> Option<Value> {
    let mut selection: crate::RunContentSelection = serde_json::from_value(
        descriptor
            .get("contentSelection")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})),
    )
    .ok()?;
    let mut skills: Vec<crate::SkillSelection> = serde_json::from_value(
        descriptor
            .get("skills")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
    )
    .ok()?;
    for skill in selection.skills {
        if !skills.iter().any(|selected| selected.id == skill.id) {
            skills.push(skill);
        }
    }
    selection.skills = skills;
    if selection.template.is_none() && selection.skills.is_empty() {
        return None;
    }
    serde_json::to_value(selection).ok()
}

#[cfg(test)]
mod advisor_context_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_inherited_advisor_record_is_kept_and_a_scalar_is_malformed() {
        let kept = read_context(Some(&json!({"advisor": {"model": "big"}})));
        assert!(matches!(kept, Field::Valid(value) if value["advisor"]["model"] == "big"));
        assert!(matches!(
            read_context(Some(&json!({"advisor": "big"}))),
            Field::Malformed
        ));
        assert!(matches!(
            read_context(Some(&json!({"advisor": null}))),
            Field::Valid(value) if value.get("advisor").is_none()
        ));
    }
}
