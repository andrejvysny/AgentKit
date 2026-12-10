//! The launcher's description of its machines (ADR 0052 §5.1, §5.4): the
//! isolation boundary, the runtime and the recorded checklist items it does
//! not meet, from host-side checks only. [`ContainerBackend::probe`] asks
//! once and keeps the answer; `describe` reports it from then on.
//!
//! The answer is checked before it is used:
//! - the text fields are bounded and the unmet list is short;
//! - the image digest must be the configured one or a retained one
//!   (anything else is refused and names both digests);
//! - a boundary this crate does not know is refused, which keeps the
//!   sandbox off (ADR 0052 C-24);
//! - an unmet item this crate does not know reads as the weakest
//!   boundary, unverified (ADR 0052 §5.1), so the descriptor never
//!   overstates it.
//!
//! A launcher that predates `describe` leaves the fixed fallback: the
//! weakest boundary, unverified. An unreachable launcher is an error, not
//! the fallback.

use std::sync::{Mutex, PoisonError};

use agentkit_sandbox_proto::launcher::{
    Boundary, DESCRIBE_TEXT_MAX_BYTES, DESCRIBE_UNMET_MAX, Description, RecordedItem as WireItem,
};
use agentkit_workspaces::{BackendDescriptor, RecordedItem, SandboxBoundary, SandboxError};

use crate::backend::{ContainerBackend, Inner};
use crate::config::ContainerBackendConfig;
use crate::mapping;
use crate::port::descriptor;

/// What [`ContainerBackend::probe`] found: the descriptor `describe`
/// reports from then on, and the runtime the launcher named (for the
/// owner's banner, ADR 0052 §5.4); no runtime from a launcher that
/// predates `describe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherProbe {
    /// The checked descriptor.
    pub descriptor: BackendDescriptor,
    /// The runtime, for example `runc`, `runsc` or `vz`; at most
    /// [`DESCRIBE_TEXT_MAX_BYTES`].
    pub runtime: Option<String>,
    /// Its version; at most [`DESCRIBE_TEXT_MAX_BYTES`].
    pub runtime_version: Option<String>,
}

/// The descriptor a probe recorded.
#[derive(Debug, Default)]
pub(crate) struct Described(Mutex<Option<BackendDescriptor>>);

impl Inner {
    /// The descriptor the last successful probe recorded.
    pub(crate) fn described(&self) -> Option<BackendDescriptor> {
        self.described
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ContainerBackend {
    /// Ask the launcher what its machines are, check the answer and keep
    /// it: `describe` reports it from then on. A launcher that predates
    /// `describe` keeps the fallback (the weakest boundary, unverified).
    /// An unreachable launcher, a malformed answer or an image digest the
    /// configuration does not accept is an error, and it also drops what
    /// an earlier probe recorded: `describe` falls back to the weakest
    /// boundary, unverified, rather than keep reporting a boundary the
    /// launcher no longer stands behind.
    pub async fn probe(&self) -> Result<LauncherProbe, SandboxError> {
        let probed = self.probe_once().await;
        *self
            .inner
            .described
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            probed.as_ref().ok().map(|probe| probe.descriptor.clone());
        probed
    }

    async fn probe_once(&self) -> Result<LauncherProbe, SandboxError> {
        let answer = self
            .inner
            .launcher
            .describe()
            .await
            .map_err(|failure| mapping::launcher(failure, None))?;
        let config = &self.inner.config;
        Ok(match answer {
            Some(description) => LauncherProbe {
                descriptor: checked(config, &description)?,
                runtime: Some(description.runtime),
                runtime_version: Some(description.runtime_version),
            },
            None => LauncherProbe {
                descriptor: descriptor(config.microvm_disk_bytes),
                runtime: None,
                runtime_version: None,
            },
        })
    }
}

fn malformed(why: &str) -> SandboxError {
    SandboxError::Unavailable {
        reason: format!("the sandbox launcher's description is malformed: {why}"),
    }
}

/// The descriptor of a launcher's answer, or why it cannot be used.
pub(crate) fn checked(
    config: &ContainerBackendConfig,
    description: &Description,
) -> Result<BackendDescriptor, SandboxError> {
    if description.runtime.len() > DESCRIBE_TEXT_MAX_BYTES
        || description.runtime_version.len() > DESCRIBE_TEXT_MAX_BYTES
    {
        return Err(malformed("a text field is too long"));
    }
    if description.unmet.len() > DESCRIBE_UNMET_MAX {
        return Err(malformed("too many unmet items"));
    }
    if let Some(current) = &config.image_digest
        && *current != description.image_digest
        && !config
            .retained_image_digests
            .contains(&description.image_digest)
    {
        let shown: String = description
            .image_digest
            .chars()
            .take(DESCRIBE_TEXT_MAX_BYTES)
            .collect();
        return Err(SandboxError::Unavailable {
            reason: format!(
                "the sandbox launcher starts image {shown}, but this server is configured for {current}"
            ),
        });
    }
    let boundary = match description.boundary {
        Boundary::SharedKernel => SandboxBoundary::SharedKernel,
        Boundary::UserSpaceKernel => SandboxBoundary::UserSpaceKernel,
        Boundary::VendorMicroVm => SandboxBoundary::VendorMicroVm,
        Boundary::MicroVm => SandboxBoundary::MicroVm,
        // ADR 0052 C-24: an unknown boundary keeps the sandbox off.
        Boundary::Unknown => return Err(malformed("the boundary is not one this server knows")),
    };
    let mut verified = true;
    let mut unmet = Vec::new();
    for item in &description.unmet {
        let item = match item {
            WireItem::R1 => RecordedItem::R1,
            WireItem::R2 => RecordedItem::R2,
            WireItem::R3 => RecordedItem::R3,
            WireItem::R4 => RecordedItem::R4,
            WireItem::R5 => RecordedItem::R5,
            WireItem::R6 => RecordedItem::R6,
            WireItem::R7 => RecordedItem::R7,
            WireItem::R8 => RecordedItem::R8,
            WireItem::R9 => RecordedItem::R9,
            // An unmet item this crate cannot name: the boundary claim is
            // no longer one it can stand behind.
            WireItem::Unknown => {
                verified = false;
                continue;
            }
        };
        if !unmet.contains(&item) {
            unmet.push(item);
        }
    }
    unmet.sort();
    let boundary = if verified {
        boundary
    } else {
        SandboxBoundary::SharedKernel
    };
    Ok(BackendDescriptor {
        boundary,
        boundary_verified: verified,
        unmet,
        ..descriptor(config.microvm_disk_bytes)
    })
}

#[cfg(test)]
mod tests;
