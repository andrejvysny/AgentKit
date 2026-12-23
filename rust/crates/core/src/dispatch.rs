use crate::CoreError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Trusted execution identity for a domain's atomic fencing check. The domain
/// must reject a superseded token in the same transaction as its mutation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchFence {
    pub task_id: String,
    pub attempt_id: String,
    pub fencing_token: u64,
}

/// A local preflight complements, but cannot replace, domain transaction fencing.
#[async_trait]
pub trait DispatchGuard: Send + Sync + std::fmt::Debug {
    async fn check(&self) -> Result<(), CoreError>;
    fn fence(&self) -> DispatchFence;

    /// Called again by boundary adapters on every concrete hop or attempt.
    /// Existing lease guards retain their original contract. A scoped host
    /// can require effect grants by installing an EffectAuthority.
    async fn authorize_effect(&self, _request: &EffectRequest) -> Result<(), CoreError> {
        self.check().await
    }
}

/// Boundary metadata for one concrete dispatch. The host resolves identity
/// from the authenticated run. Neither payloads nor secrets are retained.
#[derive(Clone, PartialEq, Eq)]
pub struct EffectRequest {
    pub run_id: String,
    pub call_id: Option<String>,
    pub action: String,
    pub effect: crate::ToolEffect,
    pub destination: String,
    pub payload_sha256: [u8; 32],
}

/// A per-attempt ceiling. Grant state is deliberately ephemeral. After a
/// restart all grants must be reviewed again. A receipt records authorization
/// to dispatch, never completion of the external operation.
pub struct EffectAuthority {
    lease: std::sync::Arc<dyn DispatchGuard>,
    fence: DispatchFence,
    run: String,
    ceiling: std::collections::BTreeSet<crate::ToolEffect>,
    state: std::sync::Mutex<EffectState>,
}

struct EffectState {
    revision: u64,
    grants: std::collections::BTreeMap<u128, (EffectRequest, std::time::Instant)>,
    spent: std::collections::BTreeSet<u128>,
    issued: std::collections::BTreeSet<u128>,
}

impl std::fmt::Debug for EffectAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffectAuthority").finish_non_exhaustive()
    }
}

impl EffectAuthority {
    /// Scope this authority to a single authenticated run and task lease.
    pub fn new(
        lease: std::sync::Arc<dyn DispatchGuard>,
        run: String,
        ceiling: impl IntoIterator<Item = crate::ToolEffect>,
    ) -> Self {
        Self {
            fence: lease.fence(),
            lease,
            run,
            ceiling: ceiling.into_iter().collect(),
            state: std::sync::Mutex::new(EffectState {
                revision: 1,
                grants: Default::default(),
                spent: Default::default(),
                issued: Default::default(),
            }),
        }
    }

    fn eligible(&self, request: &EffectRequest) -> bool {
        !self.run.trim().is_empty()
            && request.run_id == self.run
            && request
                .call_id
                .as_ref()
                .is_some_and(|id| !id.trim().is_empty())
            && !request.action.trim().is_empty()
            && !request.destination.trim().is_empty()
            && request.effect != crate::ToolEffect::Unclassified
            && self.ceiling.contains(&request.effect)
    }

    /// Called only by the authenticated host after approval. Repeated approval
    /// IDs and stale policy revisions cannot replenish a spent grant.
    pub fn approve(
        &self,
        id: u128,
        revision: u64,
        request: EffectRequest,
        deadline: std::time::Instant,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let now = std::time::Instant::now();
        state.grants.retain(|_, (_, deadline)| now < *deadline);
        if !self.eligible(&request)
            || id == 0
            || state.revision != revision
            || state.issued.len() >= 4096
            || state.issued.contains(&id)
            || state.grants.values().any(|(r, _)| r == &request)
            || deadline <= std::time::Instant::now()
        {
            return false;
        }
        state.issued.insert(id);
        state.grants.insert(id, (request, deadline));
        true
    }

    pub fn approval_consumed(&self, id: u128) -> Option<bool> {
        self.state
            .lock()
            .ok()
            .map(|state| state.spent.contains(&id))
    }

    /// A monotonic policy change invalidates every pending approval.
    pub fn revoke(&self, revision: u64) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if revision <= state.revision {
            return false;
        }
        state.grants.clear();
        state.revision = revision;
        true
    }
}

#[async_trait]
impl DispatchGuard for EffectAuthority {
    async fn check(&self) -> Result<(), CoreError> {
        self.lease.check().await?;
        if self.lease.fence() != self.fence {
            return Err(CoreError::new("effect_fenced", "the task lease changed"));
        }
        Ok(())
    }

    fn fence(&self) -> DispatchFence {
        self.fence.clone()
    }

    async fn authorize_effect(&self, request: &EffectRequest) -> Result<(), CoreError> {
        let denied = || {
            CoreError::new(
                "effect_denied",
                "this action exceeds the admitted authority",
            )
        };
        if !self.eligible(request) {
            return Err(denied());
        }
        self.check().await?;
        self.lease.authorize_effect(request).await?;
        if self.lease.fence() != self.fence {
            return Err(denied());
        }
        let mut state = self.state.lock().map_err(|_| denied())?;
        let now = std::time::Instant::now();
        let id = state
            .grants
            .iter()
            .find_map(|(id, (r, end))| (r == request && now < *end).then_some(*id))
            .ok_or_else(|| {
                CoreError::new(
                    "effect_approval_required",
                    "a fresh destination-specific approval is required",
                )
            })?;
        state.grants.remove(&id);
        state.spent.insert(id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolEffect;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    #[derive(Debug)]
    struct Lease;
    #[async_trait]
    impl DispatchGuard for Lease {
        async fn check(&self) -> Result<(), CoreError> {
            Ok(())
        }
        fn fence(&self) -> DispatchFence {
            DispatchFence {
                task_id: "task".into(),
                attempt_id: "attempt".into(),
                fencing_token: 10,
            }
        }
    }

    #[tokio::test]
    async fn grants_are_exact_expiring_revocable_and_single_use() {
        let gate = EffectAuthority::new(Arc::new(Lease), "run".into(), [ToolEffect::Disclosure]);
        let request = EffectRequest {
            run_id: "run".into(),
            call_id: Some("call".into()),
            action: "fetch".into(),
            effect: ToolEffect::Disclosure,
            destination: "https://source.example".into(),
            payload_sha256: [42; 32],
        };
        let end = Instant::now() + Duration::from_secs(60);
        let mut wrong = request.clone();
        wrong.effect = ToolEffect::Command;
        assert!(!gate.approve(1, 1, wrong, end));
        assert!(!gate.approve(1, 1, request.clone(), Instant::now()));
        assert!(gate.approve(1, 1, request.clone(), end));
        let mut changed = request.clone();
        changed.payload_sha256[0] = 0;
        assert!(gate.authorize_effect(&changed).await.is_err());
        changed = request.clone();
        changed.destination.push('x');
        assert!(gate.authorize_effect(&changed).await.is_err());
        let (a, b) = tokio::join!(
            gate.authorize_effect(&request),
            gate.authorize_effect(&request)
        );
        assert_ne!(a.is_ok(), b.is_ok());
        assert_eq!(gate.approval_consumed(1), Some(true));
        assert!(!gate.approve(1, 1, request.clone(), end));
        assert!(gate.approve(2, 1, request.clone(), end));
        assert!(gate.revoke(2));
        assert!(!gate.approve(3, 1, request.clone(), end));
        assert!(!gate.approve(2, 2, request.clone(), end));
        assert!(gate.authorize_effect(&request).await.is_err());
    }
}
