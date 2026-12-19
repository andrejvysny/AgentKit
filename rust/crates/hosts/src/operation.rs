//! The operation journal's records. A row is written before anything is
//! sent to the host, so a crash or a lost link leaves evidence that an
//! effect may have happened.

use crate::command::Effect;
use crate::ids::{HostId, OperationId, Sha256};
use crate::path::RemoteRoot;

/// What an operation does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationKind {
    /// A command.
    Command,
    /// A whole-file write.
    Write,
}

/// Where an operation stands.
///
/// Permitted moves: `Dispatching -> Running | Uncertain | Finished`,
/// `Running -> Running | Uncertain | Finished`,
/// `Uncertain -> Running | Uncertain | Finished`, and `Finished -> Finished`
/// with the same outcome (an idempotent repeat). Nothing leaves `Finished`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationPhase {
    /// Recorded; the request is being sent.
    Dispatching,
    /// The host acknowledged it and it has not finished.
    Running,
    /// The link dropped or the process died while it was open: it may or
    /// may not have run. It is never run again until settled.
    Uncertain,
    /// Settled; see the outcome.
    Finished,
}

impl OperationPhase {
    /// True for every phase but `Finished`.
    pub fn is_open(self) -> bool {
        !matches!(self, Self::Finished)
    }

    /// Whether the move `self -> to` is permitted (outcome equality for a
    /// repeated `Finished` is checked by the repository).
    pub fn may_move_to(self, to: OperationPhase) -> bool {
        use OperationPhase::{Dispatching, Finished, Running, Uncertain};
        matches!(
            (self, to),
            (Dispatching, Running | Uncertain | Finished)
                | (Running, Running | Uncertain | Finished)
                | (Uncertain, Running | Uncertain | Finished)
                | (Finished, Finished)
        )
    }
}

/// Why an operation never started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotStartedReason {
    /// The host could not be reached.
    Unreachable,
    /// The host presented an unpinned key.
    IdentityChanged,
    /// The host refused the credential.
    AuthFailed,
    /// The transport refused the request before sending it.
    Refused,
}

/// How a settled operation ended.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OperationOutcome {
    /// A command exited with this code.
    Exited(i32),
    /// A command ended by a signal.
    Signalled(i32),
    /// A command was killed at its timeout.
    TimedOut,
    /// A command was cancelled.
    Cancelled,
    /// A write put this content in place.
    Written {
        /// Size written.
        size: u64,
        /// Digest of the content in place.
        sha256: Sha256,
    },
    /// Nothing reached the host.
    NotStarted(NotStartedReason),
    /// The owner settled an uncertain operation without evidence; what
    /// happened on the host stays unknown.
    Abandoned,
}

/// A journal row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostOperation {
    /// Identity.
    pub id: OperationId,
    /// The connection.
    pub host_id: HostId,
    /// The working root.
    pub root: RemoteRoot,
    /// What it does.
    pub kind: OperationKind,
    /// Whether it may change the host.
    pub effect: Effect,
    /// Digest of the canonical arguments.
    pub args_digest: Sha256,
    /// Where it stands.
    pub phase: OperationPhase,
    /// Set exactly when `phase` is `Finished`.
    pub outcome: Option<OperationOutcome>,
    /// Epoch milliseconds.
    pub created_at: i64,
    /// Epoch milliseconds.
    pub updated_at: i64,
}

/// What [`crate::HostOperationRepository::insert_operation`] stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOperation {
    /// Identity.
    pub id: OperationId,
    /// The connection.
    pub host_id: HostId,
    /// The working root.
    pub root: RemoteRoot,
    /// What it does.
    pub kind: OperationKind,
    /// Whether it may change the host.
    pub effect: Effect,
    /// Digest of the canonical arguments.
    pub args_digest: Sha256,
}

impl NewOperation {
    /// True when `row` records this same operation (host, root, kind,
    /// effect and digest all equal).
    pub fn same_as(&self, row: &HostOperation) -> bool {
        self.host_id == row.host_id
            && self.root == row.root
            && self.kind == row.kind
            && self.effect == row.effect
            && self.args_digest == row.args_digest
    }
}

/// The answer to an insert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertOutcome {
    /// A new row in `Dispatching`.
    Inserted(HostOperation),
    /// The same operation was already recorded; this is its row, unchanged.
    Existing(HostOperation),
}

/// A phase change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationUpdate {
    /// The new phase.
    pub phase: OperationPhase,
    /// Required with `Finished`, refused otherwise.
    pub outcome: Option<OperationOutcome>,
}

impl OperationUpdate {
    /// A move to an open phase.
    pub fn to(phase: OperationPhase) -> Self {
        Self {
            phase,
            outcome: None,
        }
    }

    /// A move to `Finished` with this outcome.
    pub fn finished(outcome: OperationOutcome) -> Self {
        Self {
            phase: OperationPhase::Finished,
            outcome: Some(outcome),
        }
    }
}
