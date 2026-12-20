use super::{
    history::DurableEvents,
    hooks::{AgentExecutorOptions, bounded},
};
use crate::*;
use agentkit_core::{ChatMessage, RunOptions, Terminal, ToolRegistry};
use agentkit_store::MessageInput;
use futures::StreamExt;
use std::collections::HashSet;
mod empty_after_tools;
mod intent;
mod length_rescue;
mod messages;
use empty_after_tools::{earlier_tool_calls, reply_is_empty, unanswered_after_tools};
use intent::INTENT_WITHOUT_ACTION_MESSAGE;
use messages::*;
#[derive(Clone)]
pub struct CorrectionConfig {
    pub max_passes: u32,
    pub include_user_request: bool,
}
impl Default for CorrectionConfig {
    fn default() -> Self {
        Self {
            max_passes: 3,
            include_user_request: true,
        }
    }
}
/// Provider error phrasings that mean "this endpoint or model takes no tools".
/// A generic 400/422 (chat-template error, bad parameter) is not among them.
pub const TOOLS_UNSUPPORTED_PHRASES: &[&str] = &[
    "tools unsupported",
    "tools are not supported",
    "tools is not supported",
    "tool use is not supported",
    "tool calling is not supported",
    "tool calls are not supported",
    "function calling is not supported",
    "does not support tools",
    "doesn't support tools",
    "does not support tool use",
    "does not support tool calling",
    "does not support function calling",
    "does not support function call",
    "enable-auto-tool-choice",
    "tool_choice is not supported",
];
/// Whether a failed pass says tools are unsupported: the explicit
/// `unsupported_tools` code, or a 400/422 whose message uses a known phrasing.
pub fn tools_unsupported_failure(code: Option<&str>, message: &str) -> bool {
    match code {
        Some("unsupported_tools") => true,
        Some("400" | "422") => {
            let lower = message.to_lowercase();
            TOOLS_UNSUPPORTED_PHRASES
                .iter()
                .any(|phrase| lower.contains(phrase))
        }
        _ => false,
    }
}
pub(super) struct ChatSession {
    pub context: ExecutionContext,
    pub options: AgentExecutorOptions,
    pub base: RunOptions,
    pub provider: Arc<super::hooks::PreparedProvider>,
    pub registry: Arc<ToolRegistry>,
    pub sink: Arc<DurableEvents>,
    pub anchor: String,
    pub system_prompt: Option<String>,
    /// The provider record or host settings explicitly mark tools as
    /// supported; a rejection then is never read as "no tools here".
    pub tools_declared_capable: bool,
    /// Set the instant a pass streams its `run.completed` terminal event.
    /// The core loop appends the final answer's messages and that event to
    /// the durable sink in ONE transaction (`sink.append_messages`), and the
    /// same event object flows through the event stream, so seeing it here
    /// is the authoritative witness that this attempt committed a final
    /// answer — no post-hoc bounded event scan can disagree, and no
    /// successful completion can be mistaken for an interrupt (the runner
    /// only parks while the task row is still `running`, which a committed
    /// and settled attempt never is).
    pub answer_committed: bool,
}
struct Pass {
    terminal: Terminal,
    suspended: bool,
    content: String,
    /// Calls made by this turn so far, not by this pass alone: every
    /// correction branch and the verification gate judge the whole turn,
    /// including calls from an earlier attempt that parked for approval.
    tool_calls: usize,
    failure: Option<ExecutionFailure>,
    messages: Vec<ChatMessage>,
    /// `run.completed`'s `finishReason`; `None` when the run never completed.
    finish_reason: Option<String>,
    iterations: u32,
    /// The run's last message is an assistant reply with no text and no
    /// tool calls. Read from the messages, not `content`: a completion event
    /// without `content` leaves `content` blank while the reply kept the
    /// streamed text.
    final_empty: bool,
    /// The pass offered tools (a tool-less re-ask did not).
    tools_offered: bool,
}
impl ChatSession {
    pub async fn execute(mut self) -> ChatResult<()> {
        match self.drive().await {
            Ok(pass) => {
                if self.context.suspension.lock().await.is_some() {
                    // A parked call is settled by the park itself: the
                    // anchor stays a placeholder (the answer finalizes it),
                    // and the attempt and lease already ended. Finalizing
                    // here would fight the park with a dead fence.
                    return Ok(());
                }
                if self.context.interruption.is_cancelled() {
                    // The loop stopped at a safe boundary on a durable
                    // interrupt: no final answer is owed, the anchor stays
                    // a placeholder, and the runner parks this attempt. If
                    // the final answer already committed — witnessed
                    // authoritatively by the terminal event flowing through
                    // the event stream, atomically with the answer's own
                    // messages — keep finalizing instead.
                    if !self.answer_committed {
                        return Ok(());
                    }
                }
                self.finish(&pass).await?;
                match pass.terminal {
                    Terminal::Completed => Ok(()),
                    Terminal::Cancelled => Err(ChatError::Cancelled),
                    Terminal::Failed => Err(pass
                        .failure
                        .unwrap_or_else(|| ExecutionFailure::new("provider run failed"))
                        .into()),
                }
            }
            Err(error) => {
                if matches!(error, ChatError::Cancelled) {
                    self.context
                        .emit("run.cancelled", json!({"reason":"aborted"}))
                        .await?;
                } else {
                    let message = error.to_string();
                    let code = error.failure_event_code();
                    self.context
                        .emit(
                            "run.failed",
                            json!({"errorCode":code,"errorMessage":message}),
                        )
                        .await?;
                }
                Err(error)
            }
        }
    }
    async fn drive(&mut self) -> ChatResult<Pass> {
        let initial = self.base.request.messages.clone();
        let earlier_calls = earlier_tool_calls(&self.base);
        let mut pass = self
            .run_pass(
                initial.clone(),
                self.registry.clone(),
                self.options.max_tool_iterations,
            )
            .await?;
        // The approved calls ran in that pass; every later pass clones
        // `base`, and must not dispatch them again.
        self.base.resume_calls.clear();
        pass.tool_calls += earlier_calls;
        if pass.suspended {
            return Ok(pass);
        }
        let mut passes = 1;
        if self.can_retry_chat_only(&pass) {
            passes += 1;
            let provider_error = pass
                .failure
                .as_ref()
                .map(|failure| failure.message.clone())
                .unwrap_or_default();
            self.boundary(
                passes,
                "chat_only",
                "The provider reported that tools are unsupported; re-asking without them.",
            )
            .await?;
            self.context
                .emit(
                    "run.warning",
                    json!({"code":"tool_less_retry","message":format!("Tools were removed for this retry because the provider said it does not support them: {provider_error}"),"pass":passes,"reason":"chat_only"}),
                )
                .await?;
            let messages = filter_tools(pass.messages.clone());
            pass = self
                .run_pass(messages, Arc::new(ToolRegistry::new()), 1)
                .await?;
        } else if self.length_rescue_due(&pass) {
            passes += 1;
            pass = self.length_rescue(pass, passes).await?;
            if self.output_exhausted(&pass) {
                return Err(ChatError::Failure(length_rescue::exhausted_failure()));
            }
        } else if pass.terminal == Terminal::Completed
            && pass.content.trim().is_empty()
            && pass.tool_calls == 0
        {
            passes += 1;
            self.boundary(passes,"empty_response","The model completed the turn without an answer; asking the original question once more.").await?;
            // The re-ask runs without tools (TU-02): say so, as the chat-only
            // retry does, so the loss of tools is never silent.
            if !self.registry.is_empty() {
                self.context
                    .emit(
                        "run.warning",
                        json!({"code":"tool_less_retry","message":"Tools were removed for this retry because the model returned an empty answer; it is asked once more without them.","pass":passes,"reason":"empty_response"}),
                    )
                    .await?;
            }
            let messages = if self.private() {
                self.followup(
                    &pass,
                    "Please provide an answer to the previous request.",
                    None,
                )
                .await?
            } else {
                filter_tools(initial.clone())
            };
            pass = self
                .run_pass(messages, Arc::new(ToolRegistry::new()), 1)
                .await?;
        } else if self.reask_after_tools_due(&pass) {
            passes += 1;
            pass = self.reask_after_tools(pass, passes).await?;
        }
        if pass.suspended {
            return Ok(pass);
        }
        if (pass.terminal != Terminal::Cancelled
            && pass.content.trim().is_empty()
            && pass.tool_calls == 0)
            || unanswered_after_tools(&pass)
        {
            self.context
                .emit(
                    "run.warning",
                    json!({"code":"empty_response","message":"The model returned no answer."}),
                )
                .await?;
        }
        let staged = self
            .registry
            .definitions()
            .into_iter()
            .map(|tool| tool.name)
            .collect::<HashSet<_>>();
        let emulated = !staged.is_empty()
            && pass.tool_calls == 0
            && looks_like_emulated_tool_call(&pass.content, &staged);
        if self.intent_without_action(&pass, &staged) && !emulated {
            self.context
                .emit(
                    "run.warning",
                    json!({"code":"intent_without_action","message":INTENT_WITHOUT_ACTION_MESSAGE}),
                )
                .await?;
        }
        if emulated {
            self.context
                .emit(
                    "run.warning",
                    json!({"code":"emulated_tool_call","message":EMULATED_TOOL_CALL_MESSAGE}),
                )
                .await?;
            self.context
                .store
                .append_message(
                    MessageInput {
                        chat_id: self.sink.chat_id.clone(),
                        run_id: Some(self.context.task.task_id.clone()),
                        role: "system".into(),
                        content: EMULATED_TOOL_CALL_MESSAGE.into(),
                        metadata: json!({"banner":"emulated_tool_call"}),
                        ..Default::default()
                    },
                    Some(self.context.fence.clone()),
                    self.context.runtime.now_ms(),
                )
                .await?;
        }
        if pass.terminal == Terminal::Completed
            && pass.tool_calls > 0
            && self.options.verification.is_some()
        {
            pass = self.verify(pass, passes, &initial).await?;
        }
        Ok(pass)
    }
    async fn run_pass(
        &mut self,
        messages: Vec<ChatMessage>,
        registry: Arc<ToolRegistry>,
        iterations: u32,
    ) -> ChatResult<Pass> {
        self.run_pass_from(messages, registry, iterations, None)
            .await
    }
    /// `turn_start` stands in for the turn's index when the kept options
    /// have none.
    async fn run_pass_from(
        &mut self,
        messages: Vec<ChatMessage>,
        registry: Arc<ToolRegistry>,
        iterations: u32,
        turn_start: Option<usize>,
    ) -> ChatResult<Pass> {
        self.context.check_cancelled()?;
        let mut options = self.base.clone();
        // The turn's index holds only in a transcript that extends the first
        // request (a private follow-up); a rebuilt one has its own turn.
        if !messages.starts_with(&self.base.request.messages) {
            options.turn_start = None;
        }
        options.turn_start = options.turn_start.or(turn_start);
        options.request.messages = messages.clone();
        options.first_seq = self
            .context
            .store
            .next_seq(&self.context.task.task_id)
            .await?;
        options.max_tool_iterations = iterations;
        let tools_offered = !registry.is_empty();
        let mut handle = agentkit_core::run_chat(options, self.provider.clone(), registry);
        let mut core_run =
            agentkit_governance::OwnedCoreRun::new(&self.context.store, handle.result);
        let mut content = String::new();
        let mut calls = HashSet::new();
        let mut failure = None;
        let mut finish_reason = None;
        while let Some(event) = handle.events.next().await {
            let event = serde_json::to_value(event).map_err(ChatError::Json)?;
            match event["type"].as_str() {
                Some("run.message.delta") => {
                    content.push_str(event["data"]["delta"].as_str().unwrap_or(""))
                }
                Some("run.message.completed") => {
                    content = event["data"]["content"].as_str().unwrap_or("").into()
                }
                Some("run.tool.requested") => {
                    if let Some(id) = event["data"]["toolCallId"].as_str() {
                        calls.insert(id.to_owned());
                    }
                }
                Some("run.completed") => {
                    // Authoritative: appended atomically with the answer's
                    // messages (see `answer_committed`).
                    self.answer_committed = true;
                    finish_reason = event["data"]["finishReason"].as_str().map(str::to_owned);
                }
                Some("run.failed") => {
                    failure = Some(ExecutionFailure {
                        code: event["data"]["errorCode"].as_str().map(str::to_owned),
                        ..ExecutionFailure::new(
                            event["data"]["errorMessage"]
                                .as_str()
                                .unwrap_or("provider run failed"),
                        )
                    });
                }
                _ => {}
            }
        }
        let result = core_run.result().await.map_err(ChatError::Worker)?;
        if let Some(state) = result.continuation {
            self.base.request.continuation = Some(state);
            self.base.request.continuation_required = true;
        }
        let final_empty = reply_is_empty(&result.appended_messages);
        // The pass's transcript is the core loop's own last view: a resumed
        // call's stand-in gave way to its real result.
        let mut transcript = messages;
        drop_superseded(&mut transcript, &result.appended_messages);
        if !self.base.resume_calls.is_empty() {
            // Every later pass extends this view and finds its turn in it.
            drop_superseded(&mut self.base.request.messages, &result.appended_messages);
        }
        transcript.extend(result.appended_messages);
        Ok(Pass {
            terminal: result.terminal,
            suspended: result.suspended,
            content,
            tool_calls: calls.len(),
            failure,
            messages: transcript,
            finish_reason,
            iterations: result.iterations,
            final_empty,
            tools_offered,
        })
    }
    /// Measure only (no re-ask): the final pass had tools, the turn called
    /// none, and its final reply, ended by the model, announces a next step.
    fn intent_without_action(&self, pass: &Pass, staged: &HashSet<String>) -> bool {
        pass.terminal == Terminal::Completed
            && !pass.suspended
            && pass.finish_reason.as_deref() == Some("stop")
            && !staged.is_empty()
            && pass.tools_offered
            && pass.tool_calls == 0
            && intent::announces_action(&pass.content)
    }
    fn can_retry_chat_only(&self, pass: &Pass) -> bool {
        pass.terminal == Terminal::Failed
            && !self.registry.is_empty()
            && pass.tool_calls == 0
            && !self.context.cancellation.is_cancelled()
            && !self.private()
            && !self.tools_declared_capable
            && pass.failure.as_ref().is_some_and(|failure| {
                tools_unsupported_failure(failure.code.as_deref(), &failure.message)
            })
    }
    fn private(&self) -> bool {
        self.base.request.continuation_scope.is_some()
    }
    async fn boundary(&self, pass: u32, reason: &str, message: &str) -> ChatResult<()> {
        if let Some(budget) = &self.base.request.budget {
            budget
                .consume(if reason == "correction" {
                    "correctionPasses"
                } else {
                    "retries"
                })
                .await
                .map_err(ChatError::Core)?;
        }
        self.context
            .emit(
                "run.warning",
                // The tool calls of earlier passes ran and stay part of the
                // turn; only the streamed text resets (`keepsToolWork`).
                json!({"code":"retry_pass","message":message,"pass":pass,"reason":reason,
                    "keepsToolWork":matches!(reason, "empty_after_tools" | "length_rescue" | "correction")}),
            )
            .await?;
        self.context
            .store
            .update_message(
                &self.anchor,
                Some("".into()),
                None,
                None,
                Some(self.context.fence.clone()),
                self.context.runtime.now_ms(),
            )
            .await?;
        Ok(())
    }
    async fn followup(
        &self,
        pass: &Pass,
        text: &str,
        correction: Option<u32>,
    ) -> ChatResult<Vec<ChatMessage>> {
        let mut messages = pass.messages.clone();
        messages.push(ChatMessage::text("user", text));
        let mut metadata = json!({"internal":true});
        if self.private() {
            metadata["canonicalProviderTurn"] = true.into();
        }
        if let Some(pass) = correction {
            metadata["correctionPass"] = pass.into();
        }
        self.context
            .store
            .append_message(
                MessageInput {
                    chat_id: self.sink.chat_id.clone(),
                    run_id: Some(self.context.task.task_id.clone()),
                    role: "user".into(),
                    content: text.into(),
                    metadata,
                    ..Default::default()
                },
                Some(self.context.fence.clone()),
                self.context.runtime.now_ms(),
            )
            .await?;
        Ok(messages)
    }
    async fn verify(
        &mut self,
        mut pass: Pass,
        passes: u32,
        initial: &[ChatMessage],
    ) -> ChatResult<Pass> {
        let Some(verification) = self.options.verification.clone() else {
            return Ok(pass);
        };
        let correction = self.options.correction.clone();
        let cap = correction
            .as_ref()
            .map_or(0, |config| config.max_passes.min(5));
        let mut previous = None;
        let mut index = 0;
        let mut last_report = None;
        loop {
            self.context.check_cancelled()?;
            let input = VerificationInput {
                context: self.context.clone(),
                final_content: pass.content.clone(),
                tool_call_count: pass.tool_calls,
                pass: index,
            };
            let report = bounded(
                verification.verify_optional(input),
                self.context.cancellation.clone(),
                self.options.hook_timeouts.verify_ms,
                "verify",
            )
            .await;
            self.context.check_cancelled()?;
            let report = match report {
                Ok(Some(report)) if ["pass", "partial"].contains(&report.status.as_str()) => report,
                Ok(None) => {
                    if correction.is_some() {
                        self.verification_event(index, "unavailable", &[]).await?;
                    }
                    break;
                }
                Ok(_) => return Err(ChatError::InvalidVerificationStatus),
                Err(error) if correction.is_none() => return Err(error),
                Err(_) => {
                    self.verification_event(index, "unavailable", &[]).await?;
                    break;
                }
            };
            if correction.is_some() {
                self.verification_event(index, &report.status, &report.deficiencies)
                    .await?;
            }
            let continue_pass = report.status == "partial"
                && !report.deficiencies.is_empty()
                && index < cap
                && previous.is_none_or(|count| report.deficiencies.len() < count);
            last_report = Some(report.clone());
            if pass.terminal != Terminal::Completed || !continue_pass {
                break;
            }
            previous = Some(report.deficiencies.len());
            index += 1;
            self.boundary(passes+index,"correction",&format!("Verification found {} unresolved item(s); correcting them (pass {index} of {cap}).",report.deficiencies.len())).await?;
            let write_back = write_back(&report.deficiencies);
            let mut messages = self.followup(&pass, &write_back, Some(index)).await?;
            if !self.private() {
                messages = correction_messages(
                    self.system_prompt.as_deref(),
                    if correction
                        .as_ref()
                        .is_some_and(|config| config.include_user_request)
                    {
                        last_user(initial)
                    } else {
                        None
                    },
                    &pass.content,
                    &write_back,
                );
            }
            let superseded = pass.content.clone();
            let turn_calls = pass.tool_calls;
            pass = self
                .run_pass(
                    messages,
                    self.registry.clone(),
                    self.options.max_tool_iterations,
                )
                .await?;
            pass.tool_calls += turn_calls;
            if pass.suspended {
                return Ok(pass);
            }
            if pass.content.trim().is_empty() {
                pass.content = superseded;
            }
            if pass.terminal != Terminal::Completed {
                break;
            }
        }
        if let Some(report) = last_report.filter(|report| report.status != "pass") {
            self.banner(&report).await?;
        }
        Ok(pass)
    }
    async fn verification_event(
        &self,
        pass: u32,
        status: &str,
        deficiencies: &[String],
    ) -> ChatResult<()> {
        self.context
            .emit(
                "run.verification",
                json!({"pass":pass,"status":status,"deficiencies":deficiencies}),
            )
            .await
            .map_err(Into::into)
    }
    async fn banner(&self, report: &VerificationReport) -> ChatResult<()> {
        let text = if report.deficiencies.is_empty() {
            "Verification did not pass, but reported no specific deficiency.".into()
        } else {
            format!(
                "Verification found {} unresolved item(s):\n{}",
                report.deficiencies.len(),
                report
                    .deficiencies
                    .iter()
                    .map(|line| format!("- {line}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        self.context
            .store
            .append_message(
                MessageInput {
                    chat_id: self.sink.chat_id.clone(),
                    run_id: Some(self.context.task.task_id.clone()),
                    role: "system".into(),
                    content: text.into(),
                    metadata: json!({"banner":"verification","status":report.status}),
                    ..Default::default()
                },
                Some(self.context.fence.clone()),
                self.context.runtime.now_ms(),
            )
            .await?;
        Ok(())
    }
    async fn finish(&self, pass: &Pass) -> ChatResult<()> {
        let mut metadata = self
            .context
            .store
            .get_message(&self.anchor)
            .await?
            .map(|message| message.metadata)
            .unwrap_or(json!({}));
        metadata["placeholder"] = false.into();
        if self.private() {
            metadata["canonicalProviderDisplay"] = true.into();
        }
        self.context
            .store
            .update_message(
                &self.anchor,
                Some(pass.content.clone().into()),
                Some(metadata),
                None,
                Some(self.context.fence.clone()),
                self.context.runtime.now_ms(),
            )
            .await?;
        Ok(())
    }
}
