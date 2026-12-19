use crate::json_fields::JsonFields;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{
    ClientHandler, RoleClient, ServiceExt,
    model::*,
    service::{Peer, RunningService},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tokio::{process::Command, sync::Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct ClientOptions {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_tool_pages: usize,
    pub max_tools: usize,
    pub elicitation: Option<std::sync::Arc<dyn crate::ElicitationHandler>>,
    pub http_executor: Option<std::sync::Arc<dyn crate::McpHttpExecutor>>,
}
impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(5),
            max_tool_pages: 100,
            max_tools: 10_000,
            elicitation: None,
            http_executor: None,
        }
    }
}

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum McpClientError {
    #[error("MCP connection failed")]
    Connect,
    #[error("MCP request failed; delivery may be ambiguous")]
    Request,
    #[error("MCP deadline exceeded; delivery may be ambiguous")]
    Timeout,
    #[error("MCP operation cancelled; delivery may be ambiguous")]
    Cancelled,
    #[error("MCP client closed")]
    Closed,
    #[error("MCP pagination bound or repeated cursor")]
    Pagination,
    #[error("MCP negotiated unsupported protocol revision")]
    Protocol,
    #[error("MCP endpoint or transport configuration invalid")]
    Configuration,
    #[error("MCP transport disconnected; delivery may be ambiguous")]
    Disconnected,
    #[error("MCP connect circuit is open")]
    CircuitOpen,
    #[error("MCP secret reference is unavailable")]
    SecretMissing,
    #[error("MCP OAuth authorization required")]
    AuthRequired,
    #[error("MCP remote account lacks permission")]
    InvocationRefused,
    #[error("MCP reconnect attempts exhausted")]
    ReconnectExhausted,
    #[error("MCP dispatch authority revoked")]
    Authority,
    #[error("MCP tool arguments failed local schema validation")]
    InvalidArguments,
    /// The server was asked to run confined and this host cannot enforce the
    /// confinement, or its policy was refused. The server was not started.
    #[error("MCP stdio confinement is unavailable or its policy was refused")]
    Confinement,
    /// The peer's JSON-RPC error `message`, verbatim. Client error paths that
    /// surface this text to the host MUST redact resolved secret material
    /// first (see the manager session redactor); the message is server-echoed
    /// content and may contain any value the transport carried upstream.
    #[error("MCP remote error: {0}")]
    Remote(String),
}

impl McpClientError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Connect => "mcp_connect_failed",
            Self::Timeout => "mcp_request_timeout",
            Self::Cancelled => "mcp_request_aborted",
            Self::Closed | Self::Disconnected => "mcp_not_connected",
            // The wire keeps the existing code; the variant keeps the cause.
            Self::Configuration | Self::Confinement => "mcp_invalid_config",
            Self::CircuitOpen => "mcp_circuit_open",
            Self::SecretMissing => "mcp_secret_missing",
            Self::AuthRequired => "mcp_auth_required",
            Self::InvocationRefused => "mcp_invocation_refused",
            Self::ReconnectExhausted => "mcp_reconnect_exhausted",
            Self::Authority => "mcp_authority_revoked",
            Self::InvalidArguments => "mcp_invalid_arguments",
            _ => "mcp_remote_error",
        }
    }
}

pub(crate) struct FrozenClient {
    options: ClientOptions,
}
impl ClientHandler for FrozenClient {
    fn get_info(&self) -> ClientConfig {
        let mut capabilities = ClientCapabilities::default();
        if self.options.elicitation.is_some() {
            capabilities.elicitation = Some(
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::default())
                    .with_url(UrlElicitationCapability::default()),
            );
        }
        ClientConfig::new(
            capabilities,
            Implementation::new("agentkit-mcp-client", "0.1.0"),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
    }
    async fn create_elicitation(
        &self,
        params: ElicitRequestParams,
        context: rmcp::service::RequestContext<RoleClient>,
    ) -> Result<ElicitResult, rmcp::ErrorData> {
        let Some(handler) = &self.options.elicitation else {
            return Ok(ElicitResult::new(ElicitationAction::Decline));
        };
        let request = serde_json::to_value(params)
            .map(|value| crate::json_boundary::restore(&value))
            .map_err(|_| rmcp::ErrorData::invalid_params("Invalid MCP elicitation", None))?;
        let cancellation = context.ct.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        tokio::select! {
            biased;
            _ = context.ct.cancelled() => Ok(ElicitResult::new(ElicitationAction::Cancel)),
            result = tokio::time::timeout(self.options.request_timeout,
                handler.elicit(request.clone(), cancellation)) => {
                let result = result.map_err(|_| rmcp::ErrorData::internal_error("MCP elicitation timed out", None))??;
                crate::elicitation::validate_result(&request, result)
            }
        }
    }
}

pub struct McpClient {
    service: Mutex<Option<RunningService<RoleClient, FrozenClient>>>,
    options: ClientOptions,
    http_wire_guard: bool,
}

