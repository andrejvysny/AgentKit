//! Native MCP adapters using the official SDK, constrained to AgentKit's TS revisions.
mod backend;
mod bridge;
mod client;
mod client_request;
mod configuration;
mod confinement;
mod elicitation;
mod guards;
mod handler;
mod http_client;
mod json_boundary;
mod json_fields;
mod manager;
mod model_content;
mod oauth;
mod oauth_http;
mod oauth_redaction;
mod oauth_store;
mod repository;
mod server;
mod stdio_client;

pub use backend::{Backend, CatalogTool, Features, RpcId, SessionScope};
pub use bridge::{BridgeError, McpToolSet, aliases_are_one_step, resolve_original};
pub use client::{ClientOptions, McpClient, McpClientError};
pub use configuration::{
    McpConfigError, McpConfigLease, McpConfigRuntime, McpConfigSecrets, McpConfigurationService,
};
pub use confinement::{ConfinedStdio, StdioConfinement};
pub use elicitation::ElicitationHandler;
pub use http_client::McpHttpExecutor;
pub use manager::{
    ConfinedConnector, ConnectReport, ContributionReport, DefaultConnector, ManagerClock,
    McpClientManager, McpConnection, McpConnector, McpSecretResolver, Resilience, ServerConfig,
    SystemClock, ToolBinding, TransportConfig,
};
pub use model_content::{ModelContentCapabilities, ModelContentProjection, project_model_content};
pub use oauth::{ManagedOAuthOptions, ManagedOAuthProvider, OAuthBrowser, OAuthSecrets};
pub use repository::{
    McpConfigRepository, RepositoryFault, RepositoryIdentity, SettingWrite, SettingsCommit,
};
pub use rmcp::model;
pub use rmcp::transport::auth as oauth_protocol;
pub use rmcp::{ErrorData, RmcpError};
pub use server::{Authenticator, BearerAuth, McpServer, ServerOptions};

/// Frozen from @modelcontextprotocol/sdk 1.30.0 dist/esm/types.js.
pub const TS_PROTOCOL_VERSIONS: &[&str] = &[
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

fn protocol_versions() -> Vec<model::ProtocolVersion> {
    TS_PROTOCOL_VERSIONS
        .iter()
        .map(|version| {
            serde_json::from_value(serde_json::Value::String((*version).into()))
                .expect("frozen MCP protocol version")
        })
        .collect()
}
