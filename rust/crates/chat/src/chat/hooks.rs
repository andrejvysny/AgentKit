use crate::*;
use agentkit_core::{
    BudgetLimits, ChatMessage, ChatProvider, ChatRequest, CoreError, ProviderEvent, ProviderStream,
};
use agentkit_governance::{StaticToolContributor, stage_tools};
use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use serde::Deserialize;
use std::{collections::HashMap, future::Future, time::Duration};

/// Default model requests per chat turn (hardening H1.2, decision D3). The
/// earlier 4 ended multi-step turns without an answer and also capped every
/// session profile that asked for more.
const CHAT_REQUEST_LIMIT: u32 = 24;

#[derive(Clone)]
pub struct AgentExecutorOptions {
    pub context: Option<Arc<dyn ContextProvider>>,
    pub content_authority: Option<Arc<dyn ContentAuthority<StoreError>>>,
    pub attachments: Option<Arc<dyn AttachmentResolver>>,
    pub usage: Option<Arc<dyn UsageAuthorizer>>,
    pub provider_factory: Option<Arc<dyn ChatProviderFactory>>,
    /// Extra providers a durable payload's `providerId` may route to besides
    /// the executor's default; absent keeps the single-provider binding.
    pub providers: Option<Arc<crate::ProviderRegistry>>,
    pub verification: Option<Arc<dyn VerificationHook<agentkit_store::SqliteStore>>>,
    pub correction: Option<super::correction::CorrectionConfig>,
    pub tool_contributors: Vec<Arc<dyn ToolContributor>>,
    pub tool_guards: Vec<Arc<dyn ToolGuard>>,
    /// Session workspace `AGENTS.md` / `CLAUDE.md` injection (ADR 0017 part
    /// 1); absent, the feature is off, mirroring the TS host's
    /// `deps.projectInstructions`. The binding wires
    /// [`crate::FileProjectInstructions`].
    pub project_instructions: Option<Arc<dyn crate::ProjectInstructionsSource>>,
    /// The TS host's `untrustedProjectInstructions: "skip"`: an untrusted
    /// workspace skips loading entirely instead of injecting labelled text.
    pub skip_untrusted_project_instructions: bool,
    /// Exact-call remembering for approvable refusals (the coding pack's
    /// shell policy wires this); absent, every approvable call asks.
    pub standing: Option<Arc<dyn agentkit_governance::StandingApprovalPolicy>>,
    /// Delegation guidance appended to every session's resolved system
    /// prompt while subagents are enabled — the autonomous-delegation
    /// channel for BOTH Chat and Coding profiles. Consulted per turn so
    /// `configure_subagents` takes effect without rebuilding the executor.
    pub delegation_guidance: Option<Arc<dyn crate::DelegationGuidance>>,
    /// Where a session's core memory block (segment S4) comes from. Absent,
    /// the session has no S4 (roadmap 3.3).
    pub core_memory: Option<Arc<dyn crate::CoreMemorySource>>,
    /// Per-turn, user-side context line (T4.4 recommendations). Appended to
    /// the turn's user message only; absent, nothing is added.
    pub turn_context: Option<Arc<dyn crate::TurnContextHook>>,
    /// Write the current date (UTC, `YYYY-MM-DD`) into the turn context of a
    /// turn when it differs from the last date the session sent (roadmap
    /// 1.2). Off by default: the date is the one value that changes every
    /// day, so a host opts in.
    pub turn_context_date: bool,
    /// Where a selected item over the turn-context budget is kept so the
    /// placeholder can name a handle (output store, roadmap 2.1). Absent, the
    /// placeholder names the size only.
    pub turn_oversize: Option<Arc<dyn crate::OversizedItemSink>>,
    /// Core run-loop hooks (watchdog observation). Hosts that add hooks
    /// must keep them observational: a hook failure or timeout degrades to
    /// the run's warning path, never to a lost turn.
    pub run_hooks: Option<Arc<dyn agentkit_core::RunHooks>>,
    pub actor: Value,
    pub actor_id: Option<String>,
    pub hook_timeouts: ChatHookTimeouts,
    pub attachment_budgets: AttachmentBudgets,
    /// Explicit replay ceiling. Default preserves the full active transcript.
    pub history_limit: usize,
    /// Permit session summarization when context fills. Default false.
    pub auto_compaction: bool,
    /// Adopts pending core-memory changes into the session's frozen S4 when a
    /// compaction rewrites the history (roadmap 2.5, S4). Absent, nothing is
    /// adopted there.
    pub core_memory_refreeze: Option<Arc<dyn crate::CoreMemoryRefreeze>>,
    pub execution_budgets: BudgetLimits,
    /// Model requests one turn may make; a session profile can only lower
    /// it. Default 24.
    pub max_tool_iterations: u32,
    pub max_output_tokens: Option<u64>,
    /// The output tokens a length rescue pass may ask for, above the turn's
    /// initial allowance (`max_output_tokens`, the reply reserve). The raise
    /// stays within the window left after the prompt and, when the request's
    /// model profile states one, the model's output limit; without a known
    /// profile limit this ceiling and the window are the only bounds. The
    /// usage hook authorizes it like any request. Absent, the rescue keeps
    /// the initial allowance. Only a request that forwards an output limit
    /// is raised. Set or not, a rescue cut at the limit again before an
    /// answer or a tool call fails the run as `output_exhausted`.
    pub length_rescue_max_output_tokens: Option<u64>,
    pub max_tool_calls_per_iteration: usize,
    pub default_tool_timeout_ms: Option<u64>,
    /// Deferred tools (roadmap 2.3). Present, a session's first turn sends
    /// only the direct tools plus `tool_search`, `tool_describe` and
    /// `tool_call`, and lists the rest in the deferred catalog. The host
    /// supplies the profile's direct set here; absent, every tool is sent.
    pub tool_classification: Option<agentkit_core::Classification>,
    /// Emit one `run.tool.record` per finished tool call (TU-35). On by
    /// default; a host that cannot take the extra event turns it off.
    pub tool_call_records: bool,
    /// Run consecutive read-only tool calls of one response concurrently
    /// (at most four at a time; results keep the call order). On by default.
    pub parallel_read_tools: bool,
    /// Output store gate (roadmap 2.1, ADR 0034): a tool result larger than
    /// its inline limit is stored and the model reads a preview with a
    /// handle. Absent, results are bounded by the envelope's byte budget.
    pub output: Option<Arc<agentkit_core::OutputGate>>,
}
impl Default for AgentExecutorOptions {
    fn default() -> Self {
        Self {
            context: None,
            content_authority: None,
            attachments: None,
            usage: None,
            provider_factory: None,
            providers: None,
            verification: None,
            correction: None,
            tool_contributors: vec![],
            tool_guards: vec![],
            project_instructions: None,
            delegation_guidance: None,
            core_memory: None,
            turn_context: None,
            turn_context_date: false,
            turn_oversize: None,
            run_hooks: None,
            skip_untrusted_project_instructions: false,
            standing: None,
            actor: Value::Null,
            actor_id: None,
            hook_timeouts: ChatHookTimeouts::default(),
            attachment_budgets: AttachmentBudgets::default(),
            history_limit: usize::MAX,
            auto_compaction: false,
            core_memory_refreeze: None,
            execution_budgets: BudgetLimits::default(),
            max_tool_iterations: CHAT_REQUEST_LIMIT,
            max_output_tokens: None,
            length_rescue_max_output_tokens: None,
            max_tool_calls_per_iteration: 8,
            default_tool_timeout_ms: None,
            tool_classification: None,
            tool_call_records: true,
            parallel_read_tools: true,
            output: None,
        }
    }
}
#[derive(Clone)]
pub struct ChatHookTimeouts {
    pub context_ms: u64,
    pub attachments_ms: u64,
    pub usage_ms: u64,
    pub verify_ms: u64,
    pub contribute_ms: u64,
}
impl Default for ChatHookTimeouts {
    fn default() -> Self {
        Self {
            context_ms: 10_000,
            attachments_ms: 10_000,
            usage_ms: 10_000,
            verify_ms: 30_000,
            contribute_ms: 15_000,
        }
    }
}
#[derive(Clone)]
pub struct AttachmentBudgets {
    pub max_bytes_per_image: usize,
    pub max_total_bytes: usize,
    pub max_images: usize,
}
impl Default for AttachmentBudgets {
    fn default() -> Self {
        Self {
            max_bytes_per_image: 5 * 1024 * 1024,
            max_total_bytes: 20 * 1024 * 1024,
            max_images: 16,
        }
    }
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextSnapshot {
    #[serde(
        default,
        deserialize_with = "agentkit_contracts::deserialize_preserving"
    )]
    pub bindings: Vec<Value>,
    pub system_prompt: Option<String>,
}

