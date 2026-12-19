//! Hosts context (ADR 0058, layer 3): machines the owner already runs and
//! connects over SSH, where an agent runs commands and works with files.
//! The crate owns the domain types, the three ports it drives
//! ([`HostTransport`] for sessions, [`HostOperationRepository`] for the
//! operation journal, [`HostCredentialSource`] for key material) and the
//! [`HostService`] that drives them. It has no SQL, no SSH and no key
//! store. Adapters live in layer 4; the in-memory twin, the fake transport
//! and the conformance suites live in `agentkit-testkit`.
//!
//! Guarantees, stated as ADR 0052 claims ([`HostDescriptor`]):
//!
//! - **Containment: none.** The remote account is the only boundary. The
//!   root is a working folder; a command can reach anything the account
//!   can.
//! - **Writer coordination: cooperative.** Changing operations of this
//!   journal are serialized per overlapping root; another user or process
//!   on the host is not.
//! - **No silent re-run.** A journal row is written before anything is
//!   sent. A lost link leaves the operation `Uncertain` until the host's
//!   own evidence or the owner settles it.

mod command;
mod credential;
mod error;
mod files;
mod ids;
mod limits;
mod operation;
mod path;
mod repository;
mod service;
mod target;
mod transport;

pub use command::{CommandRequest, CommandState, DispatchAck, Effect, Observation};
pub use credential::{HostCredential, HostCredentialSource};
pub use error::{HostError, InputError, LimitKind, RepositoryError};
pub use files::{
    EntryKind, FileChunk, FileStat, FindFiles, FoundFiles, ListEntries, ListEntry, Listing,
    ReadFile, SearchFiles, SearchMatch, SearchOutput, WriteExpectation, WriteFile, WriteReceipt,
};
pub use ids::{HostId, HostIdentityPin, HostKeyAlgorithm, ID_MAX_BYTES, OperationId, Sha256};
pub use limits::{
    COMMAND_MAX_BYTES, EXEC_TIMEOUT_DEFAULT_MS, EXEC_TIMEOUT_MAX_MS, FIND_MAX_RESULTS,
    LIST_MAX_ENTRIES, OBSERVE_CHUNK_MAX_BYTES, PATTERN_MAX_BYTES, READ_FILE_MAX_BYTES,
    SEARCH_LINE_MAX_BYTES, SEARCH_MAX_MATCHES, SESSION_IDLE_MAX_MS, WRITE_FILE_MAX_BYTES,
};
pub use operation::{
    HostOperation, InsertOutcome, NewOperation, NotStartedReason, OperationKind, OperationOutcome,
    OperationPhase, OperationUpdate,
};
pub use path::{PATH_MAX_BYTES, RelPath, RemoteRoot};
pub use repository::HostOperationRepository;
pub use service::{Dispatched, HostBinding, HostService, RunCommand, WriteRequest};
pub use target::{
    Containment, CoordinationClaim, HOSTNAME_MAX_BYTES, HostDescriptor, HostSession, HostTarget,
    PresentedHostKey, USERNAME_MAX_BYTES,
};
pub use transport::HostTransport;
