//! Per-connection admission for native runs (ADR 0043 decision 6,
//! AGENTKIT-197).
//!
//! One vendor limit (a Claude subscription) serves every feature that uses
//! a connection. Interactive work is always admitted. Background work is
//! admitted only when the consumer enabled it for the connection, no
//! interactive run holds a live lease there, the connection is not paused
//! after a vendor rate-limit signal, and the background budget for the
//! current window has room. Nothing queues: a run that is not admitted is
//! deferred or refused, and the consumer decides when to submit it again.
//!
//! The decision is one pure function, [`decide`], so the SQLite adapter and
//! the in-memory twin answer alike; the repository makes check-and-charge
//! one atomic step. Times are Unix milliseconds supplied by the caller.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Task payload key of the frozen [`AdmissionScope`].
pub const ADMISSION_PAYLOAD_KEY: &str = "nativeAdmission";

/// Largest connection key accepted (bytes).
pub const ADMISSION_CONNECTION_MAX_BYTES: usize = 256;

/// Scheduling class of a native run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AdmissionClass {
    /// Started by the user and awaited (Chat, Code, an on-demand Writer).
    Interactive,
    /// Started by the product on its own (memory capture, batches).
    Background,
}

impl AdmissionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Background => "background",
        }
    }
}

/// Frozen admission facts of one task: which connection's limit the run
/// draws on, and its class. Set by the consumer at submission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdmissionScope {
    /// Consumer-defined connection identity (opaque to the host).
    pub connection: String,
    pub class: AdmissionClass,
}

impl AdmissionScope {
    pub fn validate(&self) -> Result<(), String> {
        validate_connection(&self.connection)
    }
}

fn validate_connection(connection: &str) -> Result<(), String> {
    if connection.trim().is_empty() {
        return Err("connection is empty".to_owned());
    }
    if connection.len() > ADMISSION_CONNECTION_MAX_BYTES {
        return Err(format!(
            "connection exceeds {ADMISSION_CONNECTION_MAX_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Consumer-set policy for one connection. The default admits no
/// background work (decided O-04: off by default, opt-in per feature).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmissionPolicy {
    pub background_enabled: bool,
    /// Background runs admitted per window; 0 admits none.
    pub background_runs_per_window: u32,
    /// Budget window length (ms).
    pub window_ms: i64,
    /// Pause applied after a non-`allowed` rate-limit signal that carries
    /// no reset time (ms).
    pub rate_limit_pause_ms: i64,
}

impl Default for AdmissionPolicy {
    fn default() -> Self {
        Self {
            background_enabled: false,
            background_runs_per_window: 0,
            window_ms: 3_600_000,
            rate_limit_pause_ms: 900_000,
        }
    }
}

/// What a connection looks like at `now`, as the decision reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmissionSnapshot {
    /// Interactive leases neither released nor expired.
    pub live_interactive: u32,
    /// Background leases neither released nor expired.
    pub live_background: u32,
    /// Distinct background tasks admitted inside the window, live or not.
    /// A task's retries share its charge.
    pub background_in_window: u32,
    /// Earliest acquisition time among those leases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_background_in_window: Option<i64>,
    /// Set while a rate-limit pause is in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_until: Option<i64>,
}

/// Why a run was not admitted now. Retrying later may admit it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "reason")]
pub enum AdmissionDeferral {
    /// An interactive run holds a live lease on the connection.
    InteractiveActive,
    /// A vendor rate-limit signal paused background work.
    Paused { until: i64 },
    /// The background budget of the window is spent.
    BudgetExhausted { until: i64 },
}

impl AdmissionDeferral {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InteractiveActive => "interactive_active",
            Self::Paused { .. } => "rate_limit_paused",
            Self::BudgetExhausted { .. } => "background_budget_exhausted",
        }
    }

    /// Earliest time a retry can succeed, when known.
    pub fn retry_at(&self) -> Option<i64> {
        match self {
            Self::InteractiveActive => None,
            Self::Paused { until } | Self::BudgetExhausted { until } => Some(*until),
        }
    }
}

/// Why a run can never be admitted as submitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "reason")]
pub enum AdmissionRefusal {
    /// Background work is not enabled for the connection.
    BackgroundDisabled,
    /// The attempt already held a lease that was released or expired.
    AttemptSettled,
    /// The request itself is malformed.
    Invalid { detail: String },
}

