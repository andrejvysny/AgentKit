//! The launcher's requests over a [`RuntimeApi`]. Every request checks
//! its workspace id and generation before it builds a name or path;
//! `ensure`, `fence`, `stop`, `reset_home` and `destroy` hold the
//! workspace's lock for their whole run.
//!
//! What the launcher reads from the runtime it re-checks itself: a listed
//! container belongs to a workspace only when its workspace label says so,
//! and a container whose generation label is missing or malformed blocks
//! every decision that needs the workspace empty or a generation absent.

mod ensure;
mod inventory;
mod oci;
mod stop;
mod storage;

use std::sync::Arc;

use agentkit_sandbox_proto::launcher::{Reply, Request};

use crate::config::{Config, OciRuntime};
use crate::dirs::SocketDirs;
use crate::error::{ServiceError, bounded};
use crate::locks::WorkspaceLocks;
use crate::naming::{
    LABEL_GENERATION, LABEL_IMAGE, LABEL_WORKSPACE, Names, WorkspaceId, check_fence_epoch,
    managed_filter, parse_generation_label, workspace_filter,
};
use crate::runtime::{ContainerSummary, Engine, RuntimeApi, RuntimeError};
use crate::seccomp::{self, Delivery};
use crate::state::StateStore;
use crate::trust::TrustRoot;
use crate::usage::UsageCache;

/// The request handler shared by every connection.
pub(crate) struct Service {
    config: Arc<Config>,
    runtime: Arc<dyn RuntimeApi>,
    state: StateStore,
    locks: WorkspaceLocks,
    usage: UsageCache,
    dirs: SocketDirs,
    names: Names,
    /// Where checked directory walks start (the state directory's).
    trust: TrustRoot,
    /// Held from the capacity count to the create, so two workspaces never
    /// both take the last of `max_containers`.
    creating: tokio::sync::Mutex<()>,
    /// The runtime on the socket, read before the first create. Only a
    /// successful answer is kept.
    engine: tokio::sync::OnceCell<Engine>,
    /// The OCI runtime new containers get, once chosen
    /// ([`Service::oci_runtime`]). Only a successful choice is kept.
    oci: tokio::sync::OnceCell<Option<OciRuntime>>,
}

/// One container of a workspace, as the launcher reads it.
#[derive(Debug, Clone)]
struct Found {
    id: String,
    /// `None` when the generation label is missing or malformed.
    generation: Option<u64>,
    state: String,
    running: bool,
    image: Option<String>,
}

impl From<ContainerSummary> for Found {
    fn from(summary: ContainerSummary) -> Self {
        let generation = summary
            .labels
            .get(LABEL_GENERATION)
            .and_then(|text| parse_generation_label(text));
        Self {
            running: summary.is_running(),
            image: summary.labels.get(LABEL_IMAGE).cloned(),
            id: summary.id,
            generation,
            state: summary.state,
        }
    }
}

impl Service {
    /// `trust` is where checked directory walks start
    /// ([`TrustRoot::system`] outside tests).
    pub(crate) fn new(
        config: Arc<Config>,
        runtime: Arc<dyn RuntimeApi>,
        state: StateStore,
        trust: TrustRoot,
    ) -> Self {
        let dirs = SocketDirs::new(
            config.socket_host_dir.clone(),
            config.server_uid,
            config.server_gid,
            trust.clone(),
        );
        let names = Names::new(&config.name_prefix);
        Self {
            config,
            runtime,
            state,
            locks: WorkspaceLocks::default(),
            usage: UsageCache::default(),
            dirs,
            names,
            trust,
            creating: tokio::sync::Mutex::new(()),
            engine: tokio::sync::OnceCell::new(),
            oci: tokio::sync::OnceCell::new(),
        }
    }

