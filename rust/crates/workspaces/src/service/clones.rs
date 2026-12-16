//! Clone records through the service (ADR 0050 §4): written under the
//! workspace lease, like every other workspace write. The host drives the
//! copy-in and the export (no model call); these calls only record what it
//! verified.

use crate::clone::CloneRecord;
use crate::error::SandboxError;
use crate::git::ObjectId;
use crate::ids::AgentId;
use crate::lease::LeaseToken;
use crate::path::RelPath;
use crate::workspace::{Workspace, WorkspaceState};

use super::WorkspaceService;
use super::prepare::state_error;
use super::types::Binding;

/// The folder a binding's clone lives in.
fn clone_folder(binding: &Binding) -> Result<RelPath, SandboxError> {
    binding
        .folder
        .clone()
        .filter(|folder| !folder.is_root())
        .ok_or_else(|| SandboxError::PathOutsideWorkspace {
            path: "/workspace".to_owned(),
        })
}

impl WorkspaceService {
    /// The clone record of the binding's folder, if any. Creates nothing.
    pub async fn clone_record(
        &self,
        binding: &Binding,
        agent: &AgentId,
    ) -> Result<Option<CloneRecord>, SandboxError> {
        let folder = clone_folder(binding)?;
        let Some(workspace) = self.lookup(binding).await? else {
            return Ok(None);
        };
        self.check_member(&workspace, agent).await?;
        Ok(self.repo.clone_record(&workspace.id, &folder).await?)
    }

    /// Record a verified clone of the binding's folder. `record` must name
    /// the binding's workspace and folder. Answers false when the same
    /// clone was already recorded (a redelivered copy-in); another clone
    /// in the folder is refused.
    pub async fn record_clone(
        &self,
        binding: &Binding,
        agent: &AgentId,
        run_id: &str,
        record: &CloneRecord,
    ) -> Result<bool, SandboxError> {
        let folder = clone_folder(binding)?;
        let (workspace, lease) = self.clone_lease(binding, agent, run_id).await?;
        let written = if record.workspace_id != workspace.id || record.folder != folder {
            Err(SandboxError::NotAttached)
        } else {
            self.repo
                .insert_clone(&lease, record, self.now())
                .await
                .map_err(SandboxError::from)
        };
        self.release(&lease).await;
        written
    }

    /// Move the clone's host base and export base after the owner accepted
    /// a proposal, when the export base is still `expected_export_base`.
    pub async fn advance_clone(
        &self,
        binding: &Binding,
        agent: &AgentId,
        run_id: &str,
        expected_export_base: &ObjectId,
        host_base_commit: &ObjectId,
        export_base_tree: &ObjectId,
    ) -> Result<CloneRecord, SandboxError> {
        let folder = clone_folder(binding)?;
        let (_, lease) = self.clone_lease(binding, agent, run_id).await?;
        let now = self.now();
        let stored = self
            .repo
            .advance_clone(
                &lease,
                &folder,
                expected_export_base,
                host_base_commit,
                export_base_tree,
                now,
            )
            .await;
        self.release(&lease).await;
        Ok(stored?)
    }

    /// End the clone of the binding's folder: no more exports or accepts.
    pub async fn end_clone(
        &self,
        binding: &Binding,
        agent: &AgentId,
        run_id: &str,
    ) -> Result<CloneRecord, SandboxError> {
        let folder = clone_folder(binding)?;
        let (_, lease) = self.clone_lease(binding, agent, run_id).await?;
        let stored = self.repo.end_clone(&lease, &folder, self.now()).await;
        self.release(&lease).await;
        Ok(stored?)
    }

    async fn live_workspace(
        &self,
        binding: &Binding,
        agent: &AgentId,
    ) -> Result<Workspace, SandboxError> {
        let workspace = self
            .lookup(binding)
            .await?
            .ok_or(SandboxError::NotAttached)?;
        self.check_member(&workspace, agent).await?;
        if workspace.state == WorkspaceState::Deleted {
            return Err(state_error(&workspace.state, &workspace.id));
        }
        Ok(workspace)
    }

    /// The workspace lease for a clone write, waiting like a tool call.
    async fn clone_lease(
        &self,
        binding: &Binding,
        agent: &AgentId,
        run_id: &str,
    ) -> Result<(Workspace, LeaseToken), SandboxError> {
        let _admitted = self.gate.admit()?;
        let workspace = self.live_workspace(binding, agent).await?;
        let holder = self.run_holder(agent, run_id);
        let lease = self.acquire_waiting(&workspace.id, &holder, None).await?;
        Ok((workspace, lease))
    }
}
