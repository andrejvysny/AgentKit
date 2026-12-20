//! Per-turn context line (T4.4): the default [`TurnContextHook`] recommends
//! toolsets with the core `Recommender` over the session's toolset view,
//! ranked also by usage counted from `run.tool.record` events.
//!
//! The persisted turn context (roadmap 1.2, ADR 0036) lives in the
//! submodules: `attach` builds it once when a turn starts and stores it on
//! the user message, `render` formats it within its token budget, and
//! `state` records what the history already carries and queues delta notes.
pub(crate) mod attach;
mod render;
pub(crate) mod repair;
mod state;

pub use render::{OversizedItemSink, TURN_CONTEXT_BUDGET_TOKENS, TurnItem, TurnItemKind};
pub use state::{
    TURN_CONTEXT_METADATA_KEY, TurnNote, TurnNoteKind, append_turn_note, with_turn_note,
    without_turn_notes,
};

use crate::ChatResult;
use crate::{TurnContextHook, TurnContextInput};
use agentkit_contracts::AiRunToolRecordEventData;
use agentkit_core::{
    InMemoryUsage, META_TOOLSET, Recommender, ToolDefinition, ToolRegistry, UsageStore,
    docs_from_view, is_content_free_request, record_usage,
};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

/// Advises which toolsets look useful for the user's request. It only
/// writes one line; it never removes a tool. Usage is counted per chat.
#[derive(Default)]
pub struct ToolsetRecommendation {
    usage: Arc<InMemoryUsage>,
}

impl ToolsetRecommendation {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl TurnContextHook for ToolsetRecommendation {
    async fn line(&self, input: &TurnContextInput<'_>) -> Option<String> {
        // Only toolsets the session can call are ranked: the tools array and
        // the deferred catalog. The ones in the tools array are loaded.
        let callable: Vec<ToolDefinition> =
            input.tools.iter().chain(input.deferred).cloned().collect();
        let docs = docs_from_view(input.view, &callable);
        let request = if is_content_free_request(input.request) {
            input.previous_request?
        } else {
            input.request
        };
        if docs.is_empty() || request.trim().is_empty() {
            return None;
        }
        let loaded: Vec<String> = input
            .tools
            .iter()
            .map(|definition| input.view.id_of(definition))
            .filter(|id| id != META_TOOLSET)
            .collect();
        let store: Arc<dyn UsageStore> = self.usage.clone();
        Recommender::new(docs)
            .with_usage(store, input.chat_id)
            .recommend(request, &loaded)
            .line()
    }

    fn observe_tool_record(&self, chat_id: &str, record: &AiRunToolRecordEventData) {
        record_usage(self.usage.as_ref(), chat_id, record);
    }
}

fn user_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            // The persisted turn context is not what the user asked.
            .filter(|text| !agentkit_core::is_turn_context_text(text))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The hook's line as a note of the turn context, `None` when it has nothing
/// to say. The line is written once, when the turn starts, into the persisted
/// turn-context part, so the history replays it unchanged (INV-2); it never
/// enters the request per attempt.
pub(crate) async fn recommendation(
    hook: &dyn TurnContextHook,
    context: &crate::ExecutionContext,
    chat_id: &str,
    registry: &ToolRegistry,
    user: &agentkit_sessions::MessageRecord,
) -> ChatResult<Option<TurnNote>> {
    let request = user_text(&user.content);
    let previous = if is_content_free_request(&request) {
        // Advice only: a history that cannot be read degrades to no
        // predecessor (the hook then says nothing), never a failed turn.
        previous_request(context, chat_id, user)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    let tools = registry.definitions();
    // The frozen catalog knows the deferred tools and their toolsets.
    let (view, deferred) = match registry.catalog() {
        Some(catalog) => (
            catalog.toolsets().clone(),
            catalog
                .entries()
                .iter()
                .filter(|entry| entry.deferred && entry.available)
                .map(|entry| entry.definition.clone())
                .collect(),
        ),
        None => (registry.toolset_view(&tools, None), vec![]),
    };
    let input = TurnContextInput {
        chat_id,
        request: &request,
        previous_request: previous.as_deref(),
        tools: &tools,
        deferred: &deferred,
        view: &view,
    };
    let Some(line) = hook.line(&input).await.filter(|line| !line.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(TurnNote::new(
        TurnNoteKind::ToolsetRecommendation,
        None,
        &line,
    )))
}

/// Turns walked back for a content-free request's predecessor.
const PREVIOUS_REQUEST_HOPS: usize = 12;

/// The latest earlier typed user request on this turn's branch that names a
/// task. Host-written follow-ups (nudges, corrections: `internal`) are never
/// a request.
async fn previous_request(
    context: &crate::ExecutionContext,
    chat_id: &str,
    user: &agentkit_sessions::MessageRecord,
) -> ChatResult<Option<String>> {
    let mut parent = user.parent_message_id.clone();
    for _ in 0..PREVIOUS_REQUEST_HOPS {
        let Some(id) = parent else {
            return Ok(None);
        };
        let Some(message) = context.store.get_message(&id).await? else {
            return Ok(None);
        };
        if message.chat_id != chat_id {
            return Ok(None);
        }
        if message.role == "user" && message.metadata["internal"] != true {
            let text = user_text(&message.content);
            if !is_content_free_request(&text) {
                return Ok(Some(text));
            }
        }
        parent = message.parent_message_id;
    }
    Ok(None)
}
