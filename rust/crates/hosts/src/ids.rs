//! Identifiers of the hosts context. Each is validated at construction, so
//! a value that exists is well formed.

use std::fmt;

use crate::error::InputError;

/// Longest identifier the context accepts, in bytes.
pub const ID_MAX_BYTES: usize = 128;

/// An id names files and folders on hosts (an operation's evidence folder),
/// so it is one safe path segment: ASCII letters, digits, `.`, `_` and `-`,
/// starting with a letter or digit. That excludes `/`, `..`, a leading `-`
/// and anything a shell or a path could read differently.
fn check_id(kind: &'static str, value: &str) -> Result<(), InputError> {
    if value.is_empty() || value.len() > ID_MAX_BYTES {
        return Err(InputError::new(kind, "must be 1 to 128 bytes"));
    }
    let mut bytes = value.bytes();
    let first_ok = bytes.next().is_some_and(|b| b.is_ascii_alphanumeric());
    let rest_ok = bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !(first_ok && rest_ok) {
        return Err(InputError::new(
            kind,
            "must be ASCII letters, digits, `.`, `_` or `-`, starting with a letter or digit",
        ));
    }
    Ok(())
}

macro_rules! text_id {
    ($(#[$doc:meta])* $name:ident, $kind:literal) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            /// Validates and wraps `value`.
            pub fn parse(value: impl Into<String>) -> Result<Self, InputError> {
                let value = value.into();
                check_id($kind, &value)?;
                Ok(Self(value))
            }

            /// The identifier text.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

text_id!(
    /// The consumer's id of one host connection (in OneMind, the
    /// `remote_host` row). It selects a connection; it grants nothing.
    HostId,
    "host id"
);

text_id!(
    /// One operation on a host: a command or a file write. It is the
    /// `execution_id` the governance durable-execution ledger granted, so a
    /// replayed tool call reuses it and never starts a second effect.
    OperationId,
    "operation id"
);

/// A lowercase hex SHA-256 digest (64 characters).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Sha256(String);

impl Sha256 {
    /// Validates and wraps a digest.
    pub fn parse(value: impl Into<String>) -> Result<Self, InputError> {
        let value = value.into();
        let well_formed = value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !well_formed {
            return Err(InputError::new("sha256", "must be 64 lowercase hex digits"));
        }
        Ok(Self(value))
    }

    /// The digest of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        Self(agentkit_kernel::sha256_hex(bytes))
    }

    /// The hex text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The algorithm of a host key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostKeyAlgorithm {
    /// `ssh-ed25519`.
    Ed25519,
    /// `ecdsa-sha2-nistp256`.
    EcdsaP256,
    /// `ecdsa-sha2-nistp384`.
    EcdsaP384,
    /// `ecdsa-sha2-nistp521`.
    EcdsaP521,
    /// `rsa-sha2-256` or `rsa-sha2-512`. Accepted for host keys only.
    Rsa,
}

impl HostKeyAlgorithm {
    /// The stable wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ed25519 => "ssh-ed25519",
            Self::EcdsaP256 => "ecdsa-sha2-nistp256",
            Self::EcdsaP384 => "ecdsa-sha2-nistp384",
            Self::EcdsaP521 => "ecdsa-sha2-nistp521",
            Self::Rsa => "rsa",
        }
    }

    /// Parses a stable wire name.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "ssh-ed25519" => Self::Ed25519,
            "ecdsa-sha2-nistp256" => Self::EcdsaP256,
            "ecdsa-sha2-nistp384" => Self::EcdsaP384,
            "ecdsa-sha2-nistp521" => Self::EcdsaP521,
            "rsa" => Self::Rsa,
            _ => return None,
        })
    }
}

/// A host key the owner compared and pinned: the algorithm and the SHA-256
/// of the public key blob. The port refuses a host that presents anything
/// else (ADR 0058 §2).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostIdentityPin {
    /// The key algorithm.
    pub algorithm: HostKeyAlgorithm,
    /// SHA-256 of the public key blob.
    pub fingerprint: Sha256,
}

impl fmt::Display for HostIdentityPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.algorithm.as_str(), self.fingerprint)
    }
}
