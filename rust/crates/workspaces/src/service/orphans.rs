//! The orphan report (WP-5.2): machines and storage a backend holds for a
//! workspace with no live record. A crash between destroying storage and
//! marking a record deleted, a record lost with its store, or a resource
//! left by another installation can leave one. The service only reports
//! them; deleting one is the owner's explicit action.

use crate::error::SandboxError;
use crate::workspace::WorkspaceState;

use super::WorkspaceService;
use super::types::{Orphan, OrphanReason};

impl WorkspaceService {
    /// What the backend holds for workspaces with no record or a deleted
    /// one, in the backend's order. Changes nothing.
    pub async fn orphans(&self) -> Result<Vec<Orphan>, SandboxError> {
        let call = self.backend.inventory();
        let resources = self.bounded("inventory", call).await?;
        let mut orphans = Vec::new();
        for resource in resources {
            let reason = match self.repo.workspace(&resource.workspace_id).await? {
                None => OrphanReason::NoRecord,
                Some(record) if record.state == WorkspaceState::Deleted => OrphanReason::Deleted,
                Some(_) => continue,
            };
            orphans.push(Orphan { resource, reason });
        }
        Ok(orphans)
    }
}
