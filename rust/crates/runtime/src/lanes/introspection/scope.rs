//! The scope rule: which chats a call targets and whether it may run.

use agentkit_sessions::{ChatRecord, MessageRecord, SESSION_METADATA_KEY};
use agentkit_store::SqliteStore;
use serde_json::Value;

const MEMORY_METADATA_KEY: &str = "agentkit.memory";

pub(super) fn text_arg<'a>(input: &'a Value, snake: &str, camel: &str) -> Option<&'a str> {
    input[snake]
        .as_str()
        .or_else(|| input[camel].as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

pub(super) fn flag_arg(input: &Value, snake: &str, camel: &str) -> bool {
    input[snake]
        .as_bool()
        .or_else(|| input[camel].as_bool())
        .unwrap_or(false)
}

pub(super) fn project_id(chat: &ChatRecord) -> Option<&str> {
    chat.metadata[MEMORY_METADATA_KEY]["projectId"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

pub(super) fn workspace_root(chat: &ChatRecord) -> Option<&str> {
    chat.metadata[SESSION_METADATA_KEY]["workspace"]["root"]
        .as_str()
        .map(str::trim)
        .filter(|root| !root.is_empty())
}

/// A root without trailing slashes; a bare `/` stays itself.
fn root_key(root: &str) -> &str {
    match root.trim_end_matches('/') {
        "" => root,
        trimmed => trimmed,
    }
}

/// Whether two chats belong to one project. A host-named project id on
/// either chat decides: same only when both have it and it is equal. Only
/// when neither has one do equal workspace roots (trailing `/` ignored)
/// count. Anything else is a different project.
pub(super) fn same_project(a: &ChatRecord, b: &ChatRecord) -> bool {
    if a.id == b.id {
        return true;
    }
    match (project_id(a), project_id(b)) {
        (Some(left), Some(right)) => left == right,
        (Some(_), None) | (None, Some(_)) => false,
        (None, None) => matches!(
            (workspace_root(a), workspace_root(b)),
            (Some(left), Some(right)) if root_key(left) == root_key(right)
        ),
    }
}

pub(super) enum Problem {
    UnknownSession,
    UnknownMessage,
    Unavailable,
}

pub(super) enum Verdict {
    Allow,
    /// Other sessions of this project; a human decides.
    Ask(Vec<ChatRecord>),
    Refuse(String),
}

/// The scope rule: own session free, same project by approval, else never.
pub(super) fn judge(
    own_id: Option<&str>,
    own: Option<&ChatRecord>,
    targets: &[ChatRecord],
) -> Verdict {
    if targets.iter().all(|chat| Some(chat.id.as_str()) == own_id) {
        return Verdict::Allow;
    }
    let Some(own) = own else {
        return Verdict::Refuse("introspection_scope: there is no current session".into());
    };
    if let Some(stranger) = targets.iter().find(|chat| !same_project(own, chat)) {
        return Verdict::Refuse(format!(
            "introspection_scope: session {} is outside this project",
            stranger.id
        ));
    }
    let others = targets
        .iter()
        .filter(|chat| chat.id != own.id)
        .cloned()
        .collect();
    Verdict::Ask(others)
}

pub(super) async fn chat_of(store: &SqliteStore, id: &str) -> Result<ChatRecord, Problem> {
    match store.get_chat(id).await {
        Ok(Some(chat)) => Ok(chat),
        Ok(None) => Err(Problem::UnknownSession),
        Err(_) => Err(Problem::Unavailable),
    }
}

/// The chats a `session_search` call would search.
pub(super) async fn search_targets(
    store: &SqliteStore,
    own_id: &str,
    own: Option<&ChatRecord>,
    input: &Value,
) -> Result<Vec<ChatRecord>, Problem> {
    if let Some(id) = text_arg(input, "session_id", "sessionId") {
        let chat = chat_of(store, id).await?;
        if chat.archived && chat.id != own_id {
            return Err(Problem::UnknownSession);
        }
        return Ok(vec![chat]);
    }
    if input["scope"].as_str() != Some("project") {
        return Ok(vec![chat_of(store, own_id).await?]);
    }
    let own = own.ok_or(Problem::UnknownSession)?;
    let mut chats: Vec<ChatRecord> = store
        .list_chats(false)
        .await
        .map_err(|_| Problem::Unavailable)?
        .into_iter()
        .filter(|chat| chat.id != own.id && same_project(own, chat))
        .collect();
    chats.insert(0, own.clone());
    Ok(chats)
}

/// A readable message and its chat. Archived and placeholder messages and
/// system prompts are not part of a transcript.
pub(super) async fn read_target(
    store: &SqliteStore,
    own_id: Option<&str>,
    input: &Value,
) -> Result<(MessageRecord, ChatRecord), Problem> {
    let id = text_arg(input, "message_id", "messageId").ok_or(Problem::UnknownMessage)?;
    let message = match store.get_message(id).await {
        Ok(Some(message)) => message,
        Ok(None) => return Err(Problem::UnknownMessage),
        Err(_) => return Err(Problem::Unavailable),
    };
    if message.archived || message.role == "system" || message.metadata["placeholder"] == true {
        return Err(Problem::UnknownMessage);
    }
    let chat = chat_of(store, &message.chat_id)
        .await
        .map_err(|_| Problem::UnknownMessage)?;
    if chat.archived && own_id != Some(chat.id.as_str()) {
        return Err(Problem::UnknownMessage);
    }
    Ok((message, chat))
}
