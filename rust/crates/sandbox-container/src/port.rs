//! `SandboxBackend` for [`ContainerBackend`]. Every call that takes a
//! handle checks it against the registry: a generation below the
//! served one is `StaleGeneration` (INV-8), a handle of no live machine or
//! of an unreachable one is `Unavailable`.

use agentkit_egress::DenialReason;
use agentkit_sandbox_proto::launcher::Request;
use agentkit_workspaces::{
    BackendDescriptor, BackendResource, Denial, DenialBatch, DispatchAck, FileChunk, FindFiles,
    FoundFiles, Generation, ListEntries, Listing, MachineHandle, MachineSpec, NetworkPolicy,
    Observation, OperationId, OperationRequest, ReadFile, SandboxBackend, SandboxBoundary,
    SandboxError, SearchFiles, SearchOutput, StopProof, StorageUsage, WorkspaceId,
};
use async_trait::async_trait;

use crate::backend::{ContainerBackend, check_workspace, detached};
use crate::mapping;

/// The backend family this adapter reports over the container launcher.
const KIND: &str = "container";
/// The family it reports over the microVM launcher (ADR 0040).
const MICROVM_KIND: &str = "microvm";

/// What the backend reports before its launcher described itself (or when
/// it cannot): a microVM's disks are a hard quota; a container's volume is
/// not, so the service checks usage. The boundary is assumed to be the
/// weakest, unverified, so it is never overstated (ADR 0057 §5.1).
pub(crate) fn descriptor(microvm_disk_bytes: Option<u64>) -> BackendDescriptor {
    BackendDescriptor {
        kind: if microvm_disk_bytes.is_some() {
            MICROVM_KIND
        } else {
            KIND
        }
        .to_owned(),
        supports_status_after_host_loss: false,
        enforces_disk_quota: microvm_disk_bytes.is_some(),
        boundary: SandboxBoundary::SharedKernel,
        boundary_verified: false,
        unmet: Vec::new(),
    }
}

#[async_trait]
impl SandboxBackend for ContainerBackend {
    fn describe(&self) -> BackendDescriptor {
        self.inner
            .described()
            .unwrap_or_else(|| descriptor(self.inner.config.microvm_disk_bytes))
    }

    async fn fence(&self, ws: &WorkspaceId, fence_epoch: u64) -> Result<(), SandboxError> {
        check_workspace(ws)?;
        let (inner, ws) = (self.inner.clone(), ws.clone());
        detached(async move { inner.fence(&ws, fence_epoch).await }).await
    }

    async fn ensure_machine(&self, spec: &MachineSpec) -> Result<MachineHandle, SandboxError> {
        check_workspace(&spec.workspace_id)?;
        let config = &self.inner.config;
        let installed = config.image_digest.as_ref().is_none_or(|current| {
            *current == spec.image_digest
                || config.retained_image_digests.contains(&spec.image_digest)
        });
        if !installed {
            return Err(SandboxError::ImageUnavailable {
                image_digest: spec.image_digest.clone(),
            });
        }
        let (inner, spec) = (self.inner.clone(), spec.clone());
        detached(async move { inner.ensure(&spec).await }).await
    }

    async fn dispatch(
        &self,
        m: &MachineHandle,
        op: &OperationRequest,
    ) -> Result<DispatchAck, SandboxError> {
        if op.workspace_id != m.workspace_id {
            return Err(SandboxError::Backend {
                reason: format!("operation {} names another workspace", op.id),
            });
        }
        if op.generation != m.generation {
            return Err(SandboxError::StaleGeneration {
                requested: op.generation,
                current: m.generation,
            });
        }
        check_workspace(&m.workspace_id)?;
        let machine = self.inner.admit_dispatch(m, op).await?;
        machine.dispatch(op).await
    }

    async fn observe(
        &self,
        m: &MachineHandle,
        id: &OperationId,
        after_seq: u64,
    ) -> Result<Observation, SandboxError> {
        self.inner.registry.machine(m)?.observe(id, after_seq).await
    }

    async fn cancel(&self, m: &MachineHandle, id: &OperationId) -> Result<(), SandboxError> {
        self.inner.registry.machine(m)?.cancel(id).await
    }

    async fn read_file(
        &self,
        m: &MachineHandle,
        req: &ReadFile,
    ) -> Result<FileChunk, SandboxError> {
        self.inner.registry.machine(m)?.read(req).await
    }

    async fn list(&self, m: &MachineHandle, req: &ListEntries) -> Result<Listing, SandboxError> {
        self.inner.registry.machine(m)?.list(req).await
    }

    async fn guest_protocol(&self, m: &MachineHandle) -> Result<u32, SandboxError> {
        Ok(self.inner.registry.machine(m)?.protocol)
    }

    async fn find(&self, m: &MachineHandle, req: &FindFiles) -> Result<FoundFiles, SandboxError> {
        self.inner.registry.machine(m)?.find(req).await
    }

    async fn search(
        &self,
        m: &MachineHandle,
        req: &SearchFiles,
    ) -> Result<SearchOutput, SandboxError> {
        self.inner.registry.machine(m)?.search(req).await
    }

