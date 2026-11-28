//! Batched masking between the model requests of one pass (ADR 0034). A long
//! autonomous turn is one attempt, so masking at assembly alone never relieves
//! it. Each request the loop builds is checked against the trigger here; past
//! it, the history is assembled again from the store, masked through the same
//! durable record a later attempt applies, and the result is laid over the
//! request as an overlay replayed on every later request of the attempt.
use super::{
    compaction::Entry,
    context_budget::{self, ContextAssembly, ContextBudget},
    history, masking, rewrite,
};
use crate::{ChatError, ChatResult, ExecutionContext};
use agentkit_core::{
    ChatMessage, ChatRequest, OutputStore, PromptLayout, ProviderEvent, ToolDefinition,
};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Mutex;

/// What `execute_chat` knows of the attempt when it prepares the provider.
pub(super) struct Setup<'a> {
    pub session: bool,
    pub context: &'a ExecutionContext,
    pub chat_id: &'a str,
    pub anchor: &'a str,
    pub assembly: &'a ContextAssembly,
    pub budget: Option<&'a ContextBudget>,
    /// The frozen S1 manifest's tools: B counts them, as at assembly.
    pub tools: &'a [ToolDefinition],
    pub store: Option<&'a Arc<dyn OutputStore>>,
    pub reasoning_sent: bool,
}

pub(crate) struct Relief {
    context: ExecutionContext,
    chat_id: String,
    anchor: String,
    policy: history::HistoryPolicy,
    settings: masking::MaskSettings,
    budget: ContextBudget,
    tools: Vec<ToolDefinition>,
    store: Option<Arc<dyn OutputStore>>,
    reasoning_sent: bool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    armed: Option<Armed>,
    overlay: Vec<Patch>,
    /// The request estimate at the last run that rewrote nothing.
    fruitless: Option<u64>,
}

/// The attempt's history as it stands once compaction is done with it.
#[derive(Clone)]
struct Armed {
    revision: u64,
    summary_id: Option<String>,
    layout: PromptLayout,
}

/// One change to a request message, found by position and checked on every
/// replay by call id and by the bytes it replaces: a correction pass may
/// rebuild the transcript under the same indexes.
#[derive(Debug, PartialEq)]
enum Patch {
    Content {
        index: usize,
        call_id: String,
        from: Value,
        content: Value,
    },
    Reasoning {
        index: usize,
        call_id: String,
        from: Value,
    },
}

impl Relief {
    /// Session turns with masking on and a known window only.
    pub(super) fn new(setup: Setup<'_>) -> Option<Arc<Self>> {
        let settings = setup.assembly.masking;
        if !setup.session || !settings.enabled {
            return None;
        }
        Some(Arc::new(Self {
            context: setup.context.clone(),
            chat_id: setup.chat_id.to_owned(),
            anchor: setup.anchor.to_owned(),
            policy: setup.assembly.policy,
            settings,
            budget: setup.budget?.clone(),
            tools: setup.tools.to_vec(),
            store: setup.store.cloned(),
            reasoning_sent: setup.reasoning_sent,
            state: Mutex::new(State::default()),
        }))
    }

    /// From here on requests are the session's own: the compaction summarizer
    /// ran before, with the prefix revision and summary now final.
    pub(super) async fn arm(
        &self,
        revision: u64,
        summary_id: Option<String>,
        layout: PromptLayout,
    ) {
        self.state.lock().await.armed = Some(Armed {
            revision,
            summary_id,
            layout,
        });
    }

    /// Lays the overlay over `input` and, past the trigger, runs a batch. It
    /// never fails the request: on any error the request goes as it is. The
    /// events returned go out through the request stream.
    pub(crate) async fn apply(&self, input: &mut ChatRequest) -> Vec<ProviderEvent> {
        if !eligible(input) {
            return vec![];
        }
        let mut state = self.state.lock().await;
        let Some(armed) = state.armed.clone() else {
            return vec![];
        };
        replay(&state.overlay, &mut input.messages);
        let tokens: u64 = input
            .selected_content
            .iter()
            .chain(&input.messages)
            .map(context_budget::message_tokens)
            .sum();
        let budget = self.budget.message_budget(&self.tools);
        let retry_at = state.fruitless.map(|at| at.saturating_add(budget / 10));
        if tokens <= masking::scaled(budget, self.settings.trigger_ratio)
            || retry_at.is_some_and(|at| tokens < at)
        {
            return vec![];
        }
        let deferred = masking::Deferred::default();
        let relieved = self.relieve(&armed, &deferred, &input.messages).await;
        let mut events = deferred_events(deferred);
        // A run that failed leaves the request as it is; no warning code
        // says so, and the closed set is a wire contract.
        if let Ok(Some((overlay, data))) = relieved {
            state.overlay = overlay;
            state.fruitless = None;
            replay(&state.overlay, &mut input.messages);
            events.extend(data.map(|data| ProviderEvent::Event {
                kind: "context.cache_break".into(),
                data,
            }));
        } else {
            state.fruitless = Some(tokens);
        }
        events
    }

