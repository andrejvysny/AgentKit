//! Per-connection admission at the executor (ADR 0043 decision 6,
//! AGENTKIT-197).
//!
//! A task that carries a frozen [`AdmissionScope`] takes a lease from the
//! [`AdmissionGate`] before anything is claimed, started or spawned. A run
//! that is not admitted fails as a non-retryable refusal: retrying would
//! spend one of the engine's attempts on a wait, so the consumer resubmits
//! when [`AdmissionScheduler::check`] says it can run. The lease is released
//! at settlement and expires on its own if the host dies first.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;

use agentkit_native::{
    AcquireAdmission, AdmissionClass, AdmissionDecision, AdmissionPolicy, AdmissionScope,
    AdmissionVerdict, NativeAdmissionRepository, decide, pause_until,
};

/// Grace added to the turn deadline before an unreleased lease expires.
pub const ADMISSION_LEASE_GRACE_MS: i64 = 60_000;

/// Fault of the gate's own storage; the executor treats it as transient.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionGateError {
    Store { reason: String },
}

impl std::fmt::Display for AdmissionGateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store { reason } => write!(f, "admission store failed: {reason}"),
        }
    }
}

impl std::error::Error for AdmissionGateError {}

/// What the executor needs from the scheduler. Object-safe, so the
/// consumer injects it into [`crate::NativeExecutorOptions`].
#[async_trait]
pub trait AdmissionGate: Send + Sync + std::fmt::Debug {
    async fn acquire(
        &self,
        scope: &AdmissionScope,
        task_id: &str,
        attempt_id: &str,
        now: i64,
        expires_at: i64,
    ) -> Result<AdmissionDecision, AdmissionGateError>;

    /// Moves a live lease's expiry later; never earlier.
    async fn extend(
        &self,
        attempt_id: &str,
        expires_at: i64,
        now: i64,
    ) -> Result<bool, AdmissionGateError>;

    /// Idempotent; a missing lease is not an error.
    async fn release(&self, attempt_id: &str, now: i64) -> Result<bool, AdmissionGateError>;

    /// A vendor rate-limit signal observed on the connection.
    async fn record_rate_limit(
        &self,
        connection: &str,
        status: &str,
        resets_at_seconds: Option<f64>,
        now: i64,
    ) -> Result<(), AdmissionGateError>;
}

/// The scheduler: consumer-set policy per connection over a durable
/// admission ledger. Connections without a policy get the default, which
/// admits no background work.
pub struct AdmissionScheduler<A> {
    repository: A,
    policies: Mutex<HashMap<String, AdmissionPolicy>>,
    default_policy: AdmissionPolicy,
}

impl<A> std::fmt::Debug for AdmissionScheduler<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionScheduler")
            .field("default_policy", &self.default_policy)
            .finish_non_exhaustive()
    }
}

impl<A: NativeAdmissionRepository> AdmissionScheduler<A> {
    pub fn new(repository: A) -> Self {
        Self::with_default_policy(repository, AdmissionPolicy::default())
    }

    pub fn with_default_policy(repository: A, default_policy: AdmissionPolicy) -> Self {
        Self {
            repository,
            policies: Mutex::new(HashMap::new()),
            default_policy,
        }
    }

    /// Sets the policy for one connection (the user's per-feature opt-in
    /// and budget, as the consumer resolves them).
    pub fn set_policy(&self, connection: impl Into<String>, policy: AdmissionPolicy) {
        self.policies
            .lock()
            .expect("admission policies")
            .insert(connection.into(), policy);
    }

    pub fn policy(&self, connection: &str) -> AdmissionPolicy {
        self.policies
            .lock()
            .expect("admission policies")
            .get(connection)
            .copied()
            .unwrap_or(self.default_policy)
    }

    /// Would a run with this scope be admitted at `now`? Read-only: the
    /// consumer asks before submitting, so a deferred run never becomes a
    /// task. The answer can change before the executor's own acquire.
    pub async fn check(
        &self,
        scope: &AdmissionScope,
        now: i64,
    ) -> Result<AdmissionVerdict, AdmissionGateError> {
        let policy = self.policy(&scope.connection);
        let snapshot = self
            .repository
            .admission_snapshot(&scope.connection, policy.window_ms, now)
            .await
            .map_err(store_error)?;
        Ok(decide(&snapshot, scope.class, &policy, now))
    }
}

fn store_error(error: impl std::fmt::Display) -> AdmissionGateError {
    AdmissionGateError::Store {
        reason: error.to_string(),
    }
}

#[async_trait]
impl<A: NativeAdmissionRepository> AdmissionGate for AdmissionScheduler<A> {
    async fn acquire(
        &self,
        scope: &AdmissionScope,
        task_id: &str,
        attempt_id: &str,
        now: i64,
        expires_at: i64,
    ) -> Result<AdmissionDecision, AdmissionGateError> {
        self.repository
            .acquire_admission(AcquireAdmission {
                connection: scope.connection.clone(),
                class: scope.class,
                task_id: task_id.to_owned(),
                attempt_id: attempt_id.to_owned(),
                now,
                expires_at,
                policy: self.policy(&scope.connection),
            })
            .await
            .map_err(store_error)
    }

    async fn extend(
        &self,
        attempt_id: &str,
        expires_at: i64,
        now: i64,
    ) -> Result<bool, AdmissionGateError> {
        self.repository
            .extend_admission(attempt_id, expires_at, now)
            .await
            .map_err(store_error)
    }

    async fn release(&self, attempt_id: &str, now: i64) -> Result<bool, AdmissionGateError> {
        self.repository
            .release_admission(attempt_id, now)
            .await
            .map_err(store_error)
    }

