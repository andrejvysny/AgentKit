//! Key material and where it comes from. The consumer stores keys; the
//! context only borrows one for a `connect` (ADR 0058 §2).

use std::fmt;

use async_trait::async_trait;
use zeroize::Zeroizing;

use crate::error::HostError;
use crate::ids::HostId;

/// A private key for one connection. The bytes are wiped on drop and never
/// printed: `Debug` names only the kind.
#[derive(Clone)]
pub enum HostCredential {
    /// An OpenSSH-format ed25519 private key (the PEM text).
    Ed25519PrivateKey(Zeroizing<Vec<u8>>),
}

impl HostCredential {
    /// Wraps an OpenSSH ed25519 private key.
    pub fn ed25519(pem: Vec<u8>) -> Self {
        Self::Ed25519PrivateKey(Zeroizing::new(pem))
    }

    /// The key bytes, for transports only.
    pub fn expose(&self) -> &[u8] {
        match self {
            Self::Ed25519PrivateKey(bytes) => bytes,
        }
    }
}

impl fmt::Debug for HostCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ed25519PrivateKey(_) => f.write_str("HostCredential::Ed25519PrivateKey(..)"),
        }
    }
}

/// The consumer's key store. Asked at each connect; nothing caches the
/// answer beyond the open session.
#[async_trait]
pub trait HostCredentialSource: Send + Sync {
    /// The private key of the connection `host`. A missing key is
    /// [`HostError::AuthFailed`].
    async fn credential(&self, host: &HostId) -> Result<HostCredential, HostError>;
}