    /// The state directory and every directory above it, checked again as
    /// at startup ([`TrustRoot::open_checked`]) before recording an epoch
    /// or a new container generation.
    fn check_state_dir(&self) -> Result<(), ServiceError> {
        let own_uid = agentkit_sys::effective_uid()
            .map_err(|error| ServiceError::Local(error.to_string()))?;
        self.trust
            .open_checked(&self.config.state_dir, own_uid)
            .map(drop)
            .map_err(|error| ServiceError::Local(format!("state directory refused: {error}")))
    }

    /// How the pinned seccomp profile reaches this runtime: inline for
    /// Docker; for Podman a file in the state directory, written again
    /// before every create. Call after [`Service::check_state_dir`]. An
    /// unknown or unreachable runtime refuses the create.
    async fn seccomp_delivery(&self) -> Result<Delivery, ServiceError> {
        let engine = *self
            .engine
            .get_or_try_init(|| self.runtime.engine())
            .await?;
        match engine {
            Engine::Docker => Ok(Delivery::Inline),
            Engine::Podman => {
                let dir = self.config.state_dir.clone();
                tokio::task::spawn_blocking(move || seccomp::write_profile(&dir))
                    .await
                    .map_err(|error| ServiceError::Local(error.to_string()))?
                    .map_err(|error| {
                        ServiceError::Local(format!("cannot write the seccomp profile: {error}"))
                    })
            }
        }
    }

    /// Answer one request. Never panics on request content; every failure
    /// is an error reply.
    pub(crate) async fn handle(&self, request: Request) -> Reply {
        let summary = describe(&request);
        let outcome = match request {
            Request::Ensure {
                workspace_id,
                generation,
                fence_epoch,
                image_digest,
                tier,
            } => {
                self.ensure(&workspace_id, generation, fence_epoch, &image_digest, &tier)
                    .await
            }
            Request::Fence {
                workspace_id,
                fence_epoch,
            } => self.fence(&workspace_id, fence_epoch).await,
            Request::Stop {
                workspace_id,
                generation,
                grace_ms,
                if_epoch,
            } => {
                self.stop(&workspace_id, generation, grace_ms, if_epoch)
                    .await
            }
            Request::Inspect { workspace_id } => self.inspect(&workspace_id).await,
            Request::Usage { workspace_id } => self.usage(&workspace_id).await,
            Request::ResetHome { workspace_id } => {
                self.reset_home(&workspace_id).await.map(|()| Reply::Done)
            }
            Request::Destroy { workspace_id } => {
                self.destroy(&workspace_id).await.map(|()| Reply::Done)
            }
            Request::Inventory => self.inventory().await,
            Request::Describe => self.describe().await,
        };
        let reply = outcome.unwrap_or_else(|error| Reply::Error(error.to_wire()));
        if let Some(summary) = summary {
            log(&format!("{summary}: {}", outcome_text(&reply)));
        }
        reply
    }

    async fn fence(&self, ws: &str, fence_epoch: u64) -> Result<Reply, ServiceError> {
        let ws = WorkspaceId::parse(ws)?;
        let fence_epoch = check_fence_epoch(fence_epoch)?;
        let _guard = self.locks.lock(&ws).await;
        let current = self.state.get(&ws).await.fence_epoch;
        self.advance_fence_epoch(&ws, current, fence_epoch).await?;
        Ok(Reply::Fenced {
            current: current.max(fence_epoch),
        })
    }

    /// Advance the durable ownership epoch while the workspace lock is held.
    async fn advance_fence_epoch(
        &self,
        ws: &WorkspaceId,
        current: u64,
        fence_epoch: u64,
    ) -> Result<(), ServiceError> {
        if fence_epoch > current {
            self.check_state_dir()?;
            self.state
                .record_fence_epoch(ws, fence_epoch)
                .await
                .map_err(|error| ServiceError::Local(error.to_string()))?;
        }
        Ok(())
    }

    /// Count what the runtime holds at startup. Changes nothing.
    pub(crate) async fn reconcile(&self) -> Result<String, ServiceError> {
        let all = self.runtime.list_containers(&managed_filter()).await?;
        let running = all.iter().filter(|c| c.is_running()).count();
        Ok(format!(
            "{} managed containers ({running} running), {} workspace records",
            all.len(),
            self.state.len().await
        ))
    }

