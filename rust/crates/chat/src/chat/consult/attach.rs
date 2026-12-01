//! Joining the advisor to a turn (ADR 0042 §7, §9): read the frozen policy,
//! resolve the advisor's provider, add the tool and the prompt block, and
//! build the run's consultant.

use super::{AdvisorPolicy, ChatConsultant, executor_prompt_block, with_advisor_tool};
use crate::{AgentExecutorOptions, ChatError, ChatResult, ExecutionContext};
use agentkit_core::{ChatProvider, ConsultTriggers, Consultant, ToolRegistry};
use agentkit_sessions::read_session_descriptor;
use serde_json::json;
use std::sync::Arc;

/// The host metadata key of a subagent child session (written by
/// `agentkit-agents`, which depends on this crate, not the reverse).
const SUBAGENT_METADATA_KEY: &str = "agentkit.subagent";

/// A turn's advisor: the frozen policy and the advisor's provider.
pub(in crate::chat) type Advisor = (AdvisorPolicy, Arc<dyn ChatProvider>);

/// The turn the advisor joins. `fixed` is the executor's own binding,
/// `executor` the provider this turn resolved.
pub(in crate::chat) struct Turn<'a> {
    pub options: &'a AgentExecutorOptions,
    pub context: &'a ExecutionContext,
    pub chat_id: &'a str,
    pub fixed: &'a Arc<dyn ChatProvider>,
    pub executor: &'a Arc<dyn ChatProvider>,
}

impl<'a> Turn<'a> {
    pub fn of(
        options: &'a AgentExecutorOptions,
        context: &'a ExecutionContext,
        chat_id: &'a str,
        fixed: &'a Arc<dyn ChatProvider>,
        executor: &'a Arc<dyn ChatProvider>,
    ) -> Self {
        Self {
            options,
            context,
            chat_id,
            fixed,
            executor,
        }
    }
}

/// The registry with the advisor tool and the advisor, or the registry
/// unchanged when the turn has none, stages no tools, or the advisor cannot
/// run (reported).
pub(in crate::chat) async fn attach(
    turn: &Turn<'_>,
    registry: Arc<ToolRegistry>,
    stage_tools: bool,
) -> ChatResult<(Arc<ToolRegistry>, Option<Advisor>)> {
    if !stage_tools {
        return Ok((registry, None));
    }
    let Some(advisor) = resolve(turn).await? else {
        return Ok((registry, None));
    };
    match with_advisor_tool(registry) {
        Ok(registry) => Ok((registry, Some(advisor))),
        Err(registry) => {
            unavailable(
                turn.context,
                "the advisor tool could not join this turn's tools",
            )
            .await?;
            Ok((registry, None))
        }
    }
}

/// The S2 text with the advisor's prompt block appended.
pub(in crate::chat) fn with_prompt_block(
    base: Option<String>,
    advisor: Option<&Advisor>,
) -> Option<String> {
    let Some((policy, _)) = advisor else {
        return base;
    };
    let block = executor_prompt_block(policy.profile);
    Some(match base {
        Some(existing) if !existing.is_empty() => format!("{existing}\n\n{block}"),
        _ => block,
    })
}

pub(in crate::chat) fn triggers(advisor: Option<&Advisor>) -> ConsultTriggers {
    advisor
        .map(|(policy, _)| policy.triggers.clone())
        .unwrap_or_default()
}

pub(in crate::chat) fn consultant(
    advisor: Option<Advisor>,
    options: &AgentExecutorOptions,
    context: &ExecutionContext,
    chat_id: &str,
) -> Option<Arc<dyn Consultant>> {
    advisor.map(|(policy, provider)| {
        Arc::new(ChatConsultant {
            context: context.clone(),
            chat_id: chat_id.into(),
            provider,
            policy,
            usage: options.usage.clone(),
            usage_timeout_ms: options.hook_timeouts.usage_ms,
            guard: super::super::hooks::dispatch_guard(context, options.content_authority.clone()),
        }) as Arc<dyn Consultant>
    })
}

/// The frozen policy and its provider. The turn's own admission wins; a
/// session without one (a subagent child) uses the advisor its descriptor
/// inherited. A policy that cannot run is reported, never fatal.
async fn resolve(turn: &Turn<'_>) -> ChatResult<Option<Advisor>> {
    let context = turn.context;
    let inherited;
    let source = if context.task.payload.get("advisor").is_some() {
        &context.task.payload
    } else {
        // Only a subagent child inherits from its descriptor: a root
        // session's context is set by whoever created it, never by the
        // host's per-turn admission (consent, the off switch).
        inherited = context
            .store
            .get_chat(turn.chat_id)
            .await?
            .filter(|chat| chat.metadata.get(SUBAGENT_METADATA_KEY).is_some())
            .and_then(|chat| read_session_descriptor(&chat.metadata))
            .map(|descriptor| json!({"advisor": descriptor["context"]["advisor"].clone()}))
            .unwrap_or_default();
        &inherited
    };
    let policy = match AdvisorPolicy::from_payload(source) {
        Ok(Some(policy)) => policy,
        Ok(None) => return Ok(None),
        Err(error) => {
            context
                .emit(
                    "run.warning",
                    json!({"code":"advisor_config_invalid","message":format!(
                        "The advisor setting of this turn is invalid ({error}); the turn runs without it."
                    )}),
                )
                .await?;
            return Ok(None);
        }
    };
    match provider(turn, &policy).await {
        Ok(Some(provider)) => Ok(Some((policy, provider))),
        Ok(None) => {
            unavailable(context, "its provider is not available on this host").await?;
            Ok(None)
        }
        Err(ChatError::Cancelled) => Err(ChatError::Cancelled),
        Err(error) => {
            unavailable(
                context,
                &format!("its provider could not be resolved: {error}"),
            )
            .await?;
            Ok(None)
        }
    }
}

/// The advisor's provider: the host-resolved snapshot, else a registered
/// provider by id, else the executor's provider with the advisor's model.
async fn provider(
    turn: &Turn<'_>,
    policy: &AdvisorPolicy,
) -> ChatResult<Option<Arc<dyn ChatProvider>>> {
    let options = turn.options;
    match (&policy.provider_snapshot, &options.provider_factory) {
        (Some(snapshot), Some(factory)) => super::super::hooks::bounded(
            factory.resolve(snapshot, turn.context.cancellation.clone()),
            turn.context.cancellation.clone(),
            options.hook_timeouts.context_ms,
            "provider.resolve",
        )
        .await
        .map(Some),
        (Some(_), None) => Ok(None),
        (None, _) => Ok(match policy.provider_id.as_deref() {
            None => Some(turn.executor.clone()),
            Some(id) if id == turn.executor.id() => Some(turn.executor.clone()),
            Some(id) if id == turn.fixed.id() => Some(turn.fixed.clone()),
            Some(id) => options
                .providers
                .as_ref()
                .and_then(|registry| registry.get(id)),
        }),
    }
}

async fn unavailable(context: &ExecutionContext, reason: &str) -> ChatResult<()> {
    context
        .emit(
            "run.warning",
            json!({"code":"advisor_unavailable","message":format!(
                "The advisor cannot run ({reason}); the turn runs without it."
            )}),
        )
        .await
        .map_err(Into::into)
}
