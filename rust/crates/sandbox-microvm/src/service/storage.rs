//! `inspect`, `usage`, `reset_home` and `destroy`. The last two refuse
//! while a machine of the workspace is held, running or exited, until a
//! stop proved it gone. `destroy` keeps the generation and ownership
//! fences (see [`crate::state`]) and removes the machine directories still left.

use std::collections::BTreeMap;
use std::time::Duration;

use agentkit_sandbox_proto::launcher::{HeldWorkspace, INVENTORY_MAX, Reply};

use super::Service;
use crate::error::ServiceError;
use crate::naming::WorkspaceId;

fn held(ws: &str, running: Option<u64>, has_storage: bool) -> HeldWorkspace {
    HeldWorkspace {
        workspace_id: ws.to_owned(),
        running,
        has_storage,
    }
}

impl Service {
    pub(super) async fn inspect(&self, ws: &str) -> Result<Reply, ServiceError> {
        let ws = WorkspaceId::parse(ws)?;
        let _guard = self.locks.lock(&ws).await;
        let record = self.state.get(&ws).await;
        let running = match self.machine(&ws) {
            Some(machine) if machine.running() => Some(machine.generation),
            // A VM can outlive its helper and remain attached to the disks.
            Some(machine) if self.disks_released(&ws, Duration::ZERO).await.is_err() => {
                Some(machine.generation)
            }
            Some(_) => None,
            None => record.helper.map(|helper| helper.generation),
        };
        Ok(Reply::Inspected {
            running,
            stopped_through: (record.stopped_through > 0).then_some(record.stopped_through),
        })
    }

    /// Every workspace with a running machine or a disk file (WP-5.2).
    /// Changes nothing.
    pub(super) fn inventory(&self) -> Result<Reply, ServiceError> {
        let mut found: BTreeMap<String, HeldWorkspace> = BTreeMap::new();
        for ws in self
            .disks
            .held()
            .map_err(|error| ServiceError::Local(format!("disks unreadable: {error}")))?
        {
            found.insert(ws.as_str().to_owned(), held(ws.as_str(), None, true));
        }
        for (ws, generation) in self.running_machines() {
            found
                .entry(ws.clone())
                .or_insert_with(|| held(&ws, None, false))
                .running = Some(generation);
        }
        let workspaces = found.into_values().take(INVENTORY_MAX).collect();
        Ok(Reply::Inventory { workspaces })
    }

    /// Allocated bytes of both disks.
    pub(super) fn usage(&self, ws: &str) -> Result<Reply, ServiceError> {
        let ws = WorkspaceId::parse(ws)?;
        let (workspace_bytes, home_bytes) = self
            .disks
            .usage(&ws)
            .map_err(|error| ServiceError::Local(format!("disk usage unreadable: {error}")))?;
        Ok(Reply::Usage {
            workspace_bytes,
            home_bytes,
        })
    }

    pub(super) async fn reset_home(&self, ws: &str) -> Result<(), ServiceError> {
        let ws = WorkspaceId::parse(ws)?;
        let _guard = self.locks.lock(&ws).await;
        self.refuse_if_held(&ws)?;
        let _slot = self.creating.lock().await;
        self.admit_storage(&ws)?;
        self.disks
            .reset_home(&ws)
            .map_err(|error| ServiceError::Local(format!("home disk not reset: {error}")))
    }

    pub(super) async fn destroy(&self, ws: &str) -> Result<(), ServiceError> {
        let ws = WorkspaceId::parse(ws)?;
        let _guard = self.locks.lock(&ws).await;
        self.refuse_if_held(&ws)?;
        let _slot = self.creating.lock().await;
        self.disks
            .destroy(&ws)
            .map_err(|error| ServiceError::Local(format!("disks not removed: {error}")))?;
        let record = self.state.get(&ws).await;
        let generations = [record.created_through, record.stopped_through];
        for generation in generations.into_iter().filter(|g| *g > 0) {
            self.sockets
                .remove(ws.as_str(), generation)
                .map_err(|error| {
                    ServiceError::Local(format!("socket directory not removed: {error}"))
                })?;
        }
        Ok(())
    }

    fn refuse_if_held(&self, ws: &WorkspaceId) -> Result<(), ServiceError> {
        match self.machine(ws) {
            None => Ok(()),
            Some(machine) => {
                let state = if machine.running() { "runs" } else { "exited" };
                Err(ServiceError::Busy(format!(
                    "the machine of generation {} {state}; stop it first",
                    machine.generation
                )))
            }
        }
    }
}
