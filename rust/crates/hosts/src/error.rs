//! Errors of the hosts context. All are enums; a `String` field is context
//! for people, never the discriminant.

use crate::ids::{HostId, HostIdentityPin, OperationId};
use crate::operation::OperationPhase;
use crate::path::RelPath;

/// A value refused at construction or at the service boundary.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {field}: {reason}")]
pub struct InputError {
    /// What was refused, such as `remote root`.
    pub field: &'static str,
    /// Why, for people.
    pub reason: String,
}

impl InputError {
    pub(crate) fn new(field: &'static str, reason: impl Into<String>) -> Self {
        Self {
            field,
            reason: reason.into(),
        }
    }
}

/// What a limit bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    /// A command text.
    Command,
    /// A command timeout.
    Timeout,
    /// A file read.
    Read,
    /// A file write.
    Write,
    /// A listing.
    List,
    /// A search or find request.
    Search,
}

/// A refusal or fault of the hosts context, from the transport or the
/// service. A refusal before anything reached the host changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    /// The host could not be reached; no session was opened and nothing
    /// was sent.
    #[error("host {host_id} is unreachable: {context}")]
    Unreachable {
        /// The connection.
        host_id: HostId,
        /// What failed, for people.
        context: String,
    },
    /// The host presented a key other than the pinned one. Nothing,
    /// credentials included, was sent.
    #[error("host {host_id} presented {presented}, not the pinned {expected}")]
    IdentityChanged {
        /// The connection.
        host_id: HostId,
        /// The pin.
        expected: HostIdentityPin,
        /// What the host presented.
        presented: HostIdentityPin,
    },
    /// The host refused the credential.
    #[error("host {host_id} refused the credential")]
    AuthFailed {
        /// The connection.
        host_id: HostId,
    },
    /// The session dropped during the call. Whether the request reached
    /// the host is not known.
    #[error("the session to host {host_id} dropped: {context}")]
    Disconnected {
        /// The connection.
        host_id: HostId,
        /// What failed, for people.
        context: String,
    },
    /// The session handle is not open (never opened, closed, or from an
    /// earlier connection).
    #[error("no open session to host {host_id}")]
    NotConnected {
        /// The connection.
        host_id: HostId,
    },
    /// The operation id is known with other arguments.
    #[error("operation {0} exists with other arguments")]
    OperationConflict(OperationId),
    /// The operation's outcome is not known; it must not be run again until
    /// evidence from the host or the owner settles it.
    #[error("operation {0} is uncertain")]
    Uncertain(OperationId),
    /// The operation never started; its recorded outcome says why.
    #[error("operation {0} did not start")]
    NotStarted(OperationId),
    /// No operation with this id.
    #[error("operation {0} not found")]
    OperationNotFound(OperationId),
    /// Another changing operation is open on an overlapping root.
    #[error("operation {holder} is changing an overlapping root")]
    Busy {
        /// The open operation.
        holder: OperationId,
    },
    /// The path resolves outside the root (for example through a link).
    #[error("{0} resolves outside the root")]
    OutsideRoot(RelPath),
    /// The path does not exist.
    #[error("{0} not found")]
    PathNotFound(RelPath),
    /// The path exists but has the wrong kind (a folder where a file is
    /// needed, or the reverse).
    #[error("{0} has the wrong kind")]
    WrongKind(RelPath),
    /// A write's precondition on the current content failed.
    #[error("{0} changed since it was read")]
    WriteConflict(RelPath),
    /// The host cannot do this (for example a host with no POSIX shell).
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// A request or a result is over a limit.
    #[error("{kind:?} limit exceeded: {context}")]
    LimitExceeded {
        /// What was bounded.
        kind: LimitKind,
        /// Details, for people.
        context: String,
    },
    /// A request was malformed.
    #[error(transparent)]
    InvalidInput(#[from] InputError),
    /// The operation journal failed.
    #[error(transparent)]
    Repository(#[from] RepositoryError),
}

impl HostError {
    /// The stable failure code for tool results and events (ADR 0058 §6).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unreachable { .. } => "host_unreachable",
            Self::IdentityChanged { .. } => "host_identity_changed",
            Self::AuthFailed { .. } => "host_auth_failed",
            Self::Disconnected { .. } | Self::NotConnected { .. } => "host_disconnected",
            Self::OperationConflict(_) => "remote_operation_conflict",
            Self::Uncertain(_) => "remote_operation_uncertain",
            Self::NotStarted(_) => "remote_operation_not_started",
            Self::OperationNotFound(_) => "remote_operation_not_found",
            Self::Busy { .. } => "remote_root_busy",
            Self::OutsideRoot(_) => "remote_outside_root",
            Self::PathNotFound(_) => "remote_path_not_found",
            Self::WrongKind(_) => "remote_wrong_kind",
            Self::WriteConflict(_) => "remote_write_conflict",
            Self::Unsupported(_) => "remote_unsupported",
            Self::LimitExceeded { .. } => "remote_limit_exceeded",
            Self::InvalidInput(_) => "invalid_input",
            Self::Repository(_) => "remote_journal_failed",
        }
    }

    /// True when the request certainly did not reach the host: the
    /// operation may be recorded as not started.
    pub fn nothing_sent(&self) -> bool {
        matches!(
            self,
            Self::Unreachable { .. }
                | Self::IdentityChanged { .. }
                | Self::AuthFailed { .. }
                | Self::NotConnected { .. }
                | Self::Unsupported(_)
                | Self::LimitExceeded { .. }
                | Self::InvalidInput(_)
                | Self::OutsideRoot(_)
                | Self::PathNotFound(_)
                | Self::WrongKind(_)
                | Self::WriteConflict(_)
        )
    }
}

/// A refusal or fault of [`crate::HostOperationRepository`]. A refusal
/// changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RepositoryError {
    /// No operation with this id.
    #[error("operation {0} not found")]
    OperationNotFound(OperationId),
    /// The id is stored with another argument digest, host or root.
    #[error("operation {0} exists with other arguments")]
    OperationConflict(OperationId),
    /// A changing operation is open on an overlapping root of the host.
    #[error("operation {holder} is changing an overlapping root")]
    RootBusy {
        /// The open operation.
        holder: OperationId,
    },
    /// The update is not a permitted phase transition.
    #[error("operation {operation_id} cannot move from {from:?} to {to:?}")]
    InvalidTransition {
        /// The operation.
        operation_id: OperationId,
        /// Its stored phase.
        from: OperationPhase,
        /// The requested phase.
        to: OperationPhase,
    },
    /// An update is malformed (an outcome without `Finished`, or the
    /// reverse).
    #[error("invalid update: {0}")]
    InvalidInput(String),
    /// The storage failed.
    #[error("operation journal storage failed: {0}")]
    Storage(String),
}