impl AdmissionRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::BackgroundDisabled => "background_disabled",
            Self::AttemptSettled => "admission_attempt_settled",
            Self::Invalid { .. } => "admission_request_invalid",
        }
    }
}

/// Result of [`decide`]: no lease involved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionVerdict {
    Admit,
    Defer(AdmissionDeferral),
    Refuse(AdmissionRefusal),
}

/// The admission rule. Interactive is always admitted. Background is
/// checked in a fixed order: enabled, paused, interactive active, budget.
pub fn decide(
    snapshot: &AdmissionSnapshot,
    class: AdmissionClass,
    policy: &AdmissionPolicy,
    now: i64,
) -> AdmissionVerdict {
    if class == AdmissionClass::Interactive {
        return AdmissionVerdict::Admit;
    }
    if !policy.background_enabled {
        return AdmissionVerdict::Refuse(AdmissionRefusal::BackgroundDisabled);
    }
    if let Some(until) = snapshot.paused_until.filter(|until| *until > now) {
        return AdmissionVerdict::Defer(AdmissionDeferral::Paused { until });
    }
    if snapshot.live_interactive > 0 {
        return AdmissionVerdict::Defer(AdmissionDeferral::InteractiveActive);
    }
    if snapshot.background_in_window >= policy.background_runs_per_window {
        let until = snapshot
            .oldest_background_in_window
            .unwrap_or(now)
            .saturating_add(policy.window_ms)
            .max(now);
        return AdmissionVerdict::Defer(AdmissionDeferral::BudgetExhausted { until });
    }
    AdmissionVerdict::Admit
}

/// Validates the parts of a request both implementations check first.
pub fn validate_acquire(request: &AcquireAdmission) -> Result<(), AdmissionRefusal> {
    let invalid = |detail: String| AdmissionRefusal::Invalid { detail };
    validate_connection(&request.connection).map_err(invalid)?;
    if request.attempt_id.trim().is_empty() || request.task_id.trim().is_empty() {
        return Err(invalid("task and attempt ids are required".into()));
    }
    if request.expires_at <= request.now {
        return Err(invalid("lease must expire after it is acquired".into()));
    }
    if request.policy.window_ms <= 0 || request.policy.rate_limit_pause_ms <= 0 {
        return Err(invalid("policy durations must be positive".into()));
    }
    Ok(())
}

/// Pause end for a non-`allowed` rate-limit signal: the vendor's reset time
/// (Unix seconds) when it lies in the future, else `now + fallback_ms`.
pub fn pause_until(resets_at_seconds: Option<f64>, now: i64, fallback_ms: i64) -> i64 {
    let fallback = now.saturating_add(fallback_ms);
    match resets_at_seconds {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => {
            let millis = (seconds * 1000.0).min(i64::MAX as f64) as i64;
            if millis > now { millis } else { fallback }
        }
        _ => fallback,
    }
}

/// One atomic check-and-charge request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcquireAdmission {
    pub connection: String,
    pub class: AdmissionClass,
    pub task_id: String,
    pub attempt_id: String,
    pub now: i64,
    /// Lease end if the attempt never releases it (crash).
    pub expires_at: i64,
    pub policy: AdmissionPolicy,
}

/// One admission lease; it is also the quota ledger row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmissionLease {
    pub attempt_id: String,
    pub task_id: String,
    pub connection: String,
    pub class: AdmissionClass,
    pub acquired_at: i64,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_at: Option<i64>,
}

/// Outcome of [`NativeAdmissionRepository::acquire_admission`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionDecision {
    Admitted(AdmissionLease),
    Deferred(AdmissionDeferral),
    Refused(AdmissionRefusal),
}

