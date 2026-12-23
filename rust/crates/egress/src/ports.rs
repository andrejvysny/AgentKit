//! What the proxy needs from its host: name resolution, outbound TCP and a
//! clock. Injected so tests can stand in for the network; the address rule
//! (`agentkit_kernel::is_blocked`) is applied by the proxy between the two
//! and cannot be replaced.

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use agentkit_kernel::{Runtime, SystemRuntime};
use async_trait::async_trait;
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

const SYSTEM_LOOKUP_LIMIT: usize = 16;

/// Resolves a host name on the host side (NET-3). Never asked for an IP
/// literal. The answer is filtered by the proxy before any address is used;
/// the port always comes from the grant.
#[async_trait]
pub trait Resolver: Send + Sync {
    /// Every address of `host`, in preference order. `host` is a fully
    /// qualified name written without its trailing dot (a normalised
    /// [`crate::Target`] host): resolve it as is, never relative to a
    /// search domain, or a grant could reach a name nobody granted.
    async fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>>;
}

/// Resolution through the operating system (`getaddrinfo`), always of the
/// absolute name (`host.`), so `resolv.conf` search domains never apply.
#[derive(Debug, Clone)]
pub struct SystemResolver {
    // All proxies using the same host ports share a bounded resolver.
    slots: Arc<Semaphore>,
}

impl Default for SystemResolver {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(SYSTEM_LOOKUP_LIMIT)),
        }
    }
}

#[async_trait]
impl Resolver for SystemResolver {
    async fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        let name = absolute(host);
        let permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| io::Error::other("system resolver unavailable"))?;
        // Keep the permit in a detached task. Dropping the caller's future on
        // timeout must not free capacity while lookup_host's blocking system
        // lookup is still running.
        spawn_with_lookup_permit(permit, async move {
            let addrs = tokio::net::lookup_host((name.as_str(), 0)).await?;
            Ok(addrs.map(|addr| addr.ip()).collect())
        })
        .await
        .map_err(|error| io::Error::other(format!("system resolver task failed: {error}")))?
    }
}

fn spawn_with_lookup_permit<F>(
    permit: tokio::sync::OwnedSemaphorePermit,
    lookup: F,
) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(async move {
        let _permit = permit;
        lookup.await
    })
}

/// `host` with exactly one trailing dot: the absolute form of the name.
fn absolute(host: &str) -> String {
    format!("{}.", host.strip_suffix('.').unwrap_or(host))
}

/// Opens the upstream TCP connection. Only ever called with an address
/// that passed the public-address rule and the granted port.
#[async_trait]
pub trait Connector: Send + Sync {
    /// Connect to `addr`.
    async fn connect(&self, addr: SocketAddr) -> io::Result<TcpStream>;
}

/// Plain outbound TCP.
#[derive(Debug, Clone, Copy, Default)]
pub struct TcpConnector;

#[async_trait]
impl Connector for TcpConnector {
    async fn connect(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        TcpStream::connect(addr).await
    }
}

/// The host services one proxy uses.
#[derive(Clone)]
pub struct EgressPorts {
    /// Name resolution.
    pub resolver: Arc<dyn Resolver>,
    /// Outbound TCP.
    pub connector: Arc<dyn Connector>,
    /// Clock for denial timestamps.
    pub runtime: Arc<dyn Runtime>,
}

impl EgressPorts {
    /// The operating system's resolver, plain TCP and the system clock.
    pub fn system() -> Self {
        Self {
            resolver: Arc::new(SystemResolver::default()),
            connector: Arc::new(TcpConnector),
            runtime: Arc::new(SystemRuntime),
        }
    }
}

impl std::fmt::Debug for EgressPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressPorts").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
