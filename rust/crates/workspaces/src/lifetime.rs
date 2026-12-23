//! Storage lifetime is independent of permission mode. Only authenticated
//! host admission should construct these bindings. A key is not a grant.

use crate::{Binding, SandboxError, WorkspaceId, WorkspaceKey, WorkspaceKind, WorkspaceService};

/// Retention requested by the owner at admission.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ComputerLifetime {
    /// A unique run within an owner scope.
    #[default]
    Disposable,
    /// A computer retained by a single owner.
    Personal,
    /// A project volume with explicit agent membership.
    Project,
}

/// An admitted storage identity. The host must recheck caller authorization
/// on resume and must never deserialize an agent-supplied storage key.
#[derive(Debug, Clone)]
pub struct ComputerBinding {
    lifetime: ComputerLifetime,
    binding: Binding,
}

impl ComputerLifetime {
    /// The scope is a tenant-qualified owner or project ID. The instance is
    /// a host-issued unique run ID for disposable computers or the stable
    /// computer ID for retained computers. Old chat keys are never adopted.
    pub fn bind(self, scope: &str, instance: &str) -> Result<ComputerBinding, SandboxError> {
        if [scope, instance]
            .iter()
            .any(|id| id.trim().is_empty() || id.chars().any(char::is_control))
        {
            return Err(SandboxError::NotAttached);
        }
        let (tag, kind) = match self {
            Self::Disposable => ("run", WorkspaceKind::ChatIsolated),
            Self::Personal => ("personal", WorkspaceKind::AgentHome),
            Self::Project => ("project", WorkspaceKind::Shared),
        };
        // Length prefix prevents scope/instance ambiguity for opaque IDs.
        let key = WorkspaceKey::new(format!(
            "computer:v1:{tag}:{}:{scope}:{instance}",
            scope.len()
        ));
        Ok(ComputerBinding {
            lifetime: self,
            binding: Binding {
                key,
                kind,
                owner_scope: scope.to_owned(),
                folder: None,
            },
        })
    }
}

impl ComputerBinding {
    /// Host-computed attachment for workspace service calls.
    pub fn binding(&self) -> &Binding {
        &self.binding
    }

    /// After closing admission and reconciling exports, discard only the
    /// original disposable volume. A delayed cleanup must never delete a
    /// replacement using the same key. The service obtains a lease, proves
    /// stop and fences uncertain machines before returning an error.
    pub async fn discard(
        &self,
        service: &WorkspaceService,
        expected: &WorkspaceId,
    ) -> Result<(), SandboxError> {
        if self.lifetime != ComputerLifetime::Disposable {
            return Err(SandboxError::NotAttached);
        }
        match service.lookup(&self.binding).await? {
            None => Ok(()),
            Some(ws) if &ws.id == expected => service.delete(expected).await,
            Some(_) => Err(SandboxError::NotAttached),
        }
    }
}