    async fn inspect(&self, ws: &str) -> Result<Reply, ServiceError> {
        let ws = WorkspaceId::parse(ws)?;
        let _guard = self.locks.lock(&ws).await;
        let found = self.containers(&ws).await?;
        let fence = self.state.get(&ws).await;
        let mut running = None;
        // A paused or restarting container can still resume. An unreadable
        // label must never turn a potentially live container into absence.
        for container in found
            .iter()
            .filter(|container| !matches!(container.state.as_str(), "created" | "exited" | "dead"))
        {
            let generation = container.generation.ok_or_else(|| {
                ServiceError::Runtime(RuntimeError::Malformed(format!(
                    "container {} has an unreadable generation",
                    short(&container.id)
                )))
            })?;
            running = running.max(Some(generation));
        }
        Ok(Reply::Inspected {
            running,
            stopped_through: (fence.stopped_through > 0).then_some(fence.stopped_through),
        })
    }

    async fn usage(&self, ws: &str) -> Result<Reply, ServiceError> {
        let ws = WorkspaceId::parse(ws)?;
        let sizes = self.usage.sizes(self.runtime.as_ref()).await?;
        let size = |name: String| match sizes.get(&name) {
            None => Ok(0),
            Some(Some(bytes)) => Ok(*bytes),
            Some(None) => Err(ServiceError::Runtime(RuntimeError::Malformed(format!(
                "the runtime reports no size for volume {name}"
            )))),
        };
        Ok(Reply::Usage {
            workspace_bytes: size(self.names.workspace_volume(&ws))?,
            home_bytes: size(self.names.home_volume(&ws))?,
        })
    }

    /// Every container labelled with `ws`, re-checked on this side.
    async fn containers(&self, ws: &WorkspaceId) -> Result<Vec<Found>, ServiceError> {
        let listed = self.runtime.list_containers(&workspace_filter(ws)).await?;
        Ok(listed
            .into_iter()
            .filter(|c| c.labels.get(LABEL_WORKSPACE).map(String::as_str) == Some(ws.as_str()))
            .map(Found::from)
            .collect())
    }
}

/// What a mutating request names, for the log; `None` for reads.
fn describe(request: &Request) -> Option<String> {
    let text = match request {
        Request::Ensure {
            workspace_id,
            generation,
            ..
        } => format!("ensure {} g{generation}", bounded(workspace_id)),
        Request::Fence {
            workspace_id,
            fence_epoch,
        } => format!("fence {} epoch {fence_epoch}", bounded(workspace_id)),
        Request::Stop {
            workspace_id,
            generation,
            ..
        } => format!("stop {} g{generation}", bounded(workspace_id)),
        Request::ResetHome { workspace_id } => format!("reset_home {}", bounded(workspace_id)),
        Request::Destroy { workspace_id } => format!("destroy {}", bounded(workspace_id)),
        Request::Inspect { .. }
        | Request::Usage { .. }
        | Request::Inventory
        | Request::Describe => return None,
    };
    Some(text)
}

fn outcome_text(reply: &Reply) -> String {
    match reply {
        // Never the channel token.
        Reply::Ensured { container_id, .. } => format!("ensured {}", short(container_id)),
        Reply::Stopped { proven, reason } => match reason {
            Some(reason) => format!("stopped proven={proven} ({reason})"),
            None => format!("stopped proven={proven}"),
        },
        Reply::Error(error) => format!("refused {:?}: {}", error.code, error.message),
        other => format!("{other:?}"),
    }
}

/// The first 12 characters of a container id, as the runtimes show it.
fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// One line on stderr. Names workspaces, generations and container ids;
/// never a request body or a full runtime answer.
pub(crate) fn log(message: &str) {
    eprintln!("agentkit-sandbox-launcher: {message}");
}

#[cfg(test)]
mod tests;
