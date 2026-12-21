//! Which OCI runtime new containers get, and what the launcher says about
//! its machines (ADR 0057 §3, §5.1). Host-side checks only; nothing a
//! guest reports is read.
//!
//! - `runc`, `crun` or unset: used as configured, with no check.
//! - `runsc`: every create re-reads `GET /info`; its complete argument
//!   vector must be shown and must be exactly the vetted security flags.
//! - `auto`: `runsc` when it passes those checks, otherwise no runtime
//!   field. A `runsc` with refused arguments is refused, never passed over.
//!   Once a container was created under runsc (recorded in the state
//!   directory), `auto` without runsc refuses rather than fall back.
//!
//! A failed `GET /info` is not "runsc absent": nothing is chosen and the
//! create is refused. Runtime arguments are checked at each create. The
//! per-container inspect below still checks the runtime name on every
//! create, but not the arguments.
//!
//! Under runsc, every created container is inspected between create and
//! start: `HostConfig.Runtime` must be `runsc`, or the container is removed
//! before it ever runs. A running container `ensure` would reuse is
//! inspected the same way and refused `busy` when it runs under another
//! runtime. Under any other runtime nothing is inspected: the boundary
//! claimed for it is the weakest anyway.

use agentkit_sandbox_proto::launcher::{
    Boundary, DESCRIBE_TEXT_MAX_BYTES, Description, RecordedItem, Reply,
};

use super::{Service, log};
use crate::config::{OciRuntime, OciRuntimeChoice};
use crate::error::{ServiceError, bounded};
use crate::runtime::{RuntimeArgs, RuntimeInfo};

/// The name runsc is registered under.
const RUNSC: &str = "runsc";

/// Recorded items a container on the host kernel does not meet (ADR 0057
/// §2): its own kernel and init, a hypervisor, a hard disk quota, status
/// after host loss.
const SHARED_KERNEL_UNMET: &[RecordedItem] = &[
    RecordedItem::R2,
    RecordedItem::R3,
    RecordedItem::R5,
    RecordedItem::R6,
];

/// The same under runsc, plus R-8: that the workload reaches no host
/// socket but the machine's two is to be qualified under runsc (C-23), so
/// it is not claimed yet.
const USER_SPACE_KERNEL_UNMET: &[RecordedItem] = &[
    RecordedItem::R2,
    RecordedItem::R3,
    RecordedItem::R5,
    RecordedItem::R6,
    RecordedItem::R8,
];

/// The runtime a description names when the launcher sends none and the
/// container runtime does not say which it uses.
const DEFAULT_RUNTIME: &str = "default";

impl Service {
    /// The OCI runtime new containers get: `Some` is sent as
    /// `HostConfig.Runtime`, `None` sends none. A refusal is
    /// [`ServiceError::OciRuntime`]; a container runtime that does not
    /// answer is [`ServiceError::Runtime`].
    pub(crate) async fn oci_runtime(&self) -> Result<Option<OciRuntime>, ServiceError> {
        self.choose_runtime().await
    }

    async fn choose_runtime(&self) -> Result<Option<OciRuntime>, ServiceError> {
        let runsc_created = self.state.runsc_created().await;
        let chosen = match self.config.oci_runtime {
            None => {
                if runsc_created {
                    log(
                        "oci_runtime is unset, so containers get the container runtime's default, though earlier ones ran under runsc",
                    );
                }
                None
            }
            Some(OciRuntimeChoice::Fixed(runtime)) if runtime != OciRuntime::Runsc => Some(runtime),
            Some(choice) => {
                let info = self.runtime.info().await?;
                choose(choice, &info, runsc_created).map_err(ServiceError::OciRuntime)?
            }
        };
        Ok(chosen)
    }

    /// Answer `describe`: the boundary the launcher's own settings and
    /// checks stand behind. Every failure is `runtime_failed`, never
    /// `invalid_request`, which the adapter reads as a launcher that
    /// predates `describe`.
    pub(super) async fn describe(&self) -> Result<Reply, ServiceError> {
        let chosen = self.oci_runtime().await?;
        let (boundary, runtime, unmet) = match chosen {
            Some(OciRuntime::Runsc) => (
                Boundary::UserSpaceKernel,
                RUNSC.to_owned(),
                USER_SPACE_KERNEL_UNMET,
            ),
            Some(other) => (
                Boundary::SharedKernel,
                other.name().to_owned(),
                SHARED_KERNEL_UNMET,
            ),
            // The runtime's default, by name where it says. Even a default
            // of runsc is not claimed: nothing inspects those containers.
            None => {
                let named = match self.runtime.info().await {
                    Ok(info) => info.default_runtime.filter(|name| plain_name(name)),
                    Err(_) => None,
                };
                (
                    Boundary::SharedKernel,
                    named.unwrap_or_else(|| DEFAULT_RUNTIME.to_owned()),
                    SHARED_KERNEL_UNMET,
                )
            }
        };
        Ok(Reply::Described(Description {
            boundary,
            runtime,
            // The launcher runs no runtime binary, and `GET /info` does not
            // carry its version.
            runtime_version: String::new(),
            image_digest: self.config.image_digest.clone(),
            unmet: unmet.to_vec(),
        }))
    }

