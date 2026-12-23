//! [`ContainerBackend`]: the `SandboxBackend` port over the launcher, one
//! guest channel per machine and one egress proxy per machine.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agentkit_egress::EgressPorts;
use agentkit_sandbox_proto::launcher::{LauncherErrorCode, Request};
use agentkit_sandbox_proto::valid_workspace_id;
use agentkit_workspaces::{
    Generation, MachineHandle, MachineSpec, OperationRequest, SandboxError, StopProof,
    StorageUsage, WorkspaceId,
};

use crate::config::{ContainerBackendConfig, ContainerConfigError};
use crate::describe::Described;
use crate::guest::lease_allows_dispatch;
use crate::launcher::{LauncherClient, LauncherFailure};
use crate::machine::{Machine, Now};
use crate::mapping;
use crate::registry::{Admission, Registry};

/// The Track B server backend (ADR 0039). Cheap to clone; clones share
/// every machine.
///
/// - `describe`: kind `container`; no status after host loss (the
///   supervisor ends everything when its channel closes); no hard disk
///   quota (the service checks usage). Over the microVM launcher
///   (`microvm_disk_bytes` set): kind `microvm` and a hard quota, the
///   workspace and home disk sizes together, which is what usage counts.
/// - A machine whose channel failed, or whose guest broke the protocol,
///   is unreachable: its calls answer `Unavailable` until it is stopped,
///   and `ensure_machine` answers its generation stale, so the service
///   proves it stopped and moves to the next one. An exec the guest still
///   reports running past its `timeout_ms` plus 30 s (the egress ports'
///   clock) is cancelled and makes the machine unreachable too.
/// - Container storage usage comes from the launcher's volume sizes,
///   measured outside the workload. MicroVM usage keeps the guest walk and
///   falls back to launcher disk sizes when that walk is incomplete.
/// - `fence`, `ensure_machine` and `stop_machine` run to the end in their own task
///   even when the caller stops waiting, so a started container is never
///   left half connected and a stop is never abandoned.
/// - Dropping the backend closes every channel; each supervisor then ends
///   its processes and exits, and the container stops with it.
#[derive(Clone)]
pub struct ContainerBackend {
    pub(crate) inner: Arc<Inner>,
}

impl std::fmt::Debug for ContainerBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContainerBackend")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

pub(crate) struct Inner {
    pub(crate) config: ContainerBackendConfig,
    pub(crate) ports: EgressPorts,
    pub(crate) launcher: LauncherClient,
    pub(crate) registry: Registry,
    /// The clock of `ports.runtime`, for lease and exec deadlines.
    pub(crate) now: Now,
    /// What the launcher said its machines are, once probed.
    pub(crate) described: Described,
    serial: AtomicU64,
}

impl ContainerBackend {
    /// A backend over `config`, with `ports` for every egress proxy.
    pub fn new(
        config: ContainerBackendConfig,
        ports: EgressPorts,
    ) -> Result<Self, ContainerConfigError> {
        config.validate()?;
        let launcher = LauncherClient::new(config.launcher_socket.clone(), config.launcher_timeout);
        let runtime = ports.runtime.clone();
        let now: Now = Arc::new(move || runtime.now_ms());
        let inner = Inner {
            config,
            ports,
            launcher,
            registry: Registry::default(),
            now,
            described: Described::default(),
            serial: AtomicU64::new(1),
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }
}

/// A workspace id the launcher can build names from.
pub(crate) fn check_workspace(ws: &WorkspaceId) -> Result<&str, SandboxError> {
    if valid_workspace_id(ws.as_str()) {
        Ok(ws.as_str())
    } else {
        Err(SandboxError::Backend {
            reason: format!("workspace id {ws} cannot name a container"),
        })
    }
}

/// Run `work` in its own task so it completes even if the caller stops
/// waiting.
pub(crate) async fn detached<T, F>(work: F) -> Result<T, SandboxError>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, SandboxError>> + Send + 'static,
{
    match tokio::spawn(work).await {
        Ok(outcome) => outcome,
        Err(error) => Err(SandboxError::Backend {
            reason: format!("the backend task failed: {error}"),
        }),
    }
}

impl Inner {
    pub(crate) fn next_serial(&self) -> u64 {
        self.serial.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) async fn ensure(&self, spec: &MachineSpec) -> Result<MachineHandle, SandboxError> {
        let ws = &spec.workspace_id;
        let _lifecycle = self.registry.lifecycle(ws).await;
        self.persist_epoch(ws, spec.fence_epoch).await?;
        if let Some(machine) = self.registry.live(ws)
            && machine.unreachable().is_none()
        {
            self.fence_machine(&machine, spec.fence_epoch).await?;
        }
        if let Admission::Live(handle) = self.registry.admit(spec)? {
            return Ok(handle);
        }
        let machine = self.start(spec).await?;
        let handle = machine.handle.clone();
        self.registry.install(machine);
        Ok(handle)
    }