    async fn stop_machine(
        &self,
        ws: &WorkspaceId,
        generation: Generation,
    ) -> Result<StopProof, SandboxError> {
        check_workspace(ws)?;
        let (inner, ws) = (self.inner.clone(), ws.clone());
        detached(async move { Ok(inner.stop(&ws, generation).await) }).await
    }

    async fn apply_network_policy(
        &self,
        m: &MachineHandle,
        p: &NetworkPolicy,
    ) -> Result<(), SandboxError> {
        let machine = self.inner.registry.machine(m)?;
        let targets = mapping::targets(p)?;
        if !targets.is_empty() && self.inner.config.network_budget_dir.is_none() {
            return Err(SandboxError::Unavailable {
                reason: "a durable network budget directory is required".into(),
            });
        }
        machine.with_egress(|proxy| proxy.set_policy(targets))
    }

    /// The proxy's denials after `cursor`, keeping address blocks for
    /// diagnostics and ungranted hosts for owner approval: a full tunnel table, an SNI
    /// mismatch or a spent byte budget is not a request for a new host.
    /// They stay in the proxy's own denial log. The cursor is
    /// the proxy's latest sequence, so a skipped refusal is never read
    /// again.
    async fn drain_denials(
        &self,
        m: &MachineHandle,
        cursor: u64,
    ) -> Result<DenialBatch, SandboxError> {
        let machine = self.inner.registry.machine(m)?;
        let batch = machine.with_egress(|proxy| proxy.drain(cursor))?;
        let denials = batch
            .denials
            .into_iter()
            // Only a host that is not granted becomes an owner request. A
            // limit hit, a TLS name that differs from a granted host or a
            // spent byte budget is a refusal of something already decided,
            // not a new host to ask about: a grant cannot fix it. The match
            // is exhaustive so a new reason must be classified here.
            .filter(|record| report_denial(record.reason))
            .map(|record| Denial {
                blocked_address: record.reason == DenialReason::BlockedAddress,
                host: record.host,
                port: record.port,
                operation_id: record.operation_id.map(OperationId::new),
                at: record.at_ms,
            })
            .collect();
        Ok(DenialBatch {
            denials,
            cursor: batch.cursor,
        })
    }

    async fn storage_usage(&self, ws: &WorkspaceId) -> Result<StorageUsage, SandboxError> {
        check_workspace(ws)?;
        self.inner.usage(ws).await
    }

    async fn reset_home(&self, ws: &WorkspaceId) -> Result<(), SandboxError> {
        let workspace_id = check_workspace(ws)?.to_owned();
        let (inner, ws) = (self.inner.clone(), ws.clone());
        let request = Request::ResetHome { workspace_id };
        detached(async move { inner.volumes(&ws, request).await }).await
    }

    async fn destroy_storage(&self, ws: &WorkspaceId) -> Result<(), SandboxError> {
        let workspace_id = check_workspace(ws)?.to_owned();
        let (inner, ws) = (self.inner.clone(), ws.clone());
        let request = Request::Destroy { workspace_id };
        detached(async move { inner.volumes(&ws, request).await }).await
    }

    async fn inventory(&self) -> Result<Vec<BackendResource>, SandboxError> {
        let inner = self.inner.clone();
        let held = detached(async move {
            inner
                .launcher
                .inventory()
                .await
                .map_err(|failure| mapping::launcher(failure, None))
        })
        .await?;
        Ok(held
            .into_iter()
            .filter(|item| agentkit_sandbox_proto::valid_workspace_id(&item.workspace_id))
            .map(|item| BackendResource {
                workspace_id: WorkspaceId::new(item.workspace_id),
                running: item.running.map(Generation),
                has_storage: item.has_storage,
            })
            .collect())
    }
}

/// Address blocks stay visible to backend diagnostics. The service suppresses
/// them when constructing approval requests.
fn report_denial(reason: DenialReason) -> bool {
    match reason {
        DenialReason::NotGranted | DenialReason::BlockedAddress => true,
        DenialReason::Limit
        | DenialReason::SniMismatch
        | DenialReason::HostBudget
        | DenialReason::TotalBudget
        | DenialReason::WorkspaceBudget => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_ungranted_host_becomes_an_report_denial() {
        assert!(report_denial(DenialReason::NotGranted));
        assert!(report_denial(DenialReason::BlockedAddress));
        for reason in [
            DenialReason::Limit,
            DenialReason::SniMismatch,
            DenialReason::HostBudget,
            DenialReason::TotalBudget,
            DenialReason::WorkspaceBudget,
        ] {
            assert!(!report_denial(reason), "{reason} must not prompt a grant");
        }
    }

    #[test]
    fn a_microvm_launcher_reports_its_kind_and_a_hard_quota() {
        let container = descriptor(None);
        assert_eq!(
            (container.kind.as_str(), container.enforces_disk_quota),
            ("container", false)
        );
        let vm = descriptor(Some(20 << 30));
        assert_eq!(
            (vm.kind.as_str(), vm.enforces_disk_quota),
            ("microvm", true)
        );
        assert!(!vm.supports_status_after_host_loss);
    }
}