impl McpClient {
    /// Starts an unconfined stdio server; see [`Self::stdio_confined`].
    pub async fn stdio(
        executable: &str,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
        options: ClientOptions,
    ) -> Result<Self, McpClientError> {
        Self::stdio_confined(
            executable,
            arguments,
            environment,
            &crate::StdioConfinement::None,
            options,
        )
        .await
    }

    /// Starts a stdio server under `confinement`. A confined server that this
    /// host cannot confine fails with [`McpClientError::Confinement`] before
    /// anything is spawned; it never falls back to running unconfined.
    pub async fn stdio_confined(
        executable: &str,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
        confinement: &crate::StdioConfinement,
        options: ClientOptions,
    ) -> Result<Self, McpClientError> {
        let (program, arguments) =
            crate::confinement::invocation(executable, arguments, confinement)?;
        let mut command = Command::new(program);
        command
            .args(arguments)
            .env_clear()
            .envs(environment)
            .kill_on_drop(true);
        let transport = crate::stdio_client::JsonChild::spawn(&mut command)
            .map_err(|_| McpClientError::Connect)?;
        let handler = FrozenClient {
            options: options.clone(),
        };
        let service = tokio::time::timeout(options.connect_timeout, handler.serve(transport))
            .await
            .map_err(|_| McpClientError::Timeout)?
            .map_err(|_| McpClientError::Connect)?;
        Self::connected(service, options, false).await
    }

    pub async fn http(
        endpoint: &str,
        bearer_token: Option<&str>,
        options: ClientOptions,
    ) -> Result<Self, McpClientError> {
        Self::http_with_headers(endpoint, bearer_token, http::HeaderMap::new(), options).await
    }

    /// Headers contain resolved secrets only in memory; errors never quote them.
    pub async fn http_with_headers(
        endpoint: &str,
        bearer_token: Option<&str>,
        headers: http::HeaderMap,
        options: ClientOptions,
    ) -> Result<Self, McpClientError> {
        Self::http_inner(endpoint, bearer_token, headers, options, None).await
    }

    /// Interactive authorization occurs only on explicit connection. Resource
    /// requests may refresh credentials but never open a browser or replay a POST.
    pub async fn http_with_oauth(
        endpoint: &str,
        headers: http::HeaderMap,
        options: ClientOptions,
        oauth: std::sync::Arc<crate::ManagedOAuthProvider>,
    ) -> Result<Self, McpClientError> {
        if url::Url::parse(endpoint)
            .ok()
            .as_ref()
            .map(url::Url::as_str)
            != Some(oauth.resource_url())
            || headers.contains_key(http::header::AUTHORIZATION)
        {
            return Err(McpClientError::Configuration);
        }
        oauth.authorize().await?;
        Self::http_inner(endpoint, None, headers, options, Some(oauth)).await
    }

