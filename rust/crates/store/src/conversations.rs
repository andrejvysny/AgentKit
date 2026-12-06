use crate::{
    util::{all, get, id, json, required, select},
    *,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::OnceCell;
use std::collections::HashSet;

mod history;
mod order;
/// The chat and message records are the sessions context's (ADR 0024 §2).
pub use agentkit_sessions::{ChatRecord, MessageRecord};
pub use history::ImportConversation;
pub use order::order_messages_for_provider;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSearchHit {
    pub message: MessageRecord,
    /// bm25-derived relevance, HIGHER is better (SQLite's bm25 is a
    /// "lower is better" rank, mirrored around zero; see `relevance_score`).
    /// Hits arrive in rank order already — the order,
    /// not this number, is the ranking contract.
    pub score: usize,
}

/// Update a message row. The persistent FTS5 `message_search` index is
/// kept in step by the schema's UPDATE trigger — no write path maintains
/// it by hand, which is what lets the TypeScript import's direct
/// INSERT ... ON CONFLICT and the chat-deletion cascade stay indexed too.
pub(crate) fn save_message(db: &Connection, message: &MessageRecord) -> Result<()> {
    db.execute(
        "UPDATE messages SET record=? WHERE id=?",
        params![json(db, message)?, message.id],
    )?;
    Ok(())
}

/// Chat-lane projection (arch/cleanup semantics, kept verbatim): the
/// placeholder is only lowered when the projection itself does not assert
/// one (`entry.or_insert`), and no `projection` marker is written. A retry
/// stays idempotent because the retried projection re-asserts its own
/// placeholder.
pub(crate) fn project(db: &Connection, input: MessageInput, now: i64) -> Result<MessageRecord> {
    let existing = input
        .id
        .as_deref()
        .map(|id| get::<MessageRecord>(db, "messages", "id", id))
        .transpose()?
        .flatten();
    let Some(mut message) = existing else {
        return append(db, input, now);
    };
    if message.chat_id != input.chat_id
        || message.run_id != input.run_id
        || message.role != input.role
        || !(message.metadata.get("placeholder") == Some(&Value::Bool(true))
            // A row a prior projection of this task already settled: the
            // marker-free shape is exactly `{"placeholder": false}` — a
            // human/legacy append never carries the key, so it stays
            // untouchable while a retry may replace its own output.
            || message.metadata.as_object().is_some_and(|metadata| {
                metadata.len() == 1 && metadata.get("placeholder") == Some(&Value::Bool(false))
            }))
    {
        return Err(StoreError::InvalidInput(
            "projection may only replace its own placeholder".into(),
        ));
    }
    message.content = input.content;
    message.metadata = input.metadata;
    let metadata = message
        .metadata
        .as_object_mut()
        .ok_or_else(|| StoreError::InvalidInput("message metadata must be an object".into()))?;
    metadata.entry("placeholder").or_insert(Value::Bool(false));
    message.tool_call_id = input.tool_call_id;
    message.tool_calls = input.tool_calls;
    message.model_result_json = input.model_result_json;
    save_message(db, &message)?;
    let mut chat: ChatRecord = required(db, "chats", "id", &message.chat_id)?;
    chat.updated_at = ConversationTimestamp::from_epoch_millis(now)?;
    db.execute(
        "UPDATE chats SET record=? WHERE id=?",
        params![json(db, &chat)?, chat.id],
    )?;
    Ok(message)
}

/// Native-lane projection (ADR 0021, master's contract, kept verbatim):
/// the row is claimed with `projection: true` and the placeholder is forced
/// down, so a retry of the same task may replace its own provisional output.
/// The lease fence plus `validate_projection` keep ownership task-scoped.
pub(crate) fn project_native(
    db: &Connection,
    input: MessageInput,
    now: i64,
) -> Result<MessageRecord> {
    let existing = input
        .id
        .as_deref()
        .map(|id| get::<MessageRecord>(db, "messages", "id", id))
        .transpose()?
        .flatten();
    let Some(mut message) = existing else {
        return append(db, input, now);
    };
    // A fenced projection owns the row it wrote: its own placeholder, or a
    // row an earlier attempt of the same task already settled (a retry must
    // be able to replace a provisional failure output). Rows never written
    // by a projection — human or legacy content — are untouchable, and the
    // lease fence plus validate_projection keep ownership task-scoped.
    let projected_before = message.metadata.get("projection") == Some(&Value::Bool(true));
    if message.chat_id != input.chat_id
        || message.run_id != input.run_id
        || message.role != input.role
        || !(message.metadata.get("placeholder") == Some(&Value::Bool(true)) || projected_before)
    {
        return Err(StoreError::InvalidInput(
            "projection may only replace its own placeholder or a row it already projected".into(),
        ));
    }
    message.content = input.content;
    message.metadata = input.metadata;
    let metadata = message
        .metadata
        .as_object_mut()
        .ok_or_else(|| StoreError::InvalidInput("message metadata must be an object".into()))?;
    metadata.insert("placeholder".into(), Value::Bool(false));
    metadata.insert("projection".into(), Value::Bool(true));
    message.tool_call_id = input.tool_call_id;
    message.tool_calls = input.tool_calls;
    message.model_result_json = input.model_result_json;
    save_message(db, &message)?;
    let mut chat: ChatRecord = required(db, "chats", "id", &message.chat_id)?;
    chat.updated_at = ConversationTimestamp::from_epoch_millis(now)?;
    db.execute(
        "UPDATE chats SET record=? WHERE id=?",
        params![json(db, &chat)?, chat.id],
    )?;
    Ok(message)
}

/// One chat's messages in insertion order, filtered in SQL (`messages_chat`).
pub(crate) fn chat_messages(db: &Connection, chat_id: &str) -> Result<Vec<MessageRecord>> {
    select(
        db,
        "SELECT record FROM messages WHERE chat_id=? ORDER BY rowid",
        [chat_id],
    )
}

pub(crate) fn append(db: &Connection, mut input: MessageInput, now: i64) -> Result<MessageRecord> {
    if !["user", "assistant", "tool", "system"].contains(&input.role.as_str()) {
        return Err(StoreError::InvalidInput("invalid message role".into()));
    }
    let mut chat: ChatRecord = required(db, "chats", "id", &input.chat_id)?;
    crate::session_ops::stamp_child_provenance(&chat.metadata, &mut input);
    if !input.activate && input.parent_message_id.is_none() {
        return Err(StoreError::InvalidInput(
            "chain append requires explicit parent".into(),
        ));
    }
    let messages = chat_messages(db, &chat.id)?;
    let parent_id = if input.explicit_root {
        None
    } else {
        input.parent_message_id.or_else(|| {
            messages
                .iter()
                .filter(|m| m.active)
                .max_by_key(|m| m.depth)
                .map(|m| m.id.clone())
        })
    };
    let parent = parent_id
        .as_ref()
        .map(|id| {
            messages
                .iter()
                .find(|m| m.id == *id)
                // An archived parent does not exist for appends: reviving a
                // retired branch through a new child is refused like a
                // missing one.
                .filter(|m| !m.archived)
                .ok_or_else(|| StoreError::NotFound(id.clone()))
        })
        .transpose()?;
    let active = input.activate
        || parent.is_some_and(|p| p.active)
            && !messages
                .iter()
                .any(|m| m.parent_message_id == parent_id && m.active);
    let message = MessageRecord {
        id: input.id.unwrap_or_else(id),
        chat_id: chat.id.clone(),
        run_id: input.run_id,
        role: input.role,
        content: input.content,
        parent_message_id: parent_id.clone(),
        tool_call_id: input.tool_call_id,
        tool_calls: input.tool_calls,
        model_result_json: input.model_result_json,
        metadata: input.metadata,
        order_key: messages.iter().map(|m| m.order_key).max().unwrap_or(0) + 1,
        depth: parent.map_or(0, |p| p.depth + 1),
        branch_index: messages
            .iter()
            .filter(|m| m.parent_message_id == parent_id)
            .map(|m| m.branch_index + 1)
            .max()
            .unwrap_or(0),
        active,
        archived: false,
        created_at: ConversationTimestamp::from_epoch_millis(now)?,
    };
    if get::<MessageRecord>(db, "messages", "id", &message.id)?.is_some() {
        return Err(StoreError::Duplicate(message.id));
    }
    db.execute(
        "INSERT INTO messages VALUES(?,?,?,?,?)",
        params![
            message.id,
            message.chat_id,
            message.parent_message_id,
            crate::util::sql_integer(message.order_key)?,
            json(db, &message)?
        ],
    )?;
    if input.activate {
        activate(db, &message.id)?;
    }
    chat.updated_at = ConversationTimestamp::from_epoch_millis(now)?;
    db.execute(
        "UPDATE chats SET record=? WHERE id=?",
        params![json(db, &chat)?, chat.id],
    )?;
    Ok(message)
}

/// True when the message belongs to the chat's current active path: active,
/// not archived and not a placeholder. A failed read counts as off the path
/// (fail closed).
pub(crate) fn message_on_active_path(db: &Connection, chat_id: &str, message_id: &str) -> bool {
    db.query_row(
        "SELECT 1 FROM messages WHERE id=?1 AND chat_id=?2 \
         AND json_extract(record,'$.active')=1 \
         AND coalesce(json_extract(record,'$.archived'),0)!=1 \
         AND json_type(record,'$.metadata.placeholder') IS NOT 'true'",
        params![message_id, chat_id],
        |_| Ok(()),
    )
    .optional()
    .is_ok_and(|found| found.is_some())
}

/// Ids of the chat's active-path messages (same rule as
/// [`message_on_active_path`]) in one query, so a grant check tests every
/// anchor in memory instead of querying per grant.
pub(crate) fn active_path_ids(db: &Connection, chat_id: &str) -> Result<HashSet<String>> {
    let mut statement = db.prepare(
        "SELECT id FROM messages WHERE chat_id=?1 \
         AND json_extract(record,'$.active')=1 \
         AND coalesce(json_extract(record,'$.archived'),0)!=1 \
         AND json_type(record,'$.metadata.placeholder') IS NOT 'true'",
    )?;
    let ids = statement
        .query_map(params![chat_id], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    Ok(ids)
}

/// The chat's active-path ids, read at most once and only if a grant with an
/// anchor is actually tested. A failed read is an empty set (fail closed).
pub(crate) struct ActivePath<'a> {
    db: &'a Connection,
    chat_id: &'a str,
    ids: OnceCell<HashSet<String>>,
}

impl<'a> ActivePath<'a> {
    pub(crate) fn new(db: &'a Connection, chat_id: &'a str) -> Self {
        Self {
            db,
            chat_id,
            ids: OnceCell::new(),
        }
    }

    pub(crate) fn contains(&self, message_id: &str) -> bool {
        self.ids
            .get_or_init(|| active_path_ids(self.db, self.chat_id).unwrap_or_default())
            .contains(message_id)
    }
}

pub(crate) fn activate(db: &Connection, message_id: &str) -> Result<Vec<MessageRecord>> {
    let target: MessageRecord = required(db, "messages", "id", message_id)?;
    if target.archived {
        // An archived branch is not revivable: to the tree it does not exist.
        return Err(StoreError::NotFound(message_id.to_owned()));
    }
    let mut messages = chat_messages(db, &target.chat_id)?;
    let mut leaf = target;
    while let Some(child) = {
        let kids: Vec<&MessageRecord> = messages
            .iter()
            .filter(|m| m.parent_message_id.as_deref() == Some(&leaf.id) && !m.archived)
            .collect();
        kids.iter()
            .find(|m| m.active)
            .or_else(|| kids.iter().min_by_key(|m| m.branch_index))
            .copied()
            .cloned()
    } {
        leaf = child;
    }
    let mut path = Vec::new();
    let mut cursor = Some(leaf.id);
    while let Some(id) = cursor {
        let node = messages
            .iter()
            .find(|m| m.id == id)
            .ok_or_else(|| StoreError::NotFound(id.clone()))?;
        path.push(id);
        cursor = node.parent_message_id.clone();
    }
    for message in &mut messages {
        let active = path.contains(&message.id);
        if message.active != active {
            message.active = active;
            save_message(db, message)?;
        }
    }
    messages.retain(|m| m.active);
    messages.sort_by_key(|m| m.order_key);
    Ok(messages)
}

impl SqliteStore {
    pub async fn create_chat(
        &self,
        chat_id: &str,
        title: Option<String>,
        metadata: Value,
        now: i64,
    ) -> Result<ChatRecord> {
        let chat_id = chat_id.to_owned();
        self.call(move |db| {
            if get::<ChatRecord>(db, "chats", "id", &chat_id)?.is_some() {
                return Err(StoreError::Duplicate(chat_id));
            }
            let chat = ChatRecord {
                id: chat_id,
                title,
                metadata,
                archived: false,
                created_at: ConversationTimestamp::from_epoch_millis(now)?,
                updated_at: ConversationTimestamp::from_epoch_millis(now)?,
            };
            db.execute(
                "INSERT INTO chats VALUES(?,?)",
                params![chat.id, json(db, &chat)?],
            )?;
            Ok(chat)
        })
        .await
    }

    pub async fn get_chat(&self, chat_id: &str) -> Result<Option<ChatRecord>> {
        let chat_id = chat_id.to_owned();
        self.call(move |db| get(db, "chats", "id", &chat_id)).await
    }

    pub async fn list_chats(&self, include_archived: bool) -> Result<Vec<ChatRecord>> {
        self.call(move |db| {
            let chats: Vec<ChatRecord> = all::<ChatRecord>(db, "chats")?
                .into_iter()
                .filter(|c| include_archived || !c.archived)
                .collect();
            sort_chats(chats)
        })
        .await
    }

    pub async fn update_chat(
        &self,
        chat_id: &str,
        title: Option<String>,
        metadata: Option<Value>,
        archived: Option<bool>,
        now: i64,
    ) -> Result<ChatRecord> {
        let chat_id = chat_id.to_owned();
        self.call(move |db| {
            let mut chat: ChatRecord = required(db, "chats", "id", &chat_id)?;
            if title.is_some() {
                chat.title = title;
            }
            if let Some(value) = metadata {
                chat.metadata = value;
            }
            if let Some(value) = archived {
                chat.archived = value;
            }
            chat.updated_at = ConversationTimestamp::from_epoch_millis(now)?;
            db.execute(
                "UPDATE chats SET record=? WHERE id=?",
                params![json(db, &chat)?, chat_id],
            )?;
            Ok(chat)
        })
        .await
    }

    /// Read-modify-write the chat record inside ONE actor job, so a
    /// concurrent writer cannot slip between the read and the write and
    /// silently drop this update. A closure error rolls the write back.
    pub async fn mutate_chat<F, T>(&self, chat_id: &str, now: i64, mutate: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut ChatRecord) -> Result<T> + Send + 'static,
    {
        let chat_id = chat_id.to_owned();
        self.call(move |db| {
            let mut chat: ChatRecord = required(db, "chats", "id", &chat_id)?;
            let value = mutate(&mut chat)?;
            chat.updated_at = ConversationTimestamp::from_epoch_millis(now)?;
            db.execute(
                "UPDATE chats SET record=? WHERE id=?",
                params![json(db, &chat)?, chat_id],
            )?;
            Ok(value)
        })
        .await
    }

    pub async fn append_message(
        &self,
        input: MessageInput,
        proof: Option<LeaseFence>,
        now: i64,
    ) -> Result<MessageRecord> {
        self.call(move |db| {
            let transaction = crate::transaction::atomic(db)?;
            if let Some(proof) = proof {
                crate::tasks::fence(&transaction, &proof, now)?;
                if input.run_id.as_deref() != Some(&proof.task_id) {
                    return Err(StoreError::InvalidInput(
                        "message run does not match lease task".into(),
                    ));
                }
            }
            let message = append(&transaction, input, now)?;
            transaction.commit()?;
            Ok(message)
        })
        .await
    }

    pub async fn get_message(&self, message_id: &str) -> Result<Option<MessageRecord>> {
        let message_id = message_id.to_owned();
        self.call(move |db| get(db, "messages", "id", &message_id))
            .await
    }

    /// The newest message a run wrote in this chat, or `None` when the run
    /// never persisted one. Answers the placeholder seed for a turn.
    pub async fn last_message_of_run(
        &self,
        chat_id: &str,
        run_id: &str,
    ) -> Result<Option<MessageRecord>> {
        let (chat_id, run_id) = (chat_id.to_owned(), run_id.to_owned());
        self.call(move |db| crate::session_ops::last_message_of_run(db, &chat_id, &run_id))
            .await
    }

    pub async fn messages(
        &self,
        chat_id: &str,
        include_inactive: bool,
    ) -> Result<Vec<MessageRecord>> {
        let chat_id = chat_id.to_owned();
        self.call(move |db| {
            // A chat that is gone (or never was) lists no messages; the
            // reference adapters answer with the empty listing, and callers
            // legitimately read trees of chats that were just deleted.
            let mut messages = chat_messages(db, &chat_id)?;
            messages.retain(|m| include_inactive || m.active);
            messages.sort_by_key(|m| m.order_key);
            Ok(messages)
        })
        .await
    }

    pub async fn activate_path(&self, message_id: &str) -> Result<Vec<MessageRecord>> {
        let message_id = message_id.to_owned();
        self.call(move |db| {
            let transaction = crate::transaction::atomic(db)?;
            let path = activate(&transaction, &message_id)?;
            transaction.commit()?;
            Ok(path)
        })
        .await
    }

    pub async fn search_messages(
        &self,
        query: &str,
        chat_id: Option<String>,
        limit: usize,
    ) -> Result<Vec<MessageSearchHit>> {
        // Early exits with zero database round-trips: an empty or
        // whitespace-only query (or one that sanitizes to nothing, `"***"`)
        // has no hit to find and must NOT degrade into a corpus scan, and a
        // zero limit can never return a hit. Neither even pays an actor job.
        let Some(match_query) = to_fts_query(query) else {
            return Ok(Vec::new());
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.call(move |db| {
            // The predicate IS the persistent FTS5 index: MATCH, the
            // `unicode61 remove_diacritics 2` tokenizer and bm25 ranking
            // are SQLite's own, exactly as the TypeScript adapters answered
            // with `message_search MATCH`. A hand-rolled predicate drifts
            // from the engine — LIKE-style substrings hit inside words the
            // tokenizer never produces, and a raw-token re-count scores a
            // diacritic-folded match at zero — so Rust only chooses the
            // query (`to_fts_query`), never evaluates one.
            //
            // The chat/visibility constraints run HERE, at query time, as a
            // filter over the join back to `messages` — where the adapter
            // keeps them, because `placeholder` and `internal` are metadata
            // keys rewritten AFTER indexing (a placeholder becomes a real
            // answer the moment its run finishes); an index that had decided
            // membership at insert time would keep every finished answer
            // permanently unfindable. Inactive branches stay searchable —
            // the tree ports' own contract — while archived, internal and
            // placeholder records never surface. `json_type(...) IS NOT
            // 'true'` is the exact counterpart of the old predicate's
            // `!= Some(Value::Bool(true))`: only a JSON `true` hides.
            //
            // Ordering is (rank, rank_index, id): the bm25 rank, then the
            // message's position in its chat, then its id — a TOTAL order
            // (`order_key` is unique per chat, `id` globally), so equal-rank
            // pages are stable across repeated calls and LIMIT pagination
            // can neither skip nor repeat a hit.
            let mut statement = db.prepare(
                "SELECT messages.record, bm25(message_search) \
                 FROM message_search \
                 JOIN messages ON messages.rowid = message_search.rowid \
                 WHERE message_search MATCH ?1 \
                   AND (?2 IS NULL OR messages.chat_id = ?2) \
                   AND json_type(messages.record, '$.archived') IS NOT 'true' \
                   AND json_type(messages.record, '$.metadata.internal') IS NOT 'true' \
                   AND json_type(messages.record, '$.metadata.placeholder') IS NOT 'true' \
                 ORDER BY bm25(message_search), messages.order_key, messages.id \
                 LIMIT ?3",
            )?;
            let rows = statement
                .query_map(params![match_query, chat_id, limit as i64], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            rows.into_iter()
                .map(|(record, rank)| {
                    Ok(MessageSearchHit {
                        message: serde_json::from_str(&record)?,
                        score: relevance_score(rank),
                    })
                })
                .collect()
        })
        .await
    }
}

/// The hit score, derived from SQLite's own bm25 rank rather than a re-count
/// of the query's raw tokens: bm25 is a "lower is better" REAL mirrored here
/// around zero at a fixed scale so a better hit scores higher. The ORDER BY
/// in [`SqliteStore::search_messages`] is the ranking contract; this number
/// is what bm25 said about the hit (the old substring re-count scored
/// "resume" over "résumé" at zero and counted "(2)" as a token the index
/// never held).
fn relevance_score(rank: f64) -> usize {
    (-rank * 1_000_000.0).round().clamp(0.0, usize::MAX as f64) as usize
}

/// The TypeScript `toFtsQuery`, verbatim in behaviour: FTS5's operator
/// characters never reach the engine from a search box. Quotes, `*` and `^`
/// are stripped (quotes FIRST, so nothing can break out of the quoting this
/// adds), parentheses become spaces, and every whitespace token is re-emitted
/// as a quoted phrase — juxtaposed phrases are FTS5's implicit AND, which is
/// what a person typing several words means. `None` when nothing survives;
/// callers answer with no hits.
fn to_fts_query(query: &str) -> Option<String> {
    let sanitized = query.replace(['"', '*', '^'], "").replace(['(', ')'], " ");
    let tokens = sanitized
        .split_whitespace()
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    if tokens.is_empty() {
        return None;
    }
    Some(
        tokens
            .iter()
            .map(|token| format!("\"{token}\""))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn sort_chats(chats: Vec<ChatRecord>) -> Result<Vec<ChatRecord>> {
    let mut keyed = chats
        .into_iter()
        .map(|chat| Ok((chat.updated_at.wire_text()?.into_owned(), chat)))
        .collect::<Result<Vec<_>>>()?;
    keyed.sort_by(|(left, _), (right, _)| right.cmp(left));
    Ok(keyed.into_iter().map(|(_, chat)| chat).collect())
}