pub(crate) async fn resolve_context(
    options: &AgentExecutorOptions,
    context: &ExecutionContext,
    chat_id: &str,
) -> ChatResult<ContextSnapshot> {
    let Some(provider) = &options.context else {
        return Ok(ContextSnapshot::default());
    };
    let input =
        json!({"chatId":chat_id,"runId":context.task.task_id,"scopeId":context.task.scope_id});
    let resolved = bounded(
        provider.resolve(input, context.cancellation.clone()),
        context.cancellation.clone(),
        options.hook_timeouts.context_ms,
        "context",
    )
    .await;
    match resolved {
        Ok(value) => {
            let snapshot: ContextSnapshot = serde_json::from_value(value)
                .map_err(|_| ChatError::InvalidContextProviderResult)?;
            for binding in &snapshot.bindings {
                agentkit_contracts::validate_schema("AiContextBindingSchema", binding)
                    .map_err(|_| ChatError::InvalidContextBinding)?;
            }
            Ok(snapshot)
        }
        Err(ChatError::HookTimeout(_)) => {
            context.emit("run.warning",json!({"code":"hook_timeout","message":"The context provider did not answer in time; this turn ran with no context bindings or system prompt."})).await?;
            Ok(ContextSnapshot::default())
        }
        Err(error) => Err(error),
    }
}
pub(crate) async fn bounded<T, E: Into<ChatError>>(
    future: impl Future<Output = Result<T, E>>,
    cancellation: CancellationToken,
    milliseconds: u64,
    hook: &str,
) -> ChatResult<T> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(ChatError::Cancelled),
        result = async {
            let result = if milliseconds == 0 {
                future.await
            } else {
                tokio::time::timeout(Duration::from_millis(milliseconds), future)
                    .await.map_err(|_| ChatError::HookTimeout(hook.to_owned()))?
            };
            result.map_err(Into::into)
        } => result,
    }
}
#[derive(Clone)]
pub(crate) struct PreparedProvider {
    pub inner: Arc<dyn ChatProvider>,
    pub options: AgentExecutorOptions,
    pub context: ExecutionContext,
    pub chat_id: String,
    pub budget: Option<super::context_budget::ContextBudget>,
    /// Session turns only: learns the estimate error from usage reports.
    pub calibration: Option<Arc<super::calibration::Tracker>>,
    /// Session turns only: batched masking between the model requests of a pass.
    pub relief: Option<Arc<super::relief::Relief>>,
    /// The request renders stored reasoning (`masking::reasoning_sent`).
    /// Otherwise the reasoning the loop keeps on its messages is taken off
    /// before anything measures the request: never sent, it is not counted.
    pub reasoning_sent: bool,
}
#[async_trait]
impl ChatProvider for PreparedProvider {
    fn supports_usage_cleanup(&self) -> bool {
        self.inner.supports_usage_cleanup()
    }
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn connection_identity(&self) -> Option<agentkit_core::ConnectionIdentity> {
        self.inner.connection_identity()
    }
    fn tracks_transport_requests(&self) -> bool {
        self.inner.tracks_transport_requests()
    }
    fn tool_lane(&self) -> agentkit_core::ToolLane {
        self.inner.tool_lane()
    }
    fn cache_capability(&self) -> agentkit_core::CacheCapability {
        self.inner.cache_capability()
    }
    fn stream_chat(
        &self,
        mut input: ChatRequest,
        cancellation: CancellationToken,
    ) -> ProviderStream {
        let provider = self.clone();
        input.request_guard = Some(Arc::new(ProviderRequestGuard {
            context: self.context.clone(),
            authority: self.options.content_authority.clone(),
            previous: input.request_guard.take(),
        }));
        if !self.reasoning_sent {
            input
                .messages
                .iter_mut()
                .for_each(super::masking::drop_reasoning);
        }
        Box::pin(
            futures::stream::once(async move {
                let (messages, warnings) = resolve_attachments(
                    &provider.options,
                    &provider.context,
                    &provider.chat_id,
                    input.messages,
                )
                .await
                .map_err(core_error)?;
                input.messages = messages;
                // Provider-declared defaults land BEFORE admission so the
                // budget clamp is the final word on the output cap: the
                // admitted request is the transmitted request (P1-F).
                provider.inner.apply_request_defaults(&mut input);
                let relieved = match &provider.relief {
                    Some(relief) => {
                        let pressure = provider.budget.as_ref().is_some_and(|budget| {
                            budget.relief_pressure(
                                &input,
                                provider.inner.allows_implicit_output_limit(),
                                provider.inner.tool_lane(),
                                provider.inner.id(),
                                provider
                                    .calibration
                                    .as_ref()
                                    .and_then(|tracker| tracker.latest_prompt()),
                            )
                        });
                        relief.apply(&mut input, pressure).await
                    }
                    None => vec![],
                };
                let warnings = futures::stream::iter(warnings.into_iter().chain(relieved).map(Ok));
                let admission = match admit(&provider, &mut input, &cancellation).await {
                    Ok(admission) => admission,
                    // A batch run above is committed: its break goes out ahead
                    // of the error, and the sink records its epoch with it.
                    Err(error) => {
                        return Ok(warnings
                            .chain(futures::stream::once(async { Err(error) }))
                            .left_stream());
                    }
                };
                let admitted = futures::stream::iter(admission.into_iter().map(|data| {
                    Ok(ProviderEvent::Event {
                        kind: "run.context.admitted".into(),
                        data,
                    })
                }));
                let dispatch = futures::stream::once(async move {
                    if let Some(guard) = &input.request_guard {
                        guard.check().await?;
                    }
                    if let Some(tracker) = &provider.calibration {
                        tracker
                            .note_estimate(super::context_budget::ContextBudget::estimate(&input));
                    }
                    Ok(provider.inner.stream_chat(input, cancellation))
                })
                .try_flatten();
                Ok(warnings.chain(admitted).chain(dispatch).right_stream())
            })
            .try_flatten(),
        )
    }
}
/// The context budget's admission, then the host's usage authorization.
async fn admit(
    provider: &PreparedProvider,
    input: &mut ChatRequest,
    cancellation: &CancellationToken,
) -> Result<Option<Value>, CoreError> {
    let admission = provider
        .budget
        .as_ref()
        .map(|budget| {
            budget.admit(
                input,
                provider.context.runtime.id(),
                provider.inner.allows_implicit_output_limit(),
                provider.inner.tool_lane(),
                provider.inner.id(),
                provider
                    .calibration
                    .as_ref()
                    .and_then(|tracker| tracker.latest_prompt()),
            )
        })
        .transpose()?;
    if let Some(usage) = &provider.options.usage {
        // Prompt text plus the tool definitions the provider will be
        // sent, and an output reserve for a call that reports no usage.
        let text = input
            .selected_content
            .iter()
            .chain(input.messages.iter())
            .map(|message| message_text(&message.content).encode_utf16().count())
            .sum::<usize>();
        let tools =
            serde_json::to_string(&input.tools).map_or(0, |json| json.encode_utf16().count());
        let estimate = (text + tools).div_ceil(4);
        let output = input.max_output_tokens.unwrap_or(1_024);
        let request = json!({"runId":input.run_id,"taskId":provider.context.task.task_id,"chatId":provider.chat_id,"providerId":provider.inner.id(),"model":input.model,"estimatedPromptTokens":estimate,"estimatedOutputTokens":output});
        bounded(
            usage.authorize(&input.run_id, &request),
            cancellation.clone(),
            provider.options.hook_timeouts.usage_ms,
            "usage.authorize",
        )
        .await
        .map_err(core_error)?;
    }
    if cancellation.is_cancelled() {
        return Err(CoreError::new("cancelled", "aborted"));
    }
    Ok(admission)
}
fn core_error(error: impl Into<ChatError>) -> CoreError {
    let error = error.into();
    if matches!(error, ChatError::Cancelled) {
        CoreError::new("cancelled", "aborted")
    } else {
        CoreError::new("host_hook_failed", &error.to_string())
    }
}
pub(crate) fn message_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.into();
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str().filter(|_| part["type"] == "text"))
        .collect::<Vec<_>>()
        .join("\n")
}
async fn resolve_attachments(
    options: &AgentExecutorOptions,
    context: &ExecutionContext,
    chat_id: &str,
    mut messages: Vec<ChatMessage>,
) -> ChatResult<(Vec<ChatMessage>, Vec<ProviderEvent>)> {
    let mut cache = HashMap::<String, Option<Value>>::new();
    let mut total = 0;
    let mut images = 0;
    let mut warnings = vec![];
    for message in &mut messages {
        let Some(input) = message.content.as_array() else {
            continue;
        };
        let mut parts = vec![];
        for part in input {
            if part["type"] != "image" || part["source"]["kind"] != "ref" {
                parts.push(part.clone());
                continue;
            }
            let reference = part["source"]["ref"]
                .as_str()
                .ok_or_else(|| ChatError::InvalidAttachmentReference)?;
            if !cache.contains_key(reference) {
                let resolved = resolve_one(options, context, chat_id, reference).await?;
                cache.insert(reference.into(), resolved);
            }
            let Some(source) = cache[reference].clone() else {
                let reason = if options.attachments.is_none() {
                    "no AttachmentResolver is wired."
                } else {
                    "the resolver has no bytes for it."
                };
                warnings.push(warning(
                    "attachment_unresolved",
                    &format!("Attachment \"{reference}\" was dropped from this pass: {reason}"),
                ));
                continue;
            };
            let bytes = source["base64"]
                .as_str()
                .map(str::len)
                .unwrap_or(0)
                .saturating_mul(3)
                / 4;
            if let Some(reason) = refusal(&options.attachment_budgets, bytes, total, images) {
                warnings.push(warning(
                    "attachment_budget_exceeded",
                    &format!("Attachment \"{reference}\" was dropped from this pass: {reason}"),
                ));
                continue;
            }
            total += bytes;
            images += 1;
            let mut resolved = part.clone();
            resolved["source"] = source;
            parts.push(resolved);
        }
        message.content = if parts.is_empty() {
            Value::String(String::new())
        } else {
            parts.into()
        };
    }
    Ok((messages, warnings))
}
async fn resolve_one(
    options: &AgentExecutorOptions,
    context: &ExecutionContext,
    chat_id: &str,
    reference: &str,
) -> ChatResult<Option<Value>> {
    let Some(resolver) = &options.attachments else {
        return Ok(None);
    };
    let scope = AttachmentResolveContext {
        chat_id: chat_id.into(),
    };
    let result = bounded(
        resolver.resolve(reference, &scope, context.cancellation.clone()),
        context.cancellation.clone(),
        options.hook_timeouts.attachments_ms,
        "attachments.resolve",
    )
    .await;
    let result = match result {
        Err(ChatError::HookTimeout(_)) => None,
        other => other?,
    };
    result
        .map(|resolved| {
            let value =
                json!({"kind":"data","mediaType":resolved.media_type,"base64":resolved.base64});
            agentkit_contracts::validate_schema("AiImageSourceSchema", &value)
                .map_err(|_| ChatError::InvalidResolvedAttachment)?;
            Ok(value)
        })
        .transpose()
}
fn warning(code: &str, message: &str) -> ProviderEvent {
    ProviderEvent::Warning {
        code: code.into(),
        message: message.into(),
    }
}
fn refusal(
    budget: &AttachmentBudgets,
    bytes: usize,
    total: usize,
    images: usize,
) -> Option<String> {
    if bytes > budget.max_bytes_per_image {
        Some(format!(
            "its {bytes} decoded bytes exceed the {}-byte per-image budget.",
            budget.max_bytes_per_image
        ))
    } else if total.saturating_add(bytes) > budget.max_total_bytes {
        Some(format!(
            "its {bytes} decoded bytes would push this pass past the {}-byte total budget ({total} already used).",
            budget.max_total_bytes
        ))
    } else if images >= budget.max_images {
        Some(format!(
            "this pass already carries its budgeted {} image(s).",
            budget.max_images
        ))
    } else {
        None
    }
}