    pub(crate) async fn fence(
        &self,
        ws: &WorkspaceId,
        fence_epoch: u64,
    ) -> Result<(), SandboxError> {
        let _lifecycle = self.registry.lifecycle(ws).await;
        self.persist_epoch(ws, fence_epoch).await?;
        if let Some(machine) = self.registry.live(ws) {
            return self.fence_machine(&machine, fence_epoch).await;
        }
        // A previous adapter instance may still own the channel. The launcher
        // must prove its guest stopped before this ownership change is safe.
        let running = self
            .launcher
            .running(ws.as_str())
            .await
            .map_err(|failure| mapping::launcher(failure, None))?;
        match running {
            Some(generation) => {
                self.stop_for_fence(ws, Generation(generation), fence_epoch)
                    .await
            }
            None => self.persist_epoch(ws, fence_epoch).await,
        }
    }

    pub(crate) async fn admit_dispatch(
        &self,
        handle: &MachineHandle,
        op: &OperationRequest,
    ) -> Result<Arc<Machine>, SandboxError> {
        let ws = &handle.workspace_id;
        self.check_dispatch_lease(op)?;
        // A successor adapter may already have stopped this handle's guest.
        // Check the durable epoch before inferring anything from the channel.
        self.persist_epoch(ws, op.fence_epoch).await?;
        let _lifecycle = self.registry.lifecycle(ws).await;
        self.registry.check_epoch(ws, op.fence_epoch)?;
        self.check_dispatch_lease(op)?;
        let machine = self.registry.machine(handle)?;
        self.fence_machine(&machine, op.fence_epoch).await?;
        self.registry.machine(handle)
    }

    fn check_dispatch_lease(&self, op: &OperationRequest) -> Result<(), SandboxError> {
        if lease_allows_dispatch(op.lease_expires_at, (self.now)()) {
            return Ok(());
        }
        Err(SandboxError::StaleEpoch {
            requested: op.fence_epoch,
            current: self.registry.epoch(&op.workspace_id),
        })
    }

    /// Ask the launcher even when we know this epoch locally. Another
    /// adapter can advance the floor on the same launcher.
    async fn persist_epoch(&self, ws: &WorkspaceId, requested: u64) -> Result<(), SandboxError> {
        self.registry.check_epoch(ws, requested)?;
        let current = self
            .launcher
            .fence(ws.as_str(), requested)
            .await
            .map_err(|failure| mapping::launcher(failure, None))?;
        self.registry.record_epoch(ws, current);
        self.registry.check_epoch(ws, requested)
    }

    /// A guest which cannot confirm revocation must be stopped before
    /// admitting the next owner. Keep its registration until the stop is
    /// proven so a retry can recover a failed stop.
    async fn fence_machine(&self, machine: &Machine, fence_epoch: u64) -> Result<(), SandboxError> {
        if machine.fence(fence_epoch).await.is_ok() {
            return Ok(());
        }
        machine
            .channel
            .close("the guest could not confirm its ownership epoch");
        machine.shutdown().await;
        let ws = &machine.handle.workspace_id;
        let generation = machine.handle.generation;
        self.stop_for_fence(ws, generation, fence_epoch).await?;
        self.registry.take(ws, generation);
        Ok(())
    }

    async fn stop_for_fence(
        &self,
        ws: &WorkspaceId,
        generation: Generation,
        fence_epoch: u64,
    ) -> Result<(), SandboxError> {
        // Check the floor atomically with the stop, since inspection may
        // have reported a successor's machine.
        match self
            .stop_container(ws, generation, Some(fence_epoch))
            .await?
        {
            StopProof::Stopped => Ok(()),
            StopProof::Unproven { reason } => Err(SandboxError::Unavailable {
                reason: format!("could not prove the previous guest of {ws} stopped: {reason}"),
            }),
        }
    }