    /// Check a container just created, before it is started: under runsc
    /// its inspect must show runsc. Any other runtime is not inspected.
    pub(super) async fn verify_created(
        &self,
        id: &str,
        chosen: Option<OciRuntime>,
    ) -> Result<(), ServiceError> {
        if chosen != Some(OciRuntime::Runsc) {
            return Ok(());
        }
        let inspected = self.runtime.container_runtime(id).await?;
        if inspected.as_deref() == Some(RUNSC) {
            return Ok(());
        }
        Err(ServiceError::OciRuntime(format!(
            "the created container runs under {}, not runsc; it was removed before it started",
            shown(inspected.as_deref())
        )))
    }

    /// Whether a running container may be reused: under runsc only when its
    /// inspect shows runsc.
    pub(super) async fn reusable(
        &self,
        id: &str,
        chosen: Option<OciRuntime>,
    ) -> Result<(), ServiceError> {
        if chosen != Some(OciRuntime::Runsc) {
            return Ok(());
        }
        let inspected = self.runtime.container_runtime(id).await?;
        if inspected.as_deref() == Some(RUNSC) {
            return Ok(());
        }
        Err(ServiceError::Busy(format!(
            "the running container runs under {}, not runsc; stop it",
            shown(inspected.as_deref())
        )))
    }
}

/// The runtime `choice` resolves to with `GET /info` answering `info`, or
/// why it is refused. Only called for `runsc` and `auto`.
fn choose(
    choice: OciRuntimeChoice,
    info: &RuntimeInfo,
    runsc_created: bool,
) -> Result<Option<OciRuntime>, String> {
    let runsc = info.runtimes.get(RUNSC);
    if let Some(args) = runsc {
        check_runsc_args(args)?;
        return Ok(Some(OciRuntime::Runsc));
    }
    match choice {
        OciRuntimeChoice::Fixed(_) => Err(
            "oci_runtime is runsc, but the container runtime lists no runtime named runsc; register it (runsc install) and restart the container runtime"
                .to_owned(),
        ),
        OciRuntimeChoice::Auto if runsc_created => Err(
            "oci_runtime is auto and this launcher created containers under runsc, but the container runtime no longer lists runsc; register it again, or set oci_runtime to \"runc\" to accept the weaker boundary"
                .to_owned(),
        ),
        OciRuntimeChoice::Auto => Ok(None),
    }
}

/// Refuse runsc arguments that open host sockets beyond `open`, or that
/// cannot be read. Absent arguments cannot be checked here; a machine that
/// cannot reach its sockets never handshakes.
fn check_runsc_args(args: &RuntimeArgs) -> Result<(), String> {
    let args = match args {
        RuntimeArgs::NotShown => return Err(
            "the container runtime does not show runsc's arguments; refusing an unverifiable runtime".to_owned(),
        ),
        RuntimeArgs::Unreadable => {
            return Err(
                "the container runtime shows runsc's arguments in a form the launcher cannot read"
                    .to_owned(),
            );
        }
        RuntimeArgs::Shown(args) => args,
    };
    // Docker reports the runtime argv verbatim. Keep this vector exact so
    // duplicate flags, positional args, and less restrictive hidden flags
    // cannot be silently accepted.
    if args.as_slice() == ["--host-uds=open", "--oci-seccomp"]
        || args.as_slice() == ["--oci-seccomp", "--host-uds=open"]
    {
        Ok(())
    } else {
        Err(format!(
            "runsc runtime arguments are not the vetted set: {}",
            bounded(&args.join(" "))
        ))
    }
}

/// A runtime name fit for the owner's banner: short, and only characters
/// runtime names use.
fn plain_name(name: &str) -> bool {
    (1..=DESCRIBE_TEXT_MAX_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn shown(runtime: Option<&str>) -> String {
    runtime.map_or_else(|| "no named runtime".to_owned(), bounded)
}

#[cfg(test)]
mod tests;