pub(super) async fn stage_registry(
    options: &AgentExecutorOptions,
    context: &ExecutionContext,
    chat_id: &str,
    static_registry: Arc<agentkit_core::ToolRegistry>,
    bindings: &[Value],
    approvals: std::collections::HashMap<String, agentkit_governance::ApprovalGrant>,
) -> ChatResult<Arc<agentkit_core::ToolRegistry>> {
    // Every host-served mutation carries a durable execution receipt
    // (ADR 0020): the fast path wraps static write tools, the staged path
    // governs them inside `GuardedTool`. There is no receipt-free chat path.
    let durable = Arc::new(agentkit_governance::DurableExecution {
        context: context.clone(),
        chat_id: chat_id.into(),
        // Subagent coordination tools are `effect: read` for permission
        // purposes but still mutate durable state: they need receipts.
        is_mutating: Some(Arc::new(crate::is_mutating_subagent_tool)),
        approvals: Arc::new(approvals),
        standing: options.standing.clone(),
    });
    let contribution = || ToolContributionContext {
        chat_id: Some(chat_id.into()),
        run_id: context.task.task_id.clone(),
        scope_id: Some(context.task.scope_id.clone()),
        actor: options.actor.clone(),
        actor_id: options.actor_id.clone(),
        bindings: bindings.to_vec(),
        limits: agentkit_core::ToolLimits::default(),
        cancellation: context.cancellation.clone(),
        has_primary_binding: bindings
            .iter()
            .any(|binding| binding["role"] == "primary" && binding["status"] == "active"),
        timeout_ms: options.hook_timeouts.contribute_ms,
        durable: Some(durable.clone()),
    };
    if options.tool_contributors.is_empty() && options.tool_guards.is_empty() {
        return Ok(Arc::new(agentkit_governance::wrap_static_writes(
            &static_registry,
            durable.clone(),
            &contribution(),
        )));
    }
    let reads = Arc::new(StaticToolContributor::new(static_registry));
    for name in reads.skipped_write_names() {
        context.emit("run.warning",json!({"code":"tool_skipped","message":format!("Tool {name} was omitted: static write tools require a governed contributor.")})).await?;
    }
    let mut contributors = options.tool_contributors.clone();
    contributors.insert(0, reads);
    let mut staged = stage_tools(&contributors, &options.tool_guards, contribution()).await?;
    context.check_cancelled()?;
    // Guards decide at call time: a tool they hide stays in the offered
    // definitions and a call to it is refused (roadmap 1.3, CE-05). The
    // registry was just built, so this staging call holds its only handle.
    if let Some(registry) = Arc::get_mut(&mut staged.registry) {
        for tool in staged.withheld.drain(..) {
            registry.withhold_tool(tool.definition, &tool.reason);
        }
    }
    for failure in staged.failed {
        context.emit("run.warning",json!({"code":if failure.timed_out {"hook_timeout"} else {"tool_contributor_failed"},"message":format!("Tool contributor {} failed: {}.",failure.namespace,failure.reason)})).await?;
    }
    for name in staged.skipped {
        context.emit("run.warning",json!({"code":"tool_schema_invalid","message":format!("Tool {name} was omitted: invalid definition or schema.")})).await?;
    }
    Ok(staged.registry)
}

