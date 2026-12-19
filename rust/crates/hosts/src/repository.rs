//! The journal port: one row per operation sent to a host. Implemented by
//! the SQLite store (AK-R.2) and by an in-memory twin in
//! `agentkit-testkit`; one conformance suite runs on both.
//!
//! # Writer coordination
//!
//! The journal is where changing operations on a root are serialized
//! ([`crate::CoordinationClaim::Cooperative`]). In the same step as the
//! insert, a `Changing` operation is refused with
//! [`RepositoryError::RootBusy`] while another `Changing` operation of the
//! same host is open on an overlapping root (one root equals or contains
//! the other). `ReadOnly` operations are never refused for this and never
//! hold a root. An `Uncertain` operation is open: it keeps the root until
//! it is settled.
//!
//! Time is always an argument; the repository never reads a clock.

use async_trait::async_trait;

use crate::error::RepositoryError;
use crate::ids::{HostId, OperationId};
use crate::operation::{HostOperation, InsertOutcome, NewOperation, OperationUpdate};

/// Persistence of the operation journal.
#[async_trait]
pub trait HostOperationRepository: Send + Sync {
    /// Record a new operation in `Dispatching`, or return the stored row of
    /// the same operation. Checks, in order: an id stored with other
    /// arguments ([`NewOperation::same_as`] false) is
    /// [`RepositoryError::OperationConflict`]; an id stored with the same
    /// arguments is `Existing` with the row unchanged, whatever its phase;
    /// then the root rule in the module docs.
    async fn insert_operation(
        &self,
        new: &NewOperation,
        now: i64,
    ) -> Result<InsertOutcome, RepositoryError>;

    /// The row with this id.
    async fn operation(&self, id: &OperationId) -> Result<Option<HostOperation>, RepositoryError>;

    /// Move a row to another phase. Unknown id:
    /// [`RepositoryError::OperationNotFound`]. An outcome missing with
    /// `Finished`, or given with another phase:
    /// [`RepositoryError::InvalidInput`]. A move
    /// [`crate::OperationPhase::may_move_to`] refuses, or a repeated
    /// `Finished` with another outcome:
    /// [`RepositoryError::InvalidTransition`]. `updated_at` never moves
    /// backwards.
    async fn update_operation(
        &self,
        id: &OperationId,
        update: &OperationUpdate,
        now: i64,
    ) -> Result<HostOperation, RepositoryError>;

    /// Open rows (every phase but `Finished`), of one host or of all, ordered
    /// by `created_at` then id. Recovery reads it after a restart.
    async fn open_operations(
        &self,
        host: Option<&HostId>,
    ) -> Result<Vec<HostOperation>, RepositoryError>;
}