    pub(crate) async fn stop(&self, ws: &WorkspaceId, generation: Generation) -> StopProof {
        let _lifecycle = self.registry.lifecycle(ws).await;
        if let Some(machine) = self.registry.take(ws, generation) {
            machine.shutdown().await;
        }
        self.stop_container(ws, generation, None)
            .await
            .unwrap_or_else(|error| StopProof::Unproven {
                reason: error.to_string(),
            })
    }

    /// Ask the launcher to stop the container of `generation`; record a
    /// proof.
    pub(crate) async fn stop_container(
        &self,
        ws: &WorkspaceId,
        generation: Generation,
        if_epoch: Option<u64>,
    ) -> Result<StopProof, SandboxError> {
        let grace = self.config.stop_grace_ms;
        let stopped = self
            .launcher
            .stop(ws.as_str(), generation.0, grace, if_epoch)
            .await
            .map_err(|failure| {
                if let LauncherFailure::Fenced { current, .. } = &failure {
                    self.registry.record_epoch(ws, *current);
                }
                mapping::launcher(failure, None)
            })?;
        if stopped.proven {
            self.registry.proven(ws, generation);
            return Ok(StopProof::Stopped);
        }
        Ok(StopProof::Unproven {
            reason: stopped
                .reason
                .unwrap_or_else(|| "the launcher could not prove the container gone".to_owned()),
        })
    }

    /// `reset_home` or `destroy`: refused while a machine of `ws` runs
    /// here, and by the launcher while a container of it exists. A volume
    /// that does not exist is already in the asked-for state.
    pub(crate) async fn volumes(
        &self,
        ws: &WorkspaceId,
        request: Request,
    ) -> Result<(), SandboxError> {
        let _lifecycle = self.registry.lifecycle(ws).await;
        if let Some(machine) = self.registry.live(ws) {
            return Err(SandboxError::Backend {
                reason: format!(
                    "generation {} of {ws} still runs; stop it first",
                    machine.handle.generation
                ),
            });
        }
        match self.launcher.done(request).await {
            Ok(()) => Ok(()),
            Err(LauncherFailure::Refused(error)) if error.code == LauncherErrorCode::NotFound => {
                Ok(())
            }
            Err(failure) => Err(mapping::launcher(failure, None)),
        }
    }

    /// Container usage always comes from launcher volume sizes, measured
    /// outside the workload's reach. MicroVMs retain guest accounting and
    /// fall back to the launcher when it is incomplete. A live workspace
    /// that the launcher cannot measure fails closed.
    pub(crate) async fn usage(&self, ws: &WorkspaceId) -> Result<StorageUsage, SandboxError> {
        let quota_bytes = self
            .config
            .microvm_disk_bytes
            .unwrap_or_else(|| self.registry.quota_bytes(ws));
        let registered = self.registry.live(ws);
        let has_registered = registered.is_some();
        let live = registered.filter(|m| m.unreachable().is_none());
        if self.config.microvm_disk_bytes.is_none() {
            let used_bytes = match self.launcher.usage(ws.as_str()).await {
                Ok((workspace, home)) => workspace.saturating_add(home),
                Err(LauncherFailure::Refused(error))
                    if error.code == LauncherErrorCode::NotFound && !has_registered =>
                {
                    0
                }
                Err(failure) => return Err(mapping::launcher(failure, None)),
            };
            return Ok(StorageUsage {
                used_bytes,
                quota_bytes,
            });
        }
        let mut guest_incomplete = false;
        if let Some(machine) = live {
            match machine.usage().await {
                Ok(Some(used_bytes)) => {
                    return Ok(StorageUsage {
                        used_bytes,
                        quota_bytes,
                    });
                }
                Ok(None) => guest_incomplete = true,
                Err(_) => {}
            }
        }
        let used_bytes = match self.launcher.usage(ws.as_str()).await {
            Ok((workspace, home)) => workspace.saturating_add(home),
            Err(LauncherFailure::Refused(error))
                if error.code == LauncherErrorCode::NotFound && !guest_incomplete =>
            {
                0
            }
            Err(failure) => return Err(mapping::launcher(failure, None)),
        };
        Ok(StorageUsage {
            used_bytes,
            quota_bytes,
        })
    }
}