/// The dispatch check every provider request of the turn carries: the
/// attempt still holds its fence and its selected content is still granted.
/// The advisor's consult carries it too, since it sends the same transcript.
pub(super) fn dispatch_guard(
    context: &ExecutionContext,
    authority: Option<Arc<dyn ContentAuthority<StoreError>>>,
) -> Arc<dyn agentkit_core::DispatchGuard> {
    Arc::new(ProviderRequestGuard {
        context: context.clone(),
        authority,
        previous: None,
    })
}

struct ProviderRequestGuard {
    context: ExecutionContext,
    authority: Option<Arc<dyn ContentAuthority<StoreError>>>,
    previous: Option<Arc<dyn agentkit_core::DispatchGuard>>,
}
impl std::fmt::Debug for ProviderRequestGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderRequestGuard")
            .field("task_id", &self.context.task.task_id)
            .finish_non_exhaustive()
    }
}
#[async_trait]
impl agentkit_core::DispatchGuard for ProviderRequestGuard {
    async fn check(&self) -> Result<(), CoreError> {
        if let Some(previous) = &self.previous {
            previous.check().await?;
        }
        self.context.check_dispatch().await.map_err(core_error)?;
        agentkit_sessions::selected_messages(&self.context, self.authority.as_ref())
            .await
            .map_err(core_error)?;
        self.context.check_dispatch().await.map_err(core_error)
    }
    async fn authorize_effect(
        &self,
        request: &agentkit_core::EffectRequest,
    ) -> Result<(), CoreError> {
        self.check().await?;
        match &self.previous {
            Some(previous) => previous.authorize_effect(request).await,
            None => Ok(()),
        }
    }
    fn fence(&self) -> agentkit_core::DispatchFence {
        self.context.dispatch_guard().fence()
    }
}
