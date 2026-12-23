use crate::{McpClientError, McpConnection, ToolBinding, model};
use agentkit_core::{CoreError, Tool, ToolContext, ToolDefinition, ToolResult};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("invalid MCP tool identity or alias")]
    Identity,
    #[error("MCP canonical or registry tool identity collision")]
    Collision,
    #[error(transparent)]
    Client(#[from] McpClientError),
}

/// Longest tool name model providers accept.
const MAX_PROJECTED_NAME: usize = 64;

pub struct McpToolSet {
    alias: String,
    aliases: BTreeMap<String, String>,
    client: Arc<dyn McpConnection>,
    read_only: bool,
    model_capabilities: crate::ModelContentCapabilities,
}
impl McpToolSet {
    pub fn new(
        alias: &str,
        aliases: BTreeMap<String, String>,
        client: Arc<dyn McpConnection>,
    ) -> Result<Self, BridgeError> {
        Self::with_read_only_inner(alias, aliases, client, false)
    }
    /// Host-side attestation that this server's tools are read-only. Remote
    /// annotations never influence `effect`; only this flag does.
    #[must_use]
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
    #[must_use]
    pub fn with_model_content_capabilities(
        mut self,
        capabilities: crate::ModelContentCapabilities,
    ) -> Self {
        self.model_capabilities = capabilities;
        self
    }
    fn with_read_only_inner(
        alias: &str,
        aliases: BTreeMap<String, String>,
        client: Arc<dyn McpConnection>,
        read_only: bool,
    ) -> Result<Self, BridgeError> {
        let alias = alias.trim();
        if !server_alias(alias) {
            return Err(BridgeError::Identity);
        }
        let mut targets = BTreeSet::new();
        let mut normalized = BTreeMap::new();
        for (original, replacement) in aliases {
            let original = original.trim().to_owned();
            let replacement = replacement.trim().to_owned();
            if !tool_name(&original) || !tool_name(&replacement) {
                return Err(BridgeError::Identity);
            }
            if !targets.insert(replacement.clone())
                || normalized.insert(original, replacement).is_some()
            {
                return Err(BridgeError::Collision);
            }
        }
        // The map must stay a set of ONE-STEP renames. If a replacement is
        // itself a renamed server name (`a -> b` alongside `b -> c`), then
        // `mcp.<alias>.b` denotes two different server tools depending on which
        // direction you consult: the projection reaches `a`, while a caller
        // addressing `b` reaches the rename chain. Dispatch resolves names
        // through the inverse map, so such a configuration is refused here
        // rather than routed by whichever map happens to be read first.
        if !aliases_are_one_step(&normalized) {
            return Err(BridgeError::Collision);
        }
        Ok(Self {
            alias: alias.into(),
            aliases: normalized,
            client,
            read_only,
            model_capabilities: crate::ModelContentCapabilities::default(),
        })
    }
    /// Validate the complete batch before returning any tool to a host registry.
    ///
    /// Every returned handle is pinned to the connection it was listed from
    /// ([`ToolBinding`]); a handle whose transport has since been replaced or
    /// reconnected fails at dispatch instead of reaching another generation's
    /// callback.
    pub async fn contribute(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Vec<Arc<dyn Tool>>, BridgeError> {
        // Capture the binding on both sides of the listing: a transport that
        // swapped underneath the list would make a catalogue of two servers'
        // tools, and no handle projected from it could be trusted.
        let before = self.client.binding();
        let listed = self.client.list_tools(cancellation).await?;
        let binding = self.client.binding();
        if before != binding {
            return Err(BridgeError::Client(McpClientError::Authority));
        }
        let mut names = BTreeSet::new();
        let mut canonical = BTreeSet::new();
        let mut result: Vec<Arc<dyn Tool>> = Vec::new();
        for tool in listed {
            let remote_name = tool.name.to_string();
            // One malformed remote name must not hide the server's other tools.
            let tool = match self.project(tool, binding) {
                Ok(tool) => tool,
                Err(BridgeError::Identity) => {
                    tracing::warn!(
                        alias = %self.alias,
                        tool = %remote_name,
                        "skipping MCP tool with an invalid or over-long name"
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            if !canonical.insert(tool.definition.capability.clone())
                || !names.insert(tool.definition.name.clone())
            {
                return Err(BridgeError::Collision);
            }
            result.push(Arc::new(tool));
        }
        Ok(result)
    }
    /// Also catch cross-server collisions before exposing any partial catalogue.
    pub async fn contribute_all(
        sets: &[Self],
        cancellation: CancellationToken,
    ) -> Result<Vec<Arc<dyn Tool>>, BridgeError> {
        let mut result = Vec::new();
        let mut names = BTreeSet::new();
        for set in sets {
            for tool in set.contribute(cancellation.clone()).await? {
                if !names.insert(tool.definition().name.clone()) {
                    return Err(BridgeError::Collision);
                }
                result.push(tool);
            }
        }
        Ok(result)
    }
    fn project(
        &self,
        tool: model::Tool,
        binding: Option<ToolBinding>,
    ) -> Result<RemoteTool, BridgeError> {
        let original = tool.name.trim();
        if !tool_name(original) {
            return Err(BridgeError::Identity);
        }
        let effective = self
            .aliases
            .get(original)
            .map(String::as_str)
            .unwrap_or(original);
        // The route back must land on exactly this tool: if the config renames
        // ANOTHER server tool onto this effective name, the two are
        // indistinguishable by canonical id and the whole batch is refused
        // rather than routed by whichever map is read first.
        if resolve_original(&self.aliases, effective) != Some(original) {
            return Err(BridgeError::Collision);
        }
        let canonical = format!("mcp.{}.{effective}", self.alias);
        if canonical.replace('.', "__").len() > MAX_PROJECTED_NAME {
            return Err(BridgeError::Identity);
        }
        // Remote annotations are DESCRIPTIVE ONLY: whatever `readOnlyHint` the
        // server claims, the contributed effect comes solely from the host's
        // own `readOnly` allowance for this server (AGENTKIT-56). The
        // annotation text may be surfaced as informational metadata but never
        // decides `effect`/`capability`.
        let definition = ToolDefinition {
            name: canonical.replace('.', "__"),
            version: "1.0.0".into(),
            effect: if self.read_only {
                "read".into()
            } else {
                "write".into()
            },
            capability: canonical,
            description: tool
                .description
                .map(|text| text.into_owned())
                .unwrap_or_else(|| format!("MCP tool {original} from {}", self.alias)),
            input_schema: Value::Object((*tool.input_schema).clone()),
            output_schema: None,
            timeout_ms: None,
            examples: vec![],
        };
        // Pre-compile the recorded input schema so every dispatch is gated
        // locally (the server side validates identically in handler.rs). A
        // schema the contracts compiler rejects cannot validate anything, so
        // the tool fails closed at execute instead of dispatching unchecked.
        let validator = agentkit_contracts::compile_tool_schema(&definition.input_schema).ok();
        Ok(RemoteTool {
            definition,
            validator,
            client: self.client.clone(),
            original: original.into(),
            alias: self.alias.clone(),
            binding,
            model_capabilities: self.model_capabilities,
        })
    }
}

struct RemoteTool {
    definition: ToolDefinition,
    validator: Option<agentkit_contracts::SchemaValidator>,
    client: Arc<dyn McpConnection>,
    original: String,
    alias: String,
    /// The connection this descriptor was listed from; dispatch is pinned to
    /// it. `None` only for a client that has no registrations at all.
    binding: Option<ToolBinding>,
    model_capabilities: crate::ModelContentCapabilities,
}
/// Preserve the existing single wire check while supplying the pinned tool
/// identity and argument digest to effect-aware host guards.
struct InvocationGuard {
    lease: Arc<dyn agentkit_core::DispatchGuard>,
    effect: agentkit_core::EffectRequest,
}

impl std::fmt::Debug for InvocationGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InvocationGuard").finish_non_exhaustive()
    }
}

#[async_trait]
impl agentkit_core::DispatchGuard for InvocationGuard {
    fn fence(&self) -> agentkit_core::DispatchFence {
        self.lease.fence()
    }
    async fn check(&self) -> Result<(), CoreError> {
        self.lease.authorize_effect(&self.effect).await
    }
}

#[async_trait]
impl Tool for RemoteTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn execute(&self, context: ToolContext, input: Value) -> Result<ToolResult, CoreError> {
        let arguments = input.as_object().cloned().unwrap_or_default();
        // Mirrors the frozen TS contributor order: validate the exact
        // arguments against the tool schema first, then require an exact
        // invocation authorization decision. Nothing leaves this process
        // unless both gates pass.
        let candidate = Value::Object(arguments.clone());
        let valid = self
            .validator
            .as_ref()
            .is_some_and(|validator| validator.is_valid(&candidate));
        if !valid {
            return Ok(self.failure(context, McpClientError::InvalidArguments));
        }
        // Missing guard fails closed: the client cannot attest authority on
        // its own, only the host's DispatchGuard can (core::DispatchGuard).
        let Some(lease) = context.dispatch_guard.clone() else {
            return Ok(self.failure(context, McpClientError::Authority));
        };
        use sha2::{Digest, Sha256};
        let invocation: Arc<dyn agentkit_core::DispatchGuard> = Arc::new(InvocationGuard {
            lease,
            effect: agentkit_core::EffectRequest {
                run_id: context.run_id.clone(),
                call_id: context.tool_call_id.clone(),
                action: self.original.clone(),
                effect: agentkit_core::ToolEffect::RemoteMutation,
                destination: self.alias.clone(),
                payload_sha256: Sha256::digest(candidate.to_string().as_bytes()).into(),
            },
        });
        // Pinned dispatch: the connection that answers is the one this
        // descriptor was listed from, never whichever transport the session
        // happens to hold now. An unbound client (no registrations) keeps the
        // guarded path.
        let result = match self.binding {
            Some(binding) => {
                self.client
                    .call_tool_bound(
                        binding,
                        &self.original,
                        arguments,
                        context.cancellation.clone(),
                        Some(invocation),
                    )
                    .await
            }
            None => {
                self.client
                    .call_tool_guarded(
                        &self.original,
                        arguments,
                        context.cancellation.clone(),
                        Some(invocation),
                    )
                    .await
            }
        };
        match result {
            Ok(result) => Ok(self.outcome(context, result)),
            Err(error) => Ok(self.failure(context, error)),
        }
    }
}
impl RemoteTool {
    fn outcome(&self, context: ToolContext, result: model::CallToolResult) -> ToolResult {
        let content = serde_json::to_value(result.content).unwrap_or_else(|_| json!([]));
        let mut texts = Vec::new();
        let mut non_text: Vec<String> = Vec::new();
        for part in content.as_array().into_iter().flatten() {
            match (part["type"].as_str(), part["text"].as_str()) {
                (Some("text"), Some(text)) => texts.push(text),
                (Some(kind), _) if !non_text.iter().any(|entry| entry == kind) => {
                    non_text.push(kind.into())
                }
                _ => {}
            }
        }
        let text = texts.join("\n");
        let projected = crate::project_model_content(
            &self.definition.capability,
            &self.alias,
            &self.original,
            content.as_array().map(Vec::as_slice).unwrap_or_default(),
            self.model_capabilities,
        );
        let is_error = result.is_error == Some(true);
        let message = if is_error && text.is_empty() {
            format!("MCP tool {} reported an error.", self.definition.capability)
        } else {
            if is_error {
                text.clone()
            } else {
                projected.text.clone()
            }
        };
        // With an output store in play, text over the gate's inline limit
        // goes whole to the store and the model reads a preview, so the
        // bridge does not cut it here (roadmap 2.1, ADR 0034). Anything the
        // gate will not store keeps the bridge's own byte cap.
        let in_play = context
            .metadata
            .get(agentkit_core::OUTPUT_STORE_METADATA_KEY)
            .and_then(Value::as_bool)
            == Some(true);
        let will_store = in_play
            && context
                .metadata
                .get(agentkit_core::OUTPUT_INLINE_LIMIT_METADATA_KEY)
                .and_then(Value::as_u64)
                .is_some_and(|limit| message.len() as u64 > limit);
        let (capped, truncated) = if will_store {
            (message.clone(), false)
        } else {
            truncate(&message, context.limits.max_bytes)
        };
        let mut data = json!({"canonicalId":self.definition.capability,"serverAlias":self.alias,"toolName":self.original,
            "text":text,"content":content,"nonTextTypes":non_text,"isError":is_error});
        let structured = result.structured_content.filter(Value::is_object);
        if let Some(structured) = &structured {
            data["structuredContent"] = structured.clone();
        }
        let mut model = if is_error {
            json!({"errorCode":"mcp_tool_error","errorMessage":capped,"retryable":false})
        } else {
            json!({"text":capped})
        };
        if !is_error && let Some(structured) = structured {
            model["structured"] = structured;
        }
        let mut warnings = Vec::new();
        if !is_error && !projected.unsupported.is_empty() {
            warnings.push(format!("MCP tool returned non-text content ({}); unsupported parts were not passed to the model.", projected.unsupported.join(", ")));
        }
        if !is_error && truncated {
            warnings.push(format!(
                "MCP tool result was truncated to {} bytes.",
                context.limits.max_bytes
            ));
        }
        ToolResult {
            ok: !is_error,
            data: Some(data),
            model_data: Some(model),
            summary: Some(if message.is_empty() {
                format!("{} returned no text.", self.definition.capability)
            } else {
                first_line(&message)
            }),
            status: (!is_error).then(|| "ok".into()),
            sources: if is_error { vec![] } else { projected.sources },
            warnings,
            truncated,
            limits: context.limits,

            model_content: (!is_error && !projected.attachments.is_empty())
                .then_some(projected.attachments),
        }
    }
    fn failure(&self, context: ToolContext, error: McpClientError) -> ToolResult {
        let code = error.code();
        let (message, truncated) = truncate(&error.to_string(), context.limits.max_bytes);
        let data = json!({"errorCode":code,"errorMessage":message,"retryable":false});
        ToolResult {
            ok: false,
            data: Some(data.clone()),
            model_data: Some(data),
            summary: Some(format!(
                "{} failed: {}",
                self.definition.capability,
                first_line(&message)
            )),
            status: None,
            sources: vec![],
            warnings: vec![message],
            truncated,
            limits: context.limits,

            model_content: None,
        }
    }
}
/// The server-side name an effective name addresses, or `None` when that name
/// is not one this server's projection can produce.
///
/// Projection sends `original` to `aliases[original] ?? original`; routing must
/// invert exactly that, so a name the config has RENAMED (`a` under
/// `a -> b`) is refused rather than reaching the callback whose canonical
/// identity is `mcp.<alias>.b`. Authorization and dispatch therefore decide on
/// the same `(name, alias)` tuple the bridge minted the descriptor from — every
/// consumer (the crate manager, the napi binding, a host's own router) inverts
/// through THIS function so no two of them can disagree.
pub fn resolve_original<'a>(
    aliases: &'a BTreeMap<String, String>,
    effective: &'a str,
) -> Option<&'a str> {
    if let Some((original, _)) = aliases
        .iter()
        .find(|(_, target)| target.as_str() == effective)
    {
        return Some(original);
    }
    (!aliases.contains_key(effective)).then_some(effective)
}
/// The one-step invariant `resolve_original` depends on, exposed for every
/// projection mirror (the napi binding projects its own descriptor cache):
/// a replacement must never itself be a renamed-away original (`a -> b`
/// alongside `b -> c`). Such a map makes `mcp.<alias>.b` denote two tools —
/// the forward map reaches `a`, an inverse lookup reaches the chain — so it
/// must be refused wherever descriptors are minted, not merely where the
/// crate's own [`McpToolSet`] is constructed.
#[must_use]
pub fn aliases_are_one_step(aliases: &BTreeMap<String, String>) -> bool {
    !aliases
        .iter()
        .any(|(original, replacement)| original != replacement && aliases.contains_key(replacement))
}
pub(crate) fn server_alias(value: &str) -> bool {
    value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}
pub(crate) fn tool_name(value: &str) -> bool {
    value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value.split('.').all(|segment| {
            !segment.is_empty()
                && segment.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'_' | b'-')
                })
        })
}
fn truncate(value: &str, max: usize) -> (String, bool) {
    const MARKER: &str = "\n[...truncated]";
    if value.len() <= max {
        return (value.into(), false);
    }
    if max <= MARKER.len() {
        return (MARKER[..max].into(), true);
    }
    let mut end = max - MARKER.len();
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}{MARKER}", &value[..end]), true)
}
fn first_line(value: &str) -> String {
    let line = value.lines().next().unwrap_or_default();
    if line.chars().count() <= 200 {
        line.into()
    } else {
        format!("{}…", line.chars().take(199).collect::<String>())
    }
}