    async fn record_rate_limit(
        &self,
        connection: &str,
        status: &str,
        resets_at_seconds: Option<f64>,
        now: i64,
    ) -> Result<(), AdmissionGateError> {
        if status == "allowed" {
            return Ok(());
        }
        let fallback = self.policy(connection).rate_limit_pause_ms;
        let until = pause_until(resets_at_seconds, now, fallback);
        self.repository
            .pause_connection(
                connection,
                until,
                &format!("rate_limit_event:{status}"),
                now,
            )
            .await
            .map(|_| ())
            .map_err(store_error)
    }
}

/// Is this class allowed to run without any gate configured? Interactive
/// keeps working; background fails closed.
pub(crate) fn admits_without_gate(class: AdmissionClass) -> bool {
    class == AdmissionClass::Interactive
}

/// The frozen [`AdmissionScope`] of a task payload, if any.
pub(crate) fn parse_admission_scope(
    payload: &serde_json::Value,
) -> Result<Option<AdmissionScope>, String> {
    use agentkit_native::ADMISSION_PAYLOAD_KEY;
    match payload.get(ADMISSION_PAYLOAD_KEY) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(raw) => {
            let scope: AdmissionScope = serde_json::from_value(raw.clone())
                .map_err(|e| format!("invalid '{ADMISSION_PAYLOAD_KEY}': {e}"))?;
            scope
                .validate()
                .map_err(|e| format!("invalid '{ADMISSION_PAYLOAD_KEY}': {e}"))?;
            Ok(Some(scope))
        }
    }
}

impl<R> crate::NativeAgentExecutor<R>
where
    R: agentkit_engine::TaskRepository
        + agentkit_native::NativeRunRepository<Error = <R as agentkit_engine::TaskRepository>::Error>,
{
    /// Takes the attempt's lease, or explains why the run may not start.
    pub(crate) async fn admit(
        &self,
        context: &crate::ExecutionContext<R>,
        scope: &AdmissionScope,
        input: &agentkit_native::TurnInput,
        owner: &crate::AttemptOwner<R>,
    ) -> crate::HostResult<R, Option<i64>> {
        let Some(gate) = self.options.admission.clone() else {
            return if admits_without_gate(scope.class) {
                Ok(None)
            } else {
                Err(self.terminal(
                    "native_admission_unavailable",
                    "background native runs need an admission scheduler",
                ))
            };
        };
        let now = context.runtime.now_ms();
        let deadline = input.turn_deadline_ms;
        let expires_at = now
            .saturating_add(deadline)
            .saturating_add(ADMISSION_LEASE_GRACE_MS);
        let decision = gate
            .acquire(
                scope,
                &context.task.task_id,
                &context.attempt_id,
                now,
                expires_at,
            )
            .await
            .map_err(|e| self.transient("native_admission_store", e.to_string()))?;
        match decision {
            AdmissionDecision::Admitted(lease) => {
                owner.set_admission(gate);
                Ok(Some(lease.expires_at))
            }
            AdmissionDecision::Deferred(deferral) => Err(self.terminal(
                "native_admission_deferred",
                match deferral.retry_at() {
                    Some(at) => format!(
                        "{} on connection '{}': {} run not admitted before {at}",
                        deferral.code(),
                        scope.connection,
                        scope.class.as_str()
                    ),
                    None => format!(
                        "{} on connection '{}': {} run not admitted now",
                        deferral.code(),
                        scope.connection,
                        scope.class.as_str()
                    ),
                },
            )),
            AdmissionDecision::Refused(refusal) => Err(self.terminal(
                "native_admission_refused",
                format!("{} on connection '{}'", refusal.code(), scope.connection),
            )),
        }
    }

    /// Keeps the lease ahead of a turn that approval waits extended: the
    /// turn deadline excludes parked time, so the lease must too.
    pub(crate) async fn keep_lease(
        &self,
        context: &crate::ExecutionContext<R>,
        lease_expires_at: &mut Option<i64>,
        parked_ms: u64,
        admitted_at: i64,
        deadline_ms: i64,
    ) {
        let (Some(gate), Some(current)) = (self.options.admission.as_ref(), *lease_expires_at)
        else {
            return;
        };
        let needed = admitted_at
            .saturating_add(deadline_ms)
            .saturating_add(i64::try_from(parked_ms).unwrap_or(i64::MAX))
            .saturating_add(ADMISSION_LEASE_GRACE_MS);
        // Extend with half the grace to spare, not on every loop turn.
        if needed.saturating_sub(ADMISSION_LEASE_GRACE_MS / 2) <= current {
            return;
        }
        let target = needed.saturating_add(ADMISSION_LEASE_GRACE_MS);
        if let Ok(true) = gate
            .extend(&context.attempt_id, target, context.runtime.now_ms())
            .await
        {
            *lease_expires_at = Some(target);
        }
    }

    /// Records a vendor rate-limit signal against the run's connection.
    /// Best effort: a failed write never fails the turn.
    pub(crate) async fn note_rate_limit(
        &self,
        context: &crate::ExecutionContext<R>,
        scope: Option<&AdmissionScope>,
        event: &agentkit_native::NativeEvent,
    ) {
        let (Some(gate), Some(scope)) = (self.options.admission.as_ref(), scope) else {
            return;
        };
        if let agentkit_native::NativeEvent::RateLimit {
            status, resets_at, ..
        } = event
        {
            let _ = gate
                .record_rate_limit(
                    &scope.connection,
                    status,
                    *resets_at,
                    context.runtime.now_ms(),
                )
                .await;
        }
    }
}
