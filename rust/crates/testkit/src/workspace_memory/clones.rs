//! Clone records of the twin (ADR 0050 §4), with the port's rules.

use agentkit_workspaces::{
    CloneRecord, CloneState, LeaseToken, ObjectId, RelPath, RepositoryError, WorkspaceState,
};

use super::state::{Outcome, State, conflict, invalid};

fn not_found(lease: &LeaseToken, folder: &RelPath) -> RepositoryError {
    RepositoryError::CloneNotFound {
        workspace_id: lease.workspace_id.clone(),
        folder: folder.clone(),
    }
}

fn stale(lease: &LeaseToken, folder: &RelPath) -> RepositoryError {
    RepositoryError::StaleCloneBase {
        workspace_id: lease.workspace_id.clone(),
        folder: folder.clone(),
    }
}

impl State {
    pub(super) fn insert_clone(
        &mut self,
        lease: &LeaseToken,
        record: &CloneRecord,
        now: i64,
    ) -> Outcome<bool> {
        let workspace = self.fenced(lease, now)?;
        if record.workspace_id != lease.workspace_id {
            return Err(invalid("the clone record names another workspace"));
        }
        if workspace.state == WorkspaceState::Deleted {
            return Err(conflict(&workspace));
        }
        let key = (record.workspace_id.clone(), record.folder.clone());
        if let Some(existing) = self.clones.get(&key) {
            if existing.same_clone(record) {
                return Ok(false);
            }
            return Err(RepositoryError::CloneConflict {
                workspace_id: record.workspace_id.clone(),
                folder: record.folder.clone(),
            });
        }
        let stored = CloneRecord {
            created_at: now,
            updated_at: now,
            ..record.clone()
        };
        self.clones.insert(key, stored);
        Ok(true)
    }

    pub(super) fn advance_clone(
        &mut self,
        lease: &LeaseToken,
        folder: &RelPath,
        expected: &ObjectId,
        host_base_commit: &ObjectId,
        export_base_tree: &ObjectId,
        now: i64,
    ) -> Outcome<CloneRecord> {
        self.fenced(lease, now)?;
        let key = (lease.workspace_id.clone(), folder.clone());
        let record = self
            .clones
            .get_mut(&key)
            .ok_or_else(|| not_found(lease, folder))?;
        if record.state != CloneState::Ready || &record.export_base_tree != expected {
            return Err(stale(lease, folder));
        }
        record.host_base_commit = host_base_commit.clone();
        record.export_base_tree = export_base_tree.clone();
        record.updated_at = now;
        Ok(record.clone())
    }

    pub(super) fn end_clone(
        &mut self,
        lease: &LeaseToken,
        folder: &RelPath,
        now: i64,
    ) -> Outcome<CloneRecord> {
        self.fenced(lease, now)?;
        let key = (lease.workspace_id.clone(), folder.clone());
        let record = self
            .clones
            .get_mut(&key)
            .ok_or_else(|| not_found(lease, folder))?;
        if record.state != CloneState::Ended {
            record.state = CloneState::Ended;
            record.updated_at = now;
        }
        Ok(record.clone())
    }
}
