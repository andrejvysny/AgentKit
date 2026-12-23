use async_trait::async_trait;
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{pin::Pin, sync::Arc};
use tokio_util::sync::CancellationToken;

/// Provider usage with unknown counters omitted. Output excludes reasoning.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_uncached: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_short: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_long: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    pub provider_raw: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub role: String,
    #[serde(deserialize_with = "agentkit_contracts::deserialize_preserving")]
    pub content: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "agentkit_contracts::deserialize_preserving")]
    pub metadata: Option<Map<String, Value>>,
}
impl ChatMessage {
    pub fn text(role: &str, content: &str) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            name: None,
            tool_call_id: None,
            tool_calls: vec![],
            metadata: None,
        }
    }

    /// True for the synthesized `tool_result_missing` failure the host's
    /// history reconciliation injects when a persisted declaration has no
    /// result. Once the run itself answers the call (approved resume,
    /// replay), this fabricated failure is superseded evidence and must
    /// not sit beside the real result.
    pub fn is_synthetic_missing(&self) -> bool {
        let code = |value: &Value| {
            value
                .get("data")
                .and_then(|data| data.get("errorCode"))
                .and_then(Value::as_str)
                == Some(TOOL_RESULT_MISSING_CODE)
        };
        self.role == "tool"
            && match &self.content {
                Value::String(text) => serde_json::from_str::<Value>(text)
                    .ok()
                    .is_some_and(|value| code(&value)),
                value => code(value),
            }
    }
}

/// Marker code carried by the synthesized "missing tool result" record
/// (see [`ChatMessage::is_synthetic_missing`]).
pub const TOOL_RESULT_MISSING_CODE: &str = "tool_result_missing";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: String,
    pub version: String,
    pub effect: String,
    pub capability: String,
    pub description: String,
    #[serde(deserialize_with = "agentkit_contracts::deserialize_preserving")]
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "agentkit_contracts::deserialize_preserving")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Example calls as registry data: each entry is a complete, valid
    /// argument object for this tool. Lint checks them against the schema.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<Value>,
}

/// A rule between two or more parameters that the JSON schema cannot
/// express. Listed here so the rule has a checker and a teaching error
/// instead of living only in prose.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolConstraint {
    /// Stable identifier of the rule, returned by the checker.
    pub code: String,
    /// The parameters the rule relates.
    pub params: Vec<String>,
    /// The rule in one sentence.
    pub rule: String,
    /// What the model reads when the rule is broken: what happened, why,
    /// and the next step.
    pub teaching_error: String,
    /// A call that breaks the rule; lint runs the checker on it.
    pub violating_example: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolLimits {
    pub profile: String,
    pub max_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_items: Option<usize>,
}
impl Default for ToolLimits {
    fn default() -> Self {
        Self {
            profile: "small".into(),
            max_bytes: 16384,
            max_items: Some(50),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "agentkit_contracts::deserialize_preserving")]
    pub data: Option<Value>,
    #[serde(deserialize_with = "agentkit_contracts::deserialize_preserving")]
    pub sources: Vec<Value>,
    pub warnings: Vec<String>,
    pub truncated: bool,
    pub limits: ToolLimits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "agentkit_contracts::deserialize_preserving")]
    pub model_data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Model-visible attachments (image/audio/text parts). Preserved into
    /// the model-facing envelope verbatim (under the byte budget) so live
    /// requests and replayed stores both expand them at request time —
    /// the frozen `buildEnvelope`/`expandToolResultContent` pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_content: Option<Vec<Value>>,
}

impl ToolResult {
    /// Converts host values before entering the executor's JSON-only result channel.
    pub fn serialize_data<T: Serialize>(tool_name: &str, value: &T) -> Result<Value, CoreError> {
        serde_json::to_value(value).map_err(|error| {
            CoreError::new(
                "result_unserializable",
                &format!(
                    "Tool {tool_name} produced a result that could not be serialized: {error}"
                ),
            )
        })
    }
}

