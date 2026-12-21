//! Errors of starting a proxy. A running proxy answers refusals on the
//! connection and records denials; it has no error path to its owner.

use std::io;

/// Why a proxy could not start.
#[derive(Debug, thiserror::Error)]
pub enum EgressError {
    /// A bound in [`crate::EgressConfig`] is unusable.
    #[error("invalid egress config: {0}")]
    InvalidConfig(&'static str),
    /// Host interface addresses could not be enumerated for egress policy.
    #[error("cannot enumerate host interface addresses: {0}")]
    HostInterfaces(#[source] io::Error),
    /// The socket path exists already, or binding failed otherwise.
    #[error("cannot bind the egress socket: {0}")]
    Bind(#[source] io::Error),
    /// The socket mode could not be set; the socket file was removed.
    #[error("cannot set the egress socket mode: {0}")]
    Permissions(#[source] io::Error),
    /// Durable byte accounting could not be read or committed.
    #[error("cannot use the durable network budget ledger: {0}")]
    BudgetLedger(#[source] io::Error),
}
