//! Per-connection admission at the executor (AGENTKIT-197): scripted
//! priority, budget and pause cases over the real SQLite ledger.

use super::*;
use crate::{AdmissionGate, AdmissionScheduler};
use agentkit_native::{
    ADMISSION_PAYLOAD_KEY, AcquireAdmission, AdmissionClass, AdmissionDeferral, AdmissionPolicy,
    AdmissionScope, AdmissionVerdict, NativeAdmissionRepository,
};
use std::sync::atomic::Ordering;

const CONN: &str = "claude-local";

fn admitted_payload(class: AdmissionClass) -> Value {
    let mut value = payload(
        &native_target(NativeProfile::PlainChat, false),
        &fresh_input(),
        None,
    );
    value[ADMISSION_PAYLOAD_KEY] = json!({"connection": CONN, "class": class.as_str()});
    value
}

fn enabled(budget: u32) -> AdmissionPolicy {
    AdmissionPolicy {
        background_enabled: true,
        background_runs_per_window: budget,
        ..AdmissionPolicy::default()
    }
}

fn scheduler(h: &Harness, policy: Option<AdmissionPolicy>) -> Arc<AdmissionScheduler<SqliteStore>> {
    let scheduler = Arc::new(AdmissionScheduler::new(h.store.clone()));
    if let Some(policy) = policy {
        scheduler.set_policy(CONN, policy);
    }
    scheduler
}

fn script_completion(h: &Harness, session: &str) {
    h.shared
        .queue(&[&format!(r#"{{"e":"init","s":"{session}","m":"sonnet-x"}}"#)]);
    h.shared.set_outcome(Shared::completed(session, "ok"));
}

async fn run(
    h: &Harness,
    task: &str,
    class: AdmissionClass,
    gate: Option<Arc<dyn AdmissionGate>>,
) -> Result<(), HostError> {
    h.submit(task, &admitted_payload(class)).await;
    let claimed = h.claim(task).await;
    h.executor_admitting(gate)
        .execute(h.context(&claimed, CancellationToken::new(), CancellationToken::new()))
        .await
}

fn code(result: Result<(), HostError>) -> (Option<String>, Option<bool>) {
    Harness::failure(result.expect_err("run must not be admitted"))
}

#[tokio::test]
async fn interactive_runs_and_releases_its_lease() {
    let h = harness();
    let gate = scheduler(&h, None);
    script_completion(&h, "vendor-i");
    run(&h, "i1", AdmissionClass::Interactive, Some(gate.clone()))
        .await
        .expect("interactive is admitted even with background off");
    let snapshot = h
        .store
        .admission_snapshot(CONN, 3_600_000, h.runtime.now_ms())
        .await
        .unwrap();
    assert_eq!(snapshot.live_interactive, 0, "lease released at settlement");
}

#[tokio::test]
async fn background_is_refused_without_a_gate_or_when_off() {
    let h = harness();
    let (no_gate, retryable) = code(run(&h, "b1", AdmissionClass::Background, None).await);
    assert_eq!(no_gate.as_deref(), Some("native_admission_unavailable"));
    assert_eq!(retryable, Some(false));
    let off = scheduler(&h, None);
    let (refused, _) = code(run(&h, "b2", AdmissionClass::Background, Some(off)).await);
    assert_eq!(refused.as_deref(), Some("native_admission_refused"));
    assert_eq!(
        h.shared.spawn_count.load(Ordering::SeqCst),
        0,
        "nothing spawned"
    );
}

#[tokio::test]
async fn background_waits_for_interactive_work_on_the_connection() {
    let h = harness();
    let gate = scheduler(&h, Some(enabled(5)));
    let now = h.runtime.now_ms();
    h.store
        .acquire_admission(AcquireAdmission {
            connection: CONN.into(),
            class: AdmissionClass::Interactive,
            task_id: "chat".into(),
            attempt_id: "chat-attempt".into(),
            now,
            expires_at: now + 60_000,
            policy: enabled(5),
        })
        .await
        .unwrap();
    let (deferred, retryable) =
        code(run(&h, "b1", AdmissionClass::Background, Some(gate.clone())).await);
    assert_eq!(deferred.as_deref(), Some("native_admission_deferred"));
    assert_eq!(retryable, Some(false), "a deferral never burns a retry");
    assert_eq!(h.shared.spawn_count.load(Ordering::SeqCst), 0);
    let scope = AdmissionScope {
        connection: CONN.into(),
        class: AdmissionClass::Background,
    };
    assert_eq!(
        gate.check(&scope, h.runtime.now_ms()).await.unwrap(),
        AdmissionVerdict::Defer(AdmissionDeferral::InteractiveActive)
    );
}

#[tokio::test]
async fn background_budget_is_charged_per_admitted_run() {
    let h = harness();
    let gate = scheduler(&h, Some(enabled(1)));
    script_completion(&h, "vendor-b1");
    run(&h, "b1", AdmissionClass::Background, Some(gate.clone()))
        .await
        .expect("first background run fits the budget");
    let (deferred, _) = code(run(&h, "b2", AdmissionClass::Background, Some(gate)).await);
    assert_eq!(deferred.as_deref(), Some("native_admission_deferred"));
    assert_eq!(h.shared.spawn_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_rejected_rate_limit_pauses_background_admission() {
    let h = harness();
    let gate = scheduler(&h, Some(enabled(5)));
    h.shared.queue(&[
        r#"{"e":"init","s":"vendor-r","m":"sonnet-x"}"#,
        r#"{"e":"rate","st":"allowed"}"#,
        r#"{"e":"rate","st":"rejected"}"#,
    ]);
    h.shared.set_outcome(Shared::completed("vendor-r", "ok"));
    run(&h, "i1", AdmissionClass::Interactive, Some(gate.clone()))
        .await
        .expect("the rate-limit signal never fails the turn");
    let scope = AdmissionScope {
        connection: CONN.into(),
        class: AdmissionClass::Background,
    };
    let verdict = gate.check(&scope, h.runtime.now_ms()).await.unwrap();
    assert!(
        matches!(
            verdict,
            AdmissionVerdict::Defer(AdmissionDeferral::Paused { .. })
        ),
        "{verdict:?}"
    );
    let interactive = AdmissionScope {
        connection: CONN.into(),
        class: AdmissionClass::Interactive,
    };
    assert_eq!(
        gate.check(&interactive, h.runtime.now_ms()).await.unwrap(),
        AdmissionVerdict::Admit
    );
}

#[tokio::test]
async fn an_invalid_admission_scope_is_refused() {
    let h = harness();
    let mut value = admitted_payload(AdmissionClass::Interactive);
    value[ADMISSION_PAYLOAD_KEY] = json!({"connection": "", "class": "interactive"});
    h.submit("x1", &value).await;
    let claimed = h.claim("x1").await;
    let err = h
        .executor()
        .execute(h.context(&claimed, CancellationToken::new(), CancellationToken::new()))
        .await
        .expect_err("empty connection");
    assert_eq!(
        Harness::failure(err).0.as_deref(),
        Some("admission_scope_invalid")
    );
}
