//! Host-side egress proxy of the Track B sandbox backend (ADR 0039): one
//! unix-socket listener per machine, HTTP CONNECT (and absolute-URI HTTP on
//! port 80) checked against the machine's grants and the public-address
//! rules of `agentkit-kernel::net`.
//!
//! Per connection, in order:
//!
//! 1. Read the request head within [`EgressConfig::head_timeout`] and
//!    [`EgressConfig::head_max_bytes`]. Accepted: `CONNECT host:port`, and
//!    an absolute `http://host[:80]/..` request (rewritten to origin form,
//!    `Host` replaced by the URI's host, proxy headers dropped,
//!    `Connection: close` forced, one request per connection: its
//!    `Content-Length` body is forwarded and nothing the client sends after
//!    it). `Transfer-Encoding` and anything else is answered `400` and
//!    closed.
//! 2. Policy: the exact normalised host and port must be granted (NET-1,
//!    NET-2, NET-4). An IP literal is matched as text, so a name grant
//!    never covers it. Refused: `403`, denial `not_granted`.
//! 3. Workspace budget: every byte of the workspace, both directions, in
//!    the current window ([`EgressConfig::budget_window`]). Spent: `503`,
//!    denial `workspace_budget`. Then the upload budgets (plan item 0.5):
//!    the proxy's total upload bytes in the window and the target host's.
//!    Either spent: `429`, denial `total_budget` or `host_budget`.
//! 4. Tunnel limit (NET-8). Refused: `503`, denial `limit`.
//! 5. Resolve the absolute name on the host (NET-3; no search domains),
//!    bounded by [`EgressConfig::connect_timeout`]; IP literals are not
//!    resolved.
//! 6. Drop every address `agentkit_kernel::is_blocked` refuses or
//!    [`EgressConfig::extra_blocked`] lists; connect to the first remaining
//!    one at the granted port. None left: `502`, denial `blocked_address`.
//!    Resolution or connect failure: `502`, counted but not a denial.
//! 7. CONNECT only: answer `200`, then read the client's first TLS record
//!    within the head timeout. It must be a ClientHello whose server name
//!    is the granted host (no name only for an IP-literal target).
//!    Otherwise the tunnel closes with denial `sni_mismatch` and nothing
//!    reaches upstream. The record is then forwarded first.
//!    A plain HTTP request's rewritten head is charged to the upload
//!    budgets before it is sent; if it does not fit, `429` and the
//!    matching budget denial, and nothing reaches upstream.
//! 8. Pipe both ways until both sides close, the grant is revoked (NET-6),
//!    the lifetime or byte bound is reached (NET-8), or the client tries
//!    to send past an upload budget (denial `host_budget` or
//!    `total_budget`), or the workspace budget is spent (denial
//!    `workspace_budget`). Every byte is charged before it is written, so
//!    no budget is ever exceeded.
//!
//! The upload budgets count guest to upstream only, since that is the
//! direction data leaves by. All three count in the same fixed window, so
//! a guest can send up to twice a budget across a window boundary. With a
//! ledger ([`EgressProxy::bind_with_ledger`]) the counts survive a restart,
//! after a crash less than one reserved block (1 MiB, or 1/64 of a smaller
//! budget) too high; without one they start from zero.
//!
//! Nothing is logged; [`EgressProxy::stats`] exposes counts only (NET-9).
//!
//! Known limit: a CONNECT tunnel is checked by host, port and the server
//! name of its first ClientHello, nothing later. The HTTP `Host` inside the
//! TLS session is not seen, nor the inner hello of Encrypted Client Hello
//! (the outer server name is the one checked), nor a second ClientHello
//! after a HelloRetryRequest; a server at the granted address that serves
//! another site for those reaches it. Every CONNECT tunnel must start with
//! TLS, so other protocols (SSH, for one) are refused through the proxy.

mod budget;
mod config;
mod connection;
mod denials;
mod durable;
mod error;
mod net;
mod ports;
mod proxy;
mod relay;
mod request;
mod sni;
mod stats;
mod target;
mod workspace_budget;

pub use config::EgressConfig;
pub use denials::{DenialBatch, DenialReason, DenialRecord};
pub use error::EgressError;
pub use net::IpNet;
pub use ports::{Connector, EgressPorts, Resolver, SystemResolver, TcpConnector};
pub use proxy::EgressProxy;
pub use stats::EgressStats;
pub use target::{Target, TargetError};