    async fn http_inner(
        endpoint: &str,
        bearer_token: Option<&str>,
        headers: http::HeaderMap,
        options: ClientOptions,
        oauth: Option<std::sync::Arc<crate::ManagedOAuthProvider>>,
    ) -> Result<Self, McpClientError> {
        validate_endpoint(endpoint)?;
        if bearer_token.is_some() && headers.contains_key(http::header::AUTHORIZATION)
            || [
                "host",
                "mcp-session-id",
                "last-event-id",
                "mcp-protocol-version",
                "content-type",
                "accept",
            ]
            .iter()
            .any(|name| headers.contains_key(*name))
        {
            return Err(McpClientError::Configuration);
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(options.connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| McpClientError::Connect)?;
        let mut config = StreamableHttpClientTransportConfig::with_uri(endpoint.to_owned())
            .reinit_on_expired_session(false)
            .max_sse_event_size(1_048_576)
            .custom_headers(
                headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
            );
        if let Some(token) = bearer_token {
            config = config.auth_header(token);
        }
        let transport = StreamableHttpClientTransport::with_client(
            crate::http_client::JsonHttpClient(client, oauth, options.http_executor.clone()),
            config,
        );
        let handler = FrozenClient {
            options: options.clone(),
        };
        let service = tokio::time::timeout(options.connect_timeout, handler.serve(transport))
            .await
            .map_err(|_| McpClientError::Timeout)?
            .map_err(|_| McpClientError::Connect)?;
        Self::connected(service, options, true).await
    }

    async fn connected(
        mut service: RunningService<RoleClient, FrozenClient>,
        options: ClientOptions,
        http_wire_guard: bool,
    ) -> Result<Self, McpClientError> {
        let valid = service.peer_info().is_some_and(|info| {
            crate::TS_PROTOCOL_VERSIONS.contains(&info.protocol_version.as_str())
        });
        if !valid {
            let _ = service.close_with_timeout(Duration::from_secs(5)).await;
            return Err(McpClientError::Protocol);
        }
        Ok(Self {
            service: Mutex::new(Some(service)),
            options,
            http_wire_guard,
        })
    }

    async fn peer(&self) -> Result<Peer<RoleClient>, McpClientError> {
        self.service
            .lock()
            .await
            .as_ref()
            .filter(|service| !service.is_closed())
            .map(|service| service.peer().clone())
            .ok_or(McpClientError::Closed)
    }

    pub async fn list_tools(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Vec<Tool>, McpClientError> {
        let peer = self.peer().await?;
        let mut cursor = None;
        let mut seen = BTreeSet::new();
        let mut tools = Vec::new();
        for _ in 0..self.options.max_tool_pages {
            let request =
                peer.list_tools(Some(PaginatedRequestParams::default().with_cursor(cursor)));
            let mut page = self.bounded(request, &cancellation).await?;
            page.map_json(crate::json_boundary::restore);
            tools.extend(page.tools);
            if tools.len() > self.options.max_tools {
                return Err(McpClientError::Pagination);
            }
            cursor = page.next_cursor;
            let Some(next) = cursor.as_ref() else {
                return Ok(tools);
            };
            if !seen.insert(next.clone()) {
                return Err(McpClientError::Pagination);
            }
        }
        Err(McpClientError::Pagination)
    }

    /// Never retries a call: timeout, disconnect and cancellation may hide effects.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: JsonObject,
        cancellation: CancellationToken,
    ) -> Result<CallToolResult, McpClientError> {
        self.call_tool_guarded(name, arguments, cancellation, None)
            .await
    }

    pub async fn call_tool_guarded(
        &self,
        name: &str,
        arguments: JsonObject,
        cancellation: CancellationToken,
        guard: Option<std::sync::Arc<dyn agentkit_core::DispatchGuard>>,
    ) -> Result<CallToolResult, McpClientError> {
        let peer = self.peer().await?;
        let arguments =
            agentkit_contracts::javascript_json_value(&serde_json::Value::Object(arguments))
                .as_object()
                .cloned()
                .expect("MCP arguments object");
        // HTTP must consult authority after its awaited OAuth token refresh.
        // Stdio has no intervening network preparation, so it checks here.
        if !self.http_wire_guard {
            crate::manager::check_dispatch(guard.clone(), &cancellation).await?;
        }
        let wire_guard = crate::client_request::WireDispatch::new(guard, cancellation.clone());
        let mut request = CallToolRequest::new(
            CallToolRequestParams::new(name.to_owned()).with_arguments(arguments),
        );
        request.extensions.insert(wire_guard.clone());
        let request = ClientRequest::CallToolRequest(request);
        let pending = self
            .bounded(
                peer.send_cancellable_request(
                    request,
                    rmcp::service::PeerRequestOptions::no_options(),
                ),
                &cancellation,
            )
            .await?;
        let mut pending = crate::client_request::Pending::new(pending);
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(McpClientError::Cancelled),
            result = tokio::time::timeout(self.options.request_timeout, &mut pending.handle().rx) => {
                result.map_err(|_| McpClientError::Timeout)
                    .and_then(|result| result.map_err(|_| McpClientError::Disconnected))
                    .and_then(|result| result.map_err(classify_request))
            }
        };
        if matches!(
            result,
            Err(McpClientError::Cancelled | McpClientError::Timeout)
        ) {
            pending.cancel().await;
        } else {
            pending.disarm();
        }
        if wire_guard.denied() {
            return Err(McpClientError::Authority);
        }
        let ServerResult::CallToolResult(mut result) = result? else {
            return Err(McpClientError::Request);
        };
        result.map_json(crate::json_boundary::restore);
        Ok(result)
    }

    async fn bounded<T>(
        &self,
        request: impl Future<Output = Result<T, rmcp::service::ServiceError>>,
        cancellation: &CancellationToken,
    ) -> Result<T, McpClientError> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(McpClientError::Cancelled),
            result = tokio::time::timeout(self.options.request_timeout, request) =>
                result.map_err(|_| McpClientError::Timeout)?.map_err(classify_request),
        }
    }

    pub async fn close(&self) -> Result<(), McpClientError> {
        let service = self.service.lock().await.take();
        if let Some(mut service) = service {
            let closed = service
                .close_with_timeout(Duration::from_secs(5))
                .await
                .map_err(|_| McpClientError::Request)?;
            if closed.is_none() {
                return Err(McpClientError::Timeout);
            }
        }
        Ok(())
    }
}

fn classify_request(error: rmcp::service::ServiceError) -> McpClientError {
    use rmcp::service::ServiceError;
    match error {
        ServiceError::TransportClosed | ServiceError::TransportSend(_) => {
            McpClientError::Disconnected
        }
        ServiceError::Timeout { .. } => McpClientError::Timeout,
        ServiceError::Cancelled { .. } => McpClientError::Cancelled,
        // The peer's own message travels on for the host; the manager session
        // redacts resolved secrets out of it before anything surfaces.
        ServiceError::McpError(error) => McpClientError::Remote(error.message.into_owned()),
        _ => McpClientError::Request,
    }
}

fn validate_endpoint(endpoint: &str) -> Result<(), McpClientError> {
    let url = url::Url::parse(endpoint).map_err(|_| McpClientError::Configuration)?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "https" || url.scheme() == "http" && local)
    {
        return Err(McpClientError::Configuration);
    }
    Ok(())
}
