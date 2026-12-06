//! Which branch a standing approval covers, and what a fork inherits
//! (ADR 0045).
//!
//! A grant records `anchorMessageId`, the last non-placeholder message of the
//! turn that raised the request (the request's own turn, not wherever the
//! chat's leaf is at answer time). It applies only while that message is on
//! the chat's CURRENT active path, so rewinding to an earlier point (activate or
//! regenerate) switches off grants made on the abandoned branch without
//! deleting them. A legacy grant has no anchor and applies everywhere.
//!
//! The rules are pure; the SQLite store and the in-memory twin both call
//! them, so there is one authority.

use crate::metadata::{StandingParse, parse_standing};
use crate::{EXECUTION_METADATA_KEY, STANDING_APPROVALS_METADATA_KEY, execution_state_for_mode};
use serde_json::{Value, json};
use std::collections::HashMap;

/// The grant field naming the message the grant was written at.
pub const GRANT_ANCHOR_KEY: &str = "anchorMessageId";

fn is_revoked(grant: &Value) -> bool {
    grant.get("revokedAt").is_some_and(|value| !value.is_null())
}

/// True when the grant may cover a call made on the chat's current branch:
/// not revoked, and either legacy (no anchor) or anchored on the active path.
pub fn standing_grant_applies(grant: &Value, on_active_path: &dyn Fn(&str) -> bool) -> bool {
    if is_revoked(grant) {
        return false;
    }
    match grant.get(GRANT_ANCHOR_KEY).and_then(Value::as_str) {
        Some(anchor) => on_active_path(anchor),
        None => true,
    }
}

/// The applicable grant covering this digest, when there is one.
pub fn find_applicable_standing_grant(
    metadata: &Value,
    digest: &str,
    on_active_path: &dyn Fn(&str) -> bool,
) -> Option<Value> {
    crate::standing_grants(metadata).into_iter().find(|grant| {
        grant.get("digest").and_then(Value::as_str) == Some(digest)
            && standing_grant_applies(grant, on_active_path)
    })
}

/// Every grant, oldest first, with a computed `active` flag (the same rule as
/// [`standing_grant_applies`]). The flag is a read-time view, never stored.
pub fn standing_grants_with_activity(
    metadata: &Value,
    on_active_path: &dyn Fn(&str) -> bool,
) -> Vec<Value> {
    crate::standing_grants(metadata)
        .into_iter()
        .map(|mut grant| {
            let active = standing_grant_applies(&grant, on_active_path);
            if let Some(object) = grant.as_object_mut() {
                object.insert("active".into(), active.into());
            }
            grant
        })
        .collect()
}

/// Old message id to the fork's new id, for exactly the messages the fork
/// copied. A message the fork dropped (a placeholder) has no entry, so a
/// grant anchored on it is not inherited.
pub fn fork_id_map(copied: &[(String, String)]) -> HashMap<String, String> {
    copied.iter().cloned().collect()
}

fn inherit_grant(
    mut grant: Value,
    source_session_id: &str,
    copied: &HashMap<String, String>,
) -> Option<Value> {
    if is_revoked(&grant) {
        return None;
    }
    let object = grant.as_object_mut()?;
    if let Some(anchor) = object.get(GRANT_ANCHOR_KEY).and_then(Value::as_str) {
        let remapped = copied.get(anchor)?.clone();
        object.insert(GRANT_ANCHOR_KEY.into(), remapped.into());
    }
    let original = object.get("grantId")?.clone();
    object.insert(
        "inheritedFrom".into(),
        json!({"sessionId": source_session_id, "grantId": original}),
    );
    Some(grant)
}

/// The chat metadata a fork starts with: the source's, except that
/// - standing approvals keep only grants that are unrevoked and either legacy
///   (no anchor) or anchored on a copied message, remapped to the copy and
///   stamped with `inheritedFrom`; an anchor that was not copied (including a
///   placeholder) drops the grant, and an unreadable list becomes an empty
///   one (never a verbatim copy);
/// - a plan grant never travels: a source holding one forks into plan mode
///   with no grant.
///
/// An absent approvals key stays absent.
pub fn metadata_for_fork(
    source: &Value,
    source_session_id: &str,
    copied: &HashMap<String, String>,
    now_text: &str,
) -> Value {
    let Some(object) = source.as_object() else {
        return source.clone();
    };
    let mut next = object.clone();
    if object.contains_key(STANDING_APPROVALS_METADATA_KEY) {
        let kept: Vec<Value> = match parse_standing(source) {
            StandingParse::Ok(grants) => grants
                .into_iter()
                .filter_map(|grant| inherit_grant(grant, source_session_id, copied))
                .collect(),
            StandingParse::Malformed => Vec::new(),
        };
        next.insert(
            STANDING_APPROVALS_METADATA_KEY.into(),
            json!({"version": 1, "grants": kept}),
        );
    }
    let holds_plan_grant = object
        .get(EXECUTION_METADATA_KEY)
        .and_then(|state| state.get("grantedPlan"))
        .is_some_and(|grant| !grant.is_null());
    if holds_plan_grant && let Some(state) = execution_state_for_mode("plan", now_text, None) {
        next.insert(EXECUTION_METADATA_KEY.into(), state);
    }
    Value::Object(next)
}