#[derive(Clone, Debug)]
pub struct ToolContext {
    pub run_id: String,
    /// Stable identity of the model's logical tool call. Hosts bind durable
    /// execution receipts to it; it never changes across attempts.
    pub tool_call_id: Option<String>,
    /// Durable execution attempt this call runs under, from the task lease.
    pub attempt_id: Option<String>,
    pub chat_id: Option<String>,
    pub scope_id: Option<String>,
    pub user_id: Option<String>,
    pub bindings: Vec<Value>,
    pub limits: ToolLimits,
    pub cancellation: CancellationToken,
    /// Durable hosts supply authority; standalone calls have no task lease.
    pub dispatch_guard: Option<Arc<dyn crate::DispatchGuard>>,
    pub metadata: Map<String, Value>,
    /// Filled by a tool that must wait for a human instead of answering;
    /// `None` in hosts that cannot park (the tool must then deny).
    pub suspension: Option<Arc<SuspendSlot>>,
}

impl ToolContext {
    /// The deterministic request id for this call (`hreq:<run>:<call>`):
    /// the same logical request across attempts and retries.
    pub fn waiting_request_id(&self) -> String {
        format!(
            "hreq:{}:{}",
            self.run_id,
            self.tool_call_id.as_deref().unwrap_or("")
        )
    }
    /// Ask a human and park the run. False when this host cannot park: the
    /// tool must then produce its own refusal, never a silent success.
    pub fn request_human(&self, request: HumanRequestSpec) -> bool {
        match &self.suspension {
            Some(slot) => {
                slot.set(request);
                true
            }
            None => false,
        }
    }
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct CoreError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}
impl CoreError {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
        }
    }
    pub fn responses(code: &str) -> Self {
        // Mirrors the TypeScript diagnostic contract
        // (responses-errors.ts): `service_unavailable` is the only error
        // carrying `retryable: true`.
        let mut error = Self::new(code, &format!("Responses provider failed: {code}"));
        error.retryable = code == "service_unavailable";
        error
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn definition(&self) -> &ToolDefinition;
    /// True only when this tool owns a non-default argument preparer.
    fn prepares_arguments(&self) -> bool {
        false
    }
    /// Canonicalises tool-owned input before durable request events, approval
    /// previews and dispatch. Implementations must not perform effects here;
    /// this hook is only for materialising data already present in the
    /// same-run visible context. Tools that do not need preparation keep the
    /// supplied value unchanged.
    async fn prepare_arguments(
        &self,
        _context: ToolContext,
        input: Value,
    ) -> Result<Value, CoreError> {
        Ok(input)
    }
    /// The schema of this tool's arguments after [`Tool::prepare_arguments`],
    /// when that canonical form differs from the schema the model is
    /// offered. The model only ever sees `definition().input_schema`;
    /// validation accepts arguments that match either schema.
    fn prepared_input_schema(&self) -> Option<Value> {
        None
    }
    /// Effect-relevant context this tool executes inside (workspace root,
    /// sandbox/network policy, runner selection, …). Durable execution
    /// binds it into the execution-context fingerprint so a recorded
    /// result can only be replayed for the SAME execution environment.
    /// `None` contributes an empty object; tools with no ambient effect
    /// context keep the default.
    fn effect_context(&self) -> Option<Value> {
        None
    }
    /// Trusted native commands opt in only when they can distinguish a
    /// refusal before OS spawn from an uncertain effect. Host completion
    /// may retain this proof after the awaiting caller is dropped.
    fn records_command_start(&self) -> bool {
        false
    }
    /// Durably-recorded executions must leave an audit row for EVERY
    /// terminal outcome, including the refusals raised before the body:
    /// when the pre-execution schema validation rejects the arguments,
    /// wrappers that own a durable execution receipt get the chance to
    /// record the refusal themselves (the same completed-receipt shape an
    /// executor refusal takes). The outcome the model sees is unchanged;
    /// this is the audit sink, so the default records nothing.
    async fn record_schema_refusal(&self, _context: &ToolContext, _args: &Value, _message: &str) {}
    /// Whether this tool asks to be sent every turn or listed in the deferred
    /// catalog (roadmap 2.3). A host's direct set overrides it; wrappers
    /// forward it.
    fn loading(&self) -> crate::ToolLoading {
        crate::ToolLoading::Direct
    }
    /// The id of the toolset this tool belongs to (T4.1). A toolset's own
    /// member list is the other way to declare it; this one wins. Wrappers
    /// forward it.
    fn toolset(&self) -> Option<&str> {
        None
    }
    /// Parameter names this tool accepted before a rename, as
    /// `(alias, canonical)`. The registry hands them to the call pipeline so
    /// old calls keep working for one release.
    fn arg_aliases(&self) -> Vec<(String, String)> {
        vec![]
    }
    /// Cross-parameter rules the schema cannot express (lint rule L8).
    fn constraints(&self) -> Vec<ToolConstraint> {
        vec![]
    }
    /// The code of the first constraint `input` breaks, if any.
    fn check_constraints(&self, _input: &Value) -> Option<String> {
        None
    }
    /// Numeric inputs follow JavaScript binary64 semantics. Overflow remains a
    /// numeric node; `agentkit_contracts::javascript_number` reads its infinity.
    async fn execute(&self, context: ToolContext, input: Value) -> Result<ToolResult, CoreError>;
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Minimal,
    Low,
    Medium,
    High,
}

