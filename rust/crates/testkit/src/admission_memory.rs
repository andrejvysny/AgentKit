//! In-memory twin of `agentkit_native::NativeAdmissionRepository`
//! (AGENTKIT-197). One mutex makes check-and-charge atomic, as the SQLite
//! adapter's transaction does.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use agentkit_native::{
    AcquireAdmission, AdmissionClass, AdmissionDecision, AdmissionLease, AdmissionRefusal,
    AdmissionSnapshot, AdmissionVerdict, NativeAdmissionRepository, decide, validate_acquire,
};
use async_trait::async_trait;

use crate::InMemoryRepositoryError;

#[derive(Default)]
struct State {
    leases: BTreeMap<String, AdmissionLease>,
    pauses: BTreeMap<String, i64>,
}

impl State {
    fn snapshot(&self, connection: &str, window_ms: i64, now: i64) -> AdmissionSnapshot {
        let mut snapshot = AdmissionSnapshot {
            paused_until: self
                .pauses
                .get(connection)
                .copied()
                .filter(|until| *until > now),
            ..AdmissionSnapshot::default()
        };
        let window_start = now.saturating_sub(window_ms);
        let mut tasks = std::collections::BTreeSet::new();
        for lease in self.leases.values().filter(|l| l.connection == connection) {
            let live = lease.released_at.is_none() && lease.expires_at > now;
            match lease.class {
                AdmissionClass::Interactive if live => snapshot.live_interactive += 1,
                AdmissionClass::Interactive => {}
                AdmissionClass::Background => {
                    if live {
                        snapshot.live_background += 1;
                    }
                    if lease.acquired_at > window_start {
                        tasks.insert(lease.task_id.as_str());
                        snapshot.oldest_background_in_window = Some(
                            snapshot
                                .oldest_background_in_window
                                .map_or(lease.acquired_at, |o| o.min(lease.acquired_at)),
                        );
                    }
                }
            }
        }
        snapshot.background_in_window = u32::try_from(tasks.len()).unwrap_or(u32::MAX);
        snapshot
    }

    fn task_has_lease(&self, connection: &str, task_id: &str) -> bool {
        self.leases
            .values()
            .any(|l| l.connection == connection && l.task_id == task_id)
    }
}

/// `NativeAdmissionRepository` held in memory.
#[derive(Clone, Default)]
pub struct InMemoryAdmissionRepository {
    state: Arc<Mutex<State>>,
}

impl InMemoryAdmissionRepository {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl NativeAdmissionRepository for InMemoryAdmissionRepository {
    type Error = InMemoryRepositoryError;

    async fn acquire_admission(
        &self,
        request: AcquireAdmission,
    ) -> Result<AdmissionDecision, Self::Error> {
        if let Err(refusal) = validate_acquire(&request) {
            return Ok(AdmissionDecision::Refused(refusal));
        }
        let mut state = self.state.lock().expect("admission state");
        if let Some(existing) = state.leases.get(&request.attempt_id) {
            let live = existing.released_at.is_none() && existing.expires_at > request.now;
            return Ok(if live {
                AdmissionDecision::Admitted(existing.clone())
            } else {
                AdmissionDecision::Refused(AdmissionRefusal::AttemptSettled)
            });
        }
        let verdict = if state.task_has_lease(&request.connection, &request.task_id) {
            AdmissionVerdict::Admit
        } else {
            let snapshot =
                state.snapshot(&request.connection, request.policy.window_ms, request.now);
            decide(&snapshot, request.class, &request.policy, request.now)
        };
        match verdict {
            AdmissionVerdict::Defer(deferral) => Ok(AdmissionDecision::Deferred(deferral)),
            AdmissionVerdict::Refuse(refusal) => Ok(AdmissionDecision::Refused(refusal)),
            AdmissionVerdict::Admit => {
                let lease = AdmissionLease {
                    attempt_id: request.attempt_id.clone(),
                    task_id: request.task_id,
                    connection: request.connection,
                    class: request.class,
                    acquired_at: request.now,
                    expires_at: request.expires_at,
                    released_at: None,
                };
                state.leases.insert(request.attempt_id, lease.clone());
                Ok(AdmissionDecision::Admitted(lease))
            }
        }
    }

    async fn extend_admission(
        &self,
        attempt_id: &str,
        expires_at: i64,
        now: i64,
    ) -> Result<bool, Self::Error> {
        let mut state = self.state.lock().expect("admission state");
        Ok(match state.leases.get_mut(attempt_id) {
            Some(lease) if lease.released_at.is_none() && lease.expires_at > now => {
                lease.expires_at = lease.expires_at.max(expires_at);
                true
            }
            _ => false,
        })
    }

    async fn release_admission(&self, attempt_id: &str, now: i64) -> Result<bool, Self::Error> {
        let mut state = self.state.lock().expect("admission state");
        Ok(match state.leases.get_mut(attempt_id) {
            Some(lease) if lease.released_at.is_none() => {
                lease.released_at = Some(now);
                true
            }
            _ => false,
        })
    }

    async fn pause_connection(
        &self,
        connection: &str,
        until: i64,
        _reason: &str,
        _now: i64,
    ) -> Result<i64, Self::Error> {
        let mut state = self.state.lock().expect("admission state");
        let entry = state.pauses.entry(connection.to_owned()).or_insert(until);
        *entry = (*entry).max(until);
        Ok(*entry)
    }

    async fn admission_snapshot(
        &self,
        connection: &str,
        window_ms: i64,
        now: i64,
    ) -> Result<AdmissionSnapshot, Self::Error> {
        let state = self.state.lock().expect("admission state");
        Ok(state.snapshot(connection, window_ms, now))
    }
}
