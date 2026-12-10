//! A stdio server asked to run confined never runs unconfined: where the host
//! cannot enforce Seatbelt (every platform but macOS) it is refused before
//! anything is spawned, directly and through the manager.

use agentkit_mcp::*;
use async_trait::async_trait;
use std::{collections::BTreeMap, path::Path, sync::Arc};
use tokio_util::sync::CancellationToken;

struct NoSecrets;
#[async_trait]
impl McpSecretResolver for NoSecrets {
    async fn get(&self, _: &str) -> Result<Option<String>, McpClientError> {
        Ok(None)
    }
}

/// Counts connect attempts so a retry of the refusal would show.
struct Counting(ConfinedConnector, std::sync::atomic::AtomicUsize);
#[async_trait]
impl McpConnector for Counting {
    async fn connect_named(
        &self,
        alias: &str,
        transport: TransportConfig,
        options: ClientOptions,
        cancellation: CancellationToken,
    ) -> Result<Arc<dyn McpConnection>, McpClientError> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0
            .connect_named(alias, transport, options, cancellation)
            .await
    }
    async fn connect(
        &self,
        transport: TransportConfig,
        options: ClientOptions,
        cancellation: CancellationToken,
    ) -> Result<Arc<dyn McpConnection>, McpClientError> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.connect(transport, options, cancellation).await
    }
}

/// A server command that leaves `marker` behind if it ever starts.
fn marker_server(marker: &Path) -> (String, Vec<String>) {
    (
        "/bin/sh".to_owned(),
        vec![
            "-c".to_owned(),
            format!("touch '{}'; sleep 5", marker.display()),
        ],
    )
}

#[tokio::test]
async fn confined_stdio_is_refused_without_spawning_off_macos() {
    if cfg!(target_os = "macos") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let marker = outside.path().join("started");
    let (command, args) = marker_server(&marker);
    let result = McpClient::stdio_confined(
        &command,
        &args,
        &BTreeMap::new(),
        &StdioConfinement::Confined(ConfinedStdio::new(root.path())),
        ClientOptions::default(),
    )
    .await;
    assert!(matches!(result, Err(McpClientError::Confinement)));
    assert_eq!(McpClientError::Confinement.code(), "mcp_invalid_config");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!marker.exists(), "the refused server must never start");
}

#[tokio::test]
async fn confined_connector_refuses_through_the_manager_without_retrying() {
    if cfg!(target_os = "macos") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let marker = outside.path().join("started");
    let (command, args) = marker_server(&marker);
    let declaration: ServerConfig = serde_json::from_value(serde_json::json!({
        "alias": "docs",
        "transport": {"kind": "stdio", "command": command, "args": args},
    }))
    .unwrap();
    let connector = ConfinedConnector::new(
        BTreeMap::from([(
            "docs".to_owned(),
            StdioConfinement::Confined(ConfinedStdio::new(root.path())),
        )]),
        StdioConfinement::None,
    );
    assert_eq!(connector.confinement_for("other"), &StdioConfinement::None);
    let counting = Arc::new(Counting(connector, Default::default()));
    let manager = McpClientManager::with_ports(
        vec![declaration],
        Arc::new(NoSecrets),
        counting.clone(),
        Arc::new(SystemClock),
    )
    .unwrap();
    assert_eq!(
        manager.connect("docs", CancellationToken::new()).await,
        Err(McpClientError::Confinement)
    );
    assert_eq!(
        counting.1.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a confinement refusal is final, not a transient connect failure"
    );
    // Nor does it trip the circuit: the next attempt is refused for the
    // same reason, not hidden behind `CircuitOpen`.
    assert_eq!(
        manager.connect("docs", CancellationToken::new()).await,
        Err(McpClientError::Confinement)
    );
    assert_eq!(counting.1.load(std::sync::atomic::Ordering::SeqCst), 2);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!marker.exists(), "the refused server must never start");
    manager.dispose().await.unwrap();
}

#[tokio::test]
async fn confined_fallback_covers_aliases_without_an_entry() {
    if cfg!(target_os = "macos") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let marker = outside.path().join("started");
    let (command, args) = marker_server(&marker);
    let declaration: ServerConfig = serde_json::from_value(serde_json::json!({
        "alias": "unlisted",
        "transport": {"kind": "stdio", "command": command, "args": args},
    }))
    .unwrap();
    let manager = McpClientManager::with_ports(
        vec![declaration],
        Arc::new(NoSecrets),
        Arc::new(ConfinedConnector::new(
            BTreeMap::new(),
            StdioConfinement::Confined(ConfinedStdio::new(root.path())),
        )),
        Arc::new(SystemClock),
    )
    .unwrap();
    assert_eq!(
        manager.connect("unlisted", CancellationToken::new()).await,
        Err(McpClientError::Confinement)
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!marker.exists());
    manager.dispose().await.unwrap();
}
