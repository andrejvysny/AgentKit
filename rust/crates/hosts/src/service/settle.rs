//! Journal updates that must not regress a settled row, and the guard that
//! settles a row whose call was dropped half way.

use std::sync::Arc;

use agentkit_kernel::Runtime;

use crate::error::RepositoryError;
use crate::ids::OperationId;
use crate::operation::{HostOperation, OperationPhase, OperationUpdate};
use crate::repository::HostOperationRepository;

/// Apply `update` unless the row was settled since the caller read the
/// evidence behind it. A `Finished` row wins: the update is dropped and the
/// row returned. Every other refusal is returned.
pub(super) async fn advance(
    journal: &dyn HostOperationRepository,
    now: i64,
    id: &OperationId,
    update: &OperationUpdate,
) -> Result<HostOperation, RepositoryError> {
    match journal.update_operation(id, update, now).await {
        Err(RepositoryError::InvalidTransition {
            from: OperationPhase::Finished,
            ..
        }) => journal
            .operation(id)
            .await?
            .ok_or_else(|| RepositoryError::OperationNotFound(id.clone())),
        answer => answer,
    }
}

/// Armed between the journal insert and the settlement of a run or write.
/// If the caller's future is dropped in between (a cancelled tool call, a
/// timeout), the request may or may not have reached the host, so the row
/// is made `Uncertain` instead of staying `Dispatching` and holding its
/// root until a restart. The update runs on the current Tokio runtime;
/// with none, [`super::HostService::recover`] does it after the restart.
pub(super) struct PendingSettle {
    journal: Arc<dyn HostOperationRepository>,
    runtime: Arc<dyn Runtime>,
    id: Option<OperationId>,
}

impl PendingSettle {
    pub(super) fn new(
        journal: Arc<dyn HostOperationRepository>,
        runtime: Arc<dyn Runtime>,
        id: OperationId,
    ) -> Self {
        Self {
            journal,
            runtime,
            id: Some(id),
        }
    }

    /// The call settled the row itself.
    pub(super) fn disarm(mut self) {
        self.id = None;
    }
}

impl Drop for PendingSettle {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let journal = self.journal.clone();
        let now = self.runtime.now_ms();
        handle.spawn(async move {
            // A refusal here means another call settled the row; nothing to
            // do. A storage fault leaves the row for `recover`.
            let _ = advance(
                journal.as_ref(),
                now,
                &id,
                &OperationUpdate::to(OperationPhase::Uncertain),
            )
            .await;
        });
    }
}
