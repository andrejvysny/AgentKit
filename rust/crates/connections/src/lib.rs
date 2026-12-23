//! Native connection management. These APIs are independent of REST routes.
mod credentials;
mod discovery;
mod execution;
#[cfg(feature = "http")]
mod http;
mod repository;
mod secrets;
mod types;
mod vault;

pub use credentials::*;
pub use discovery::*;
pub use execution::*;
#[cfg(feature = "http")]
pub use http::*;
pub use repository::*;
pub use secrets::*;
pub use types::*;
pub use vault::{
    AuditOutcome, EncryptedScopedSecretProvider, MemoryScopedSecretProvider,
    MemorySealedSecretRecordStore, OperatorKey, ScopedSecretHandle, ScopedSecretProvider,
    SealedSecretRecordStore, SecretAuditEvent, SecretGrantBroker, SecretScope,
    SyntheticBrokerTransport, SyntheticDispatchOutcome, SyntheticDispatchRecord,
    SyntheticDispatchResult, SyntheticToolRequest, UseGrant, VaultError, migrate_secret,
};
