//! Where a connection goes and what a transport can do.

use std::fmt;

use crate::error::InputError;
use crate::ids::{HostId, HostIdentityPin};

/// Longest host name the context accepts, in bytes (a DNS name).
pub const HOSTNAME_MAX_BYTES: usize = 253;
/// Longest user name the context accepts, in bytes.
pub const USERNAME_MAX_BYTES: usize = 64;

/// The address and account of one connection. The consumer resolves it from
/// its own record; a model or a client request never supplies it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostTarget {
    /// The consumer's connection id.
    pub host_id: HostId,
    hostname: String,
    port: u16,
    username: String,
}

impl HostTarget {
    /// Validates a target. Values that a command line could read as an
    /// option (a leading `-`) are refused, as are whitespace, controls and
    /// port 0.
    pub fn new(
        host_id: HostId,
        hostname: impl Into<String>,
        port: u16,
        username: impl Into<String>,
    ) -> Result<Self, InputError> {
        let hostname = hostname.into();
        let username = username.into();
        check_word("hostname", &hostname, HOSTNAME_MAX_BYTES)?;
        check_word("username", &username, USERNAME_MAX_BYTES)?;
        if port == 0 {
            return Err(InputError::new("port", "must not be 0"));
        }
        Ok(Self {
            host_id,
            hostname,
            port,
            username,
        })
    }

    /// The host name or address.
    pub fn hostname(&self) -> &str {
        &self.hostname
    }

    /// The port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The remote account.
    pub fn username(&self) -> &str {
        &self.username
    }
}

impl fmt::Display for HostTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}:{}", self.username, self.hostname, self.port)
    }
}

fn check_word(field: &'static str, value: &str, max: usize) -> Result<(), InputError> {
    if value.is_empty() || value.len() > max {
        return Err(InputError::new(field, format!("must be 1 to {max} bytes")));
    }
    if value.starts_with('-') {
        return Err(InputError::new(field, "must not start with `-`"));
    }
    if value
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '@')
    {
        return Err(InputError::new(
            field,
            "must not contain whitespace, controls or `@`",
        ));
    }
    Ok(())
}

/// What a host presented on a probe, before the owner pinned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentedHostKey {
    /// The key, in pin form.
    pub key: HostIdentityPin,
}

/// What a spawned process on a host can touch beyond the remote account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Containment {
    /// Nothing contains it: the remote account is the only boundary.
    None,
}

/// The writer-coordination guarantee (ADR 0052 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinationClaim {
    /// Holders that ask are serialized; a write by anything that did not
    /// ask (another user, another process) is not refused.
    Cooperative,
}

/// What a transport is and guarantees. Read once at composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostDescriptor {
    /// A stable name, such as `ssh`.
    pub transport: &'static str,
    /// Always [`Containment::None`] for a remote host (ADR 0058 §1).
    pub containment: Containment,
    /// Always [`CoordinationClaim::Cooperative`].
    pub coordination: CoordinationClaim,
}

/// One open session. Opaque: only the transport that opened it may use it,
/// and only until it is closed or dropped by the transport.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostSession {
    host_id: HostId,
    token: u64,
}

impl HostSession {
    /// For transports: a handle for the session numbered `token`.
    pub fn new(host_id: HostId, token: u64) -> Self {
        Self { host_id, token }
    }

    /// The connection the session belongs to.
    pub fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// The transport's session number.
    pub fn token(&self) -> u64 {
        self.token
    }
}