/// Public reasoning summaries requested from the Responses API
/// (`reasoning.summary`). Without one, OpenAI streams no
/// `response.reasoning_summary_text.delta` and a long reasoning phase is
/// silent. `Off` omits the parameter. Other protocols ignore it.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningSummary {
    #[default]
    Auto,
    Concise,
    Detailed,
    Off,
}

#[derive(Clone, Default)]
pub struct ChatRequest {
    pub run_id: String,
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Responses lane only. A provider that rejects the summary parameter is
    /// retried once without it and remembered per provider and model.
    pub reasoning_summary: ReasoningSummary,
    /// Selected managed instructions travel outside the durable transcript.
    pub selected_content: Vec<ChatMessage>,
    /// Admission digest includes selected revisions, resolved text, and host authority.
    pub content_binding_digest: Option<String>,
    /// Recheck after all awaited provider preparation, immediately before network dispatch.
    pub request_guard: Option<Arc<dyn crate::DispatchGuard>>,
    pub max_output_tokens: Option<u64>,
    pub continuation: Option<Value>,
    pub continuation_scope: Option<ContinuationScope>,
    pub continuation_required: bool,
    pub budget: Option<Arc<crate::ExecutionBudget>>,
    pub continuation_store: Option<Arc<dyn ContinuationStore>>,
    pub runtime: Option<Arc<dyn crate::Runtime>>,
    /// The session's frozen model profile (T2.2). Transports apply its
    /// sampling, effort channel, message rules and recovery; `None` keeps
    /// the request exactly as the caller built it.
    pub profile: Option<Arc<agentkit_contracts::AiModelToolProfile>>,
    /// The host asked for thinking off. The profile's `off` level decides
    /// what that means for the model.
    pub reasoning_off: bool,
    /// What the caller wants `tool_choice` to be; the profile may downgrade it.
    pub tool_choice: crate::ToolChoice,
    /// What the provider's cache strategy planned for this request (CE-07).
    /// `None` sends no cache field; a transport applies it verbatim.
    pub cache: Option<crate::CacheDirectives>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContinuationScope {
    pub chat_id: String,
    pub branch_id: String,
}

#[derive(Clone, Debug)]
pub enum ProviderEvent {
    Started,
    Delta(String),
    Completed {
        content: String,
        tool_calls: Vec<ToolCall>,
        finish_reason: String,
    },
    ToolRequested(ToolCall),
    Warning {
        code: String,
        message: String,
    },
    Usage(Value),
    Continuation(Value),
    Activity,
    /// A tool call is being streamed and is not complete yet: `id` is the
    /// call id `run.tool.requested` will carry, `args_bytes` the UTF-8 bytes
    /// of arguments received so far. Providers (built-in or external) may
    /// emit it on every argument fragment; the run loop persists it as
    /// `run.tool.preparing`, first sight immediately and then throttled per
    /// call. Informational only: it never authorizes or starts the tool and
    /// counts as provider activity for the idle watchdog.
    ToolCallProgress {
        id: String,
        name: String,
        args_bytes: u64,
    },
    RequestStarted,
    RetryBackoff(Arc<tokio::sync::Notify>),
    Event {
        kind: String,
        data: Value,
    },
}
pub type ProviderStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent, CoreError>> + Send>>;

#[async_trait]
pub trait ChatProvider: Send + Sync {
    /// Whether the host may add an output limit when the caller omitted one.
    fn allows_implicit_output_limit(&self) -> bool {
        true
    }
    /// Fill provider-declared request defaults (sampling parameters, output
    /// cap) onto a request BEFORE context admission. Admission clamps what
    /// is here, so a provider option can only ever lower the budget, never
    /// raise it — the admitted request is the transmitted request, and no
    /// later layer may override token limits. An absent field gets the
    /// provider's default; a value the request already carries is kept.
    fn apply_request_defaults(&self, _input: &mut ChatRequest) {}
    /// After cancellation, polling may report billing but must never dispatch work.
    fn supports_usage_cleanup(&self) -> bool {
        false
    }
    fn connection_identity(&self) -> Option<crate::ConnectionIdentity> {
        None
    }
    fn tracks_transport_requests(&self) -> bool {
        false
    }
    /// The wire protocol this provider speaks; it picks the tool dialect of
    /// a profile that has one per lane. Chat Completions unless overridden.
    fn tool_lane(&self) -> crate::ToolLane {
        crate::ToolLane::ChatCompletions
    }
    /// How this provider caches prompts; the host plans [`ChatRequest::cache`]
    /// from it. Unknown providers get no cache fields.
    fn cache_capability(&self) -> crate::CacheCapability {
        crate::CacheCapability::None
    }
    fn id(&self) -> &str;
    fn stream_chat(&self, input: ChatRequest, cancellation: CancellationToken) -> ProviderStream;
    async fn list_models(&self, _cancellation: CancellationToken) -> Result<Vec<Value>, CoreError> {
        Ok(vec![])
    }
}

#[async_trait]
pub trait ContinuationStore: Send + Sync {
    async fn save(&self, state: Value) -> Result<(), CoreError>;
}

#[async_trait]
pub trait RunEventSink: Send + Sync {
    async fn append(&self, event: &agentkit_contracts::AiRunEvent) -> Result<(), CoreError>;
    async fn append_messages(
        &self,
        event: &agentkit_contracts::AiRunEvent,
        _messages: &[ChatMessage],
    ) -> Result<(), CoreError> {
        self.append(event).await
    }
}

#[async_trait]
pub trait RunHooks: Send + Sync {
    fn indexes(&self, name: &str) -> Vec<usize>;
    async fn call(
        &self,
        name: &str,
        index: usize,
        context: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value, CoreError>;
}

/// A tool's typed request to park the run until a human answers. The host
/// persists it as the durable human-request record of the parked turn
/// (ADR 0016 §2); nothing about this decision is inferred from result text.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HumanRequestSpec {
    /// Deterministic request id (`hreq:<taskId>:<toolCallId>`); the store's
    /// idempotency key across attempts and retries.
    pub request_id: String,
    /// The request record's content: `kind` (`input` | `approval`),
    /// `toolName`, `argsSha256`, `prompt`, optional `standing` for
    /// exact-call remembering.
    #[serde(deserialize_with = "agentkit_contracts::deserialize_preserving")]
    pub content: Value,
    /// Digest of `content`; how a replayed answer is told from a conflict.
    pub content_hash: String,
    /// ISO-8601 expiry; `None` never expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// The one-shot channel a tool uses to hand the run its human request.
/// Filling it suspends the run at the tool boundary instead of recording a
/// result for the call.
#[derive(Debug, Default)]
pub struct SuspendSlot {
    request: std::sync::Mutex<Option<HumanRequestSpec>>,
}

impl SuspendSlot {
    /// Called by the tool; the first request wins, later ones are ignored
    /// because the run stops at the first.
    pub fn set(&self, request: HumanRequestSpec) {
        let mut slot = self
            .request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some(request);
        }
    }
    pub(crate) fn take(&self) -> Option<HumanRequestSpec> {
        self.request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

/// The host's park authority: called once the run has durably recorded its
/// `run.waiting` event. The host commits the parked turn (status, attempt,
/// lease, request record) here; returning `Err` fails the run honestly.
#[async_trait]
pub trait SuspendSink: Send + Sync {
    async fn park(&self, request: &HumanRequestSpec, tool_call_id: &str) -> Result<(), CoreError>;
}

/// One steer the host offers the run at a tool boundary (ADR 0016 §3):
/// the durable input's id and the user message it places.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteeringItem {
    pub input_id: String,
    pub message: ChatMessage,
}

/// The host's pending steers for this run. The loop polls ONLY at a tool
/// boundary; a source that throws or hangs costs the run nothing — the steers
/// stay pending with the host and become follow-ups at settlement.
#[async_trait]
pub trait SteeringSource: Send + Sync {
    async fn pending(&self) -> Vec<SteeringItem>;
    async fn pending_context(
        &self,
        _run_id: &str,
        _step: u32,
    ) -> Result<Vec<SteeringItem>, CoreError> {
        Ok(self.pending().await)
    }
}