    /// Assembles and masks the history as `execute_chat` does; a batch
    /// commits its durable record. The new overlay and the break, when the
    /// batch rewrote the view.
    async fn relieve(
        &self,
        armed: &Armed,
        deferred: &masking::Deferred,
        messages: &[ChatMessage],
    ) -> ChatResult<Option<(Vec<Patch>, Option<Value>)>> {
        let store = &self.context.store;
        let records = store.messages(&self.chat_id, true).await?;
        let receipts = store
            .list_executions_by_chat(self.chat_id.clone())
            .await
            .map_err(ChatError::ReadReceipts)?;
        let mut entries = history::assemble_with_ids(
            records,
            usize::MAX,
            &self.anchor,
            &armed.layout,
            &receipts,
            &self.context.task.task_id,
            self.policy,
        );
        if !self.reasoning_sent {
            masking::strip_unsent_reasoning(&mut entries);
        }
        let before = entries.clone();
        let input = masking::Input {
            context: &self.context,
            chat_id: &self.chat_id,
            settings: self.settings,
            budget: Some(&self.budget),
            tools: &self.tools,
            store: self.store.as_ref(),
            reasoning_sent: self.reasoning_sent,
            deferred: Some(deferred),
        };
        let outcome = masking::apply(input, &mut entries).await?;
        if !outcome.rewrote() {
            return Ok(None);
        }
        let generation = rewrite::Generation::new(
            armed.revision,
            &outcome.applied,
            armed.summary_id.as_deref(),
        );
        let data =
            rewrite::in_pass_break(&self.context, &self.chat_id, &generation, &outcome).await?;
        Ok(Some((overlay(&before, &entries, messages), data)))
    }
}

/// Tool-less requests (the re-ask, the summarizer) and the provider
/// continuation lane, whose checkpoint replays the bytes it saved, stay as
/// the loop built them.
fn eligible(input: &ChatRequest) -> bool {
    !input.tools.is_empty()
        && input.continuation_scope.is_none()
        && input.continuation.is_none()
        && !input.continuation_required
}

/// The events masking held back. The invalidation report is left out: the
/// history does not change under stored records within a pass, so the
/// attempt's own assembly has already reported the same records.
fn deferred_events(deferred: masking::Deferred) -> Vec<ProviderEvent> {
    let held = deferred
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    held.into_iter()
        .filter(|(_, data)| {
            data["reason"] != "mask_invalidated" && data["code"] != "mask_invalidated"
        })
        .map(|(kind, data)| match kind.as_str() {
            "run.warning" => ProviderEvent::Warning {
                code: data["code"].as_str().unwrap_or_default().to_owned(),
                message: data["message"].as_str().unwrap_or_default().to_owned(),
            },
            _ => ProviderEvent::Event { kind, data },
        })
        .collect()
}

fn first_call(message: &ChatMessage) -> Option<&str> {
    message.tool_calls.first().map(|call| call.id.as_str())
}

fn reasoning(message: &ChatMessage) -> Option<&Value> {
    message
        .metadata
        .as_ref()?
        .get(agentkit_core::REASONING_METADATA_KEY)
}

/// Where the masked entries land in the request. Call ids repeat across runs
/// and request messages carry no store id, so an entry is matched from the
/// end: the n-th message with its call id counted from the end of the history
/// is the n-th such message from the end of the request. A match whose bytes
/// are neither the entry's old nor its new ones is skipped, never guessed.
fn overlay(before: &[Entry], after: &[Entry], messages: &[ChatMessage]) -> Vec<Patch> {
    let mut patches = vec![];
    for (at, ((old, _), (new, _))) in before.iter().zip(after).enumerate() {
        if new.role == "tool"
            && old.content != new.content
            && let Some(call_id) = new.tool_call_id.as_deref()
        {
            let same =
                |m: &ChatMessage| m.role == "tool" && m.tool_call_id.as_deref() == Some(call_id);
            if let Some(index) = target(after, at, messages, same)
                && (messages[index].content == old.content
                    || messages[index].content == new.content)
            {
                patches.push(Patch::Content {
                    index,
                    call_id: call_id.to_owned(),
                    from: old.content.clone(),
                    content: new.content.clone(),
                });
            }
        } else if new.role == "assistant"
            && reasoning(new).is_none()
            && let Some(from) = reasoning(old)
            && let Some(call_id) = first_call(new)
        {
            let same = |m: &ChatMessage| m.role == "assistant" && first_call(m) == Some(call_id);
            if let Some(index) = target(after, at, messages, same)
                && reasoning(&messages[index]).is_none_or(|text| text == from)
            {
                patches.push(Patch::Reasoning {
                    index,
                    call_id: call_id.to_owned(),
                    from: from.clone(),
                });
            }
        }
    }
    patches
}

/// The request message standing where `entries[at]` stands among the
/// messages `same` picks, counted from the end.
fn target(
    entries: &[Entry],
    at: usize,
    messages: &[ChatMessage],
    same: impl Fn(&ChatMessage) -> bool,
) -> Option<usize> {
    let rank = entries[at..]
        .iter()
        .filter(|(message, _)| same(message))
        .count();
    messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| same(message))
        .nth(rank.checked_sub(1)?)
        .map(|(index, _)| index)
}

/// Idempotent: the same overlay gives the same bytes on every request.
fn replay(overlay: &[Patch], messages: &mut [ChatMessage]) {
    for patch in overlay {
        match patch {
            Patch::Content {
                index,
                call_id,
                from,
                content,
            } => {
                if let Some(message) = messages.get_mut(*index)
                    && message.role == "tool"
                    && message.tool_call_id.as_deref() == Some(call_id.as_str())
                    && message.content == *from
                {
                    message.content = content.clone();
                }
            }
            Patch::Reasoning {
                index,
                call_id,
                from,
            } => {
                if let Some(message) = messages.get_mut(*index)
                    && message.role == "assistant"
                    && first_call(message) == Some(call_id.as_str())
                    && reasoning(message) == Some(from)
                {
                    masking::drop_reasoning(message);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
