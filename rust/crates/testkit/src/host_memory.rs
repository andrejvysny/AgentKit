//! The hosts context's `HostOperationRepository` held in memory (ADR 0058).
//! It runs the same conformance suite as the SQLite adapter.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use agentkit_hosts::{
    Effect, HostId, HostOperation, HostOperationRepository, InsertOutcome, NewOperation,
    OperationId, OperationPhase, OperationUpdate, RepositoryError,
};
use async_trait::async_trait;

/// The operation journal in memory. One lock covers every check and write,
/// as one transaction does in the store.
#[derive(Default)]
pub struct InMemoryHostOperationRepository {
    rows: Mutex<BTreeMap<OperationId, HostOperation>>,
}

impl InMemoryHostOperationRepository {
    /// An empty journal.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl HostOperationRepository for InMemoryHostOperationRepository {
    async fn insert_operation(
        &self,
        new: &NewOperation,
        now: i64,
    ) -> Result<InsertOutcome, RepositoryError> {
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(row) = rows.get(&new.id) {
            return if new.same_as(row) {
                Ok(InsertOutcome::Existing(row.clone()))
            } else {
                Err(RepositoryError::OperationConflict(new.id.clone()))
            };
        }
        if new.effect == Effect::Changing {
            let holder = rows
                .values()
                .filter(|row| {
                    row.phase.is_open()
                        && row.effect == Effect::Changing
                        && row.host_id == new.host_id
                        && row.root.overlaps(&new.root)
                })
                .min_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
            if let Some(holder) = holder {
                return Err(RepositoryError::RootBusy {
                    holder: holder.id.clone(),
                });
            }
        }
        let row = HostOperation {
            id: new.id.clone(),
            host_id: new.host_id.clone(),
            root: new.root.clone(),
            kind: new.kind,
            effect: new.effect,
            args_digest: new.args_digest.clone(),
            phase: OperationPhase::Dispatching,
            outcome: None,
            created_at: now,
            updated_at: now,
        };
        rows.insert(row.id.clone(), row.clone());
        Ok(InsertOutcome::Inserted(row))
    }

    async fn operation(&self, id: &OperationId) -> Result<Option<HostOperation>, RepositoryError> {
        let rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(rows.get(id).cloned())
    }

    async fn update_operation(
        &self,
        id: &OperationId,
        update: &OperationUpdate,
        now: i64,
    ) -> Result<HostOperation, RepositoryError> {
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        let row = rows
            .get_mut(id)
            .ok_or_else(|| RepositoryError::OperationNotFound(id.clone()))?;
        let finished = update.phase == OperationPhase::Finished;
        if finished != update.outcome.is_some() {
            return Err(RepositoryError::InvalidInput(
                "an outcome goes with Finished and only with Finished".to_owned(),
            ));
        }
        let repeat_differs = row.phase == OperationPhase::Finished && row.outcome != update.outcome;
        if !row.phase.may_move_to(update.phase) || repeat_differs {
            return Err(RepositoryError::InvalidTransition {
                operation_id: id.clone(),
                from: row.phase,
                to: update.phase,
            });
        }
        row.phase = update.phase;
        row.outcome = update.outcome.clone();
        row.updated_at = row.updated_at.max(now);
        Ok(row.clone())
    }

    async fn open_operations(
        &self,
        host: Option<&HostId>,
    ) -> Result<Vec<HostOperation>, RepositoryError> {
        let rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        let mut open: Vec<HostOperation> = rows
            .values()
            .filter(|row| row.phase.is_open() && host.is_none_or(|host| &row.host_id == host))
            .cloned()
            .collect();
        open.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        Ok(open)
    }
}