/// Durable admission ledger: leases (live runs, and the budget's record of
/// background runs) and per-connection rate-limit pauses.
///
/// Contract, pinned by the shared conformance suite:
/// - `acquire_admission` reads the snapshot and inserts the lease in one
///   atomic step; the budget is charged at acquisition.
/// - Acquiring again for a live lease of the same attempt returns it
///   without a second charge; for a released or expired one it refuses
///   with [`AdmissionRefusal::AttemptSettled`].
/// - A new attempt of a task that already holds a lease row on the
///   connection (an engine retry) is admitted without the background
///   checks and without a second budget charge: deferring it would turn a
///   transient failure into a terminal one.
/// - A lease stops counting as live when released or when `expires_at`
///   is reached.
/// - A pause only ever moves later.
#[async_trait]
pub trait NativeAdmissionRepository: Clone + Send + Sync + 'static {
    type Error: std::error::Error + Send + Sync + 'static;

    async fn acquire_admission(
        &self,
        request: AcquireAdmission,
    ) -> Result<AdmissionDecision, Self::Error>;

    /// Moves a live lease's expiry later (a turn extended by approval
    /// waits). Never moves it earlier. `true` when the lease is live.
    async fn extend_admission(
        &self,
        attempt_id: &str,
        expires_at: i64,
        now: i64,
    ) -> Result<bool, Self::Error>;

    /// Releases the attempt's lease. `true` when this call released it.
    async fn release_admission(&self, attempt_id: &str, now: i64) -> Result<bool, Self::Error>;

    /// Pauses background admission on the connection until `until`, or
    /// keeps a later pause. Returns the pause end in force.
    async fn pause_connection(
        &self,
        connection: &str,
        until: i64,
        reason: &str,
        now: i64,
    ) -> Result<i64, Self::Error>;

    async fn admission_snapshot(
        &self,
        connection: &str,
        window_ms: i64,
        now: i64,
    ) -> Result<AdmissionSnapshot, Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled(budget: u32) -> AdmissionPolicy {
        AdmissionPolicy {
            background_enabled: true,
            background_runs_per_window: budget,
            ..AdmissionPolicy::default()
        }
    }

    #[test]
    fn interactive_is_always_admitted() {
        let busy = AdmissionSnapshot {
            live_interactive: 3,
            paused_until: Some(10_000),
            background_in_window: 99,
            ..AdmissionSnapshot::default()
        };
        assert_eq!(
            decide(
                &busy,
                AdmissionClass::Interactive,
                &AdmissionPolicy::default(),
                0
            ),
            AdmissionVerdict::Admit
        );
    }

    #[test]
    fn background_checks_run_in_a_fixed_order() {
        let snap = AdmissionSnapshot {
            live_interactive: 1,
            background_in_window: 5,
            oldest_background_in_window: Some(100),
            paused_until: Some(500),
            ..AdmissionSnapshot::default()
        };
        let bg = AdmissionClass::Background;
        assert_eq!(
            decide(&snap, bg, &AdmissionPolicy::default(), 0),
            AdmissionVerdict::Refuse(AdmissionRefusal::BackgroundDisabled)
        );
        assert_eq!(
            decide(&snap, bg, &enabled(1), 0),
            AdmissionVerdict::Defer(AdmissionDeferral::Paused { until: 500 })
        );
        assert_eq!(
            decide(&snap, bg, &enabled(1), 500),
            AdmissionVerdict::Defer(AdmissionDeferral::InteractiveActive)
        );
        let idle = AdmissionSnapshot {
            live_interactive: 0,
            ..snap.clone()
        };
        assert_eq!(
            decide(&idle, bg, &enabled(5), 600),
            AdmissionVerdict::Defer(AdmissionDeferral::BudgetExhausted {
                until: 100 + 3_600_000
            })
        );
        assert_eq!(decide(&idle, bg, &enabled(6), 600), AdmissionVerdict::Admit);
    }

    #[test]
    fn pause_uses_the_vendor_reset_or_the_fallback() {
        assert_eq!(pause_until(Some(2_000.0), 1_000_000, 50), 2_000_000);
        assert_eq!(pause_until(Some(10.0), 1_000_000, 50), 1_000_050);
        assert_eq!(pause_until(None, 1_000, 50), 1_050);
        assert_eq!(pause_until(Some(f64::NAN), 1_000, 50), 1_050);
    }

    #[test]
    fn scope_and_request_validation() {
        let scope = AdmissionScope {
            connection: " ".into(),
            class: AdmissionClass::Background,
        };
        assert!(scope.validate().is_err());
        let parsed: AdmissionScope =
            serde_json::from_value(serde_json::json!({"connection": "c", "class": "background"}))
                .unwrap();
        assert_eq!(parsed.class, AdmissionClass::Background);
        let request = AcquireAdmission {
            connection: "c".into(),
            class: AdmissionClass::Background,
            task_id: "t".into(),
            attempt_id: "a".into(),
            now: 10,
            expires_at: 10,
            policy: AdmissionPolicy::default(),
        };
        assert!(matches!(
            validate_acquire(&request),
            Err(AdmissionRefusal::Invalid { .. })
        ));
    }
}
