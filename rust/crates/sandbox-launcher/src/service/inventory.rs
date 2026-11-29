//! `inventory`: every workspace the launcher holds a container or volume
//! for, read from the runtime (WP-5.2). The server compares it with its
//! records and reports orphans; nothing is removed here.

use std::collections::BTreeMap;

use agentkit_sandbox_proto::launcher::{HeldWorkspace, INVENTORY_MAX, Reply};

use super::Service;
use crate::error::ServiceError;
use crate::naming::{
    LABEL_GENERATION, LABEL_WORKSPACE, WorkspaceId, managed_filter, parse_generation_label,
};

fn held(ws: &WorkspaceId) -> HeldWorkspace {
    HeldWorkspace {
        workspace_id: ws.as_str().to_owned(),
        running: None,
        has_storage: false,
    }
}

impl Service {
    pub(super) async fn inventory(&self) -> Result<Reply, ServiceError> {
        let mut found: BTreeMap<WorkspaceId, HeldWorkspace> = BTreeMap::new();
        for container in self.runtime.list_containers(&managed_filter()).await? {
            let labels = &container.labels;
            let Some(ws) = labels
                .get(LABEL_WORKSPACE)
                .and_then(|id| WorkspaceId::parse(id).ok())
            else {
                continue;
            };
            let generation = labels
                .get(LABEL_GENERATION)
                .and_then(|text| parse_generation_label(text));
            let item = found.entry(ws.clone()).or_insert_with(|| held(&ws));
            if container.is_running() {
                item.running = item.running.max(generation);
            }
        }
        // Fresh, not the usage cache: a volume created a moment ago counts.
        for name in self.runtime.volume_sizes().await?.keys() {
            if let Some(ws) = self.names.volume_workspace(name) {
                found
                    .entry(ws.clone())
                    .or_insert_with(|| held(&ws))
                    .has_storage = true;
            }
        }
        let workspaces = found.into_values().take(INVENTORY_MAX).collect();
        Ok(Reply::Inventory { workspaces })
    }
}
