//! The owner's image actions (WP-5.3): update a workspace to the current
//! image, or roll it back to its previous one while the backend still
//! boots it. A stop never changes the image; only these do.
//!
//! Order under the lease: settle an open operation, prove every machine of
//! the workspace stopped (unproven fences, INV-6), empty `/home/agent`,
//! then advance the generation with the new image in one fenced write.
//! The proof comes first because reads start machines without the lease:
//! once a generation is proven stopped the backend refuses it for good
//! (INV-5), so no machine can start between the proof and the advance, and
//! the next one starts from the new image. A crash after the reset and
//! before the advance leaves the old image with an empty home; repeating
//! the action finishes it.

use crate::error::SandboxError;
use crate::lease::LeaseToken;
use crate::workspace::{Workspace, WorkspaceState};

use super::WorkspaceService;
use super::lifecycle::Proof;
use super::prepare::state_error;
use super::types::ImageChange;
use crate::ids::WorkspaceId;

/// Which image an action moves the workspace to.
#[derive(Clone, Copy)]
enum Target {
    /// [`super::ServiceConfig::image_digest`].
    Current,
    /// The workspace's `previous_image_digest`.
    Previous,
}

impl WorkspaceService {
    /// Move `ws` to the current image. `/home/agent` is emptied and
    /// `/workspace` kept. `Unchanged` when it already runs it; `Fenced`
    /// on a fenced workspace (recover first).
    pub async fn update_image(&self, ws: &WorkspaceId) -> Result<ImageChange, SandboxError> {
        self.change_image(ws, Target::Current).await
    }

    /// Move `ws` back to the image it ran before its last change, while the
    /// backend still boots it (`sandbox_image_unavailable` otherwise).
    /// `/home/agent` is emptied again; `/workspace` is kept.
    pub async fn rollback_image(&self, ws: &WorkspaceId) -> Result<ImageChange, SandboxError> {
        self.change_image(ws, Target::Previous).await
    }

    async fn change_image(
        &self,
        ws: &WorkspaceId,
        target: Target,
    ) -> Result<ImageChange, SandboxError> {
        let holder = self.service_holder("change image");
        let lease = self.acquire_waiting(ws, &holder, None).await?;
        let result = self.change_image_leased(&lease, target).await;
        self.release(&lease).await;
        result
    }

    async fn change_image_leased(
        &self,
        lease: &LeaseToken,
        target: Target,
    ) -> Result<ImageChange, SandboxError> {
        let workspace = self.changeable(lease).await?;
        let to = self.target_digest(&workspace, target)?;
        if to == workspace.image_digest {
            return Ok(ImageChange::Unchanged {
                image_digest: to.clone(),
            });
        }
        self.settle_open(lease).await?;
        let workspace = self.changeable(lease).await?;
        match self.prove(&workspace).await? {
            Proof::Unproven { generation, reason } => {
                Err(self.fence_with(lease, &reason, generation).await)
            }
            Proof::Stopped { .. } => self.reset_and_switch(lease, &workspace, &to).await,
            Proof::NotStarted => {
                // No proof, and no sign a machine ever ran: hold the start
                // lock so no read starts one before the advance.
                let _room = self.room.lock().await;
                if self.machines.handle(&workspace.id).is_some() {
                    return Err(SandboxError::Unavailable {
                        reason: "a sandbox machine just started; try again".into(),
                    });
                }
                self.reset_and_switch(lease, &workspace, &to).await
            }
        }
    }

    /// The leased record, refused when fenced or deleted.
    async fn changeable(&self, lease: &LeaseToken) -> Result<Workspace, SandboxError> {
        let workspace = self.load(&lease.workspace_id).await?;
        if let WorkspaceState::Fenced { .. } | WorkspaceState::Deleted = workspace.state {
            return Err(state_error(&workspace.state, &workspace.id));
        }
        Ok(workspace)
    }

    fn target_digest(&self, workspace: &Workspace, target: Target) -> Result<String, SandboxError> {
        let digest =
            match target {
                Target::Current => self.config.image_digest.clone(),
                Target::Previous => workspace.previous_image_digest.clone().ok_or_else(|| {
                    SandboxError::NotFound {
                        what: format!("an earlier image of workspace {}", workspace.id),
                    }
                })?,
            };
        if !self.config.boots(&digest) {
            return Err(SandboxError::ImageUnavailable {
                image_digest: digest,
            });
        }
        Ok(digest)
    }

    /// Empty the home, then advance past the stopped generation with `to`.
    async fn reset_and_switch(
        &self,
        lease: &LeaseToken,
        workspace: &Workspace,
        to: &str,
    ) -> Result<ImageChange, SandboxError> {
        self.renew(lease).await?;
        let call = self.backend.reset_home(&workspace.id);
        self.bounded("reset_home", call).await?;
        self.renew(lease).await?;
        let next = self
            .repo
            .advance_generation(lease, workspace.generation, to, self.now())
            .await?;
        self.machines.forget(&workspace.id);
        Ok(ImageChange::Changed {
            from: workspace.image_digest.clone(),
            to: to.to_owned(),
            generation: next.generation,
        })
    }
}
