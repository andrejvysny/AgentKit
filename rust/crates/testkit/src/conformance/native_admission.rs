//! Conformance suite for `agentkit_native::NativeAdmissionRepository`
//! (AGENTKIT-197): the behaviour the in-memory twin here and the SQLite
//! adapter in `agentkit-store` must share.

use std::sync::Arc;

use agentkit_native::{
    AcquireAdmission, AdmissionClass, AdmissionDecision, AdmissionDeferral, AdmissionPolicy,
    AdmissionRefusal, NativeAdmissionRepository,
};

use super::case_support::port;

const CONN: &str = "claude-local";
const WINDOW: i64 = 10_000;

fn policy(budget: u32) -> AdmissionPolicy {
    AdmissionPolicy {
        background_enabled: true,
        background_runs_per_window: budget,
        window_ms: WINDOW,
        rate_limit_pause_ms: 1_000,
    }
}

fn request(attempt: &str, class: AdmissionClass, now: i64, budget: u32) -> AcquireAdmission {
    AcquireAdmission {
        connection: CONN.into(),
        class,
        task_id: format!("task-{attempt}"),
        attempt_id: attempt.into(),
        now,
        expires_at: now + 5_000,
        policy: policy(budget),
    }
}

async fn acquire<T: NativeAdmissionRepository>(
    repo: &T,
    attempt: &str,
    class: AdmissionClass,
    now: i64,
    budget: u32,
) -> AdmissionDecision {
    port(
        repo.acquire_admission(request(attempt, class, now, budget))
            .await,
    )
}

fn admitted(decision: &AdmissionDecision) -> bool {
    matches!(decision, AdmissionDecision::Admitted(_))
}

async fn interactive_is_admitted_and_blocks_background<T: NativeAdmissionRepository>(repo: Arc<T>) {
    let chat = acquire(&*repo, "chat-1", AdmissionClass::Interactive, 1_000, 5).await;
    let AdmissionDecision::Admitted(lease) = chat else {
        panic!("interactive must be admitted: {chat:?}");
    };
    assert_eq!(lease.connection, CONN);
    assert_eq!(lease.acquired_at, 1_000);
    assert_eq!(lease.released_at, None);
    assert_eq!(
        acquire(&*repo, "bg-1", AdmissionClass::Background, 1_100, 5).await,
        AdmissionDecision::Deferred(AdmissionDeferral::InteractiveActive)
    );
    assert!(port(repo.release_admission("chat-1", 1_200).await));
    assert!(admitted(
        &acquire(&*repo, "bg-1", AdmissionClass::Background, 1_300, 5).await
    ));
}

async fn background_off_by_default_is_refused<T: NativeAdmissionRepository>(repo: Arc<T>) {
    let mut off = request("bg-1", AdmissionClass::Background, 1_000, 5);
    off.policy = AdmissionPolicy::default();
    assert_eq!(
        port(repo.acquire_admission(off).await),
        AdmissionDecision::Refused(AdmissionRefusal::BackgroundDisabled)
    );
    let snapshot = port(repo.admission_snapshot(CONN, WINDOW, 1_000).await);
    assert_eq!(
        snapshot.background_in_window, 0,
        "a refusal charges nothing"
    );
}

async fn budget_is_charged_at_acquire_and_frees_with_the_window<T: NativeAdmissionRepository>(
    repo: Arc<T>,
) {
    assert!(admitted(
        &acquire(&*repo, "bg-1", AdmissionClass::Background, 1_000, 2).await
    ));
    assert!(port(repo.release_admission("bg-1", 1_100).await));
    assert!(admitted(
        &acquire(&*repo, "bg-2", AdmissionClass::Background, 2_000, 2).await
    ));
    assert_eq!(
        acquire(&*repo, "bg-3", AdmissionClass::Background, 3_000, 2).await,
        AdmissionDecision::Deferred(AdmissionDeferral::BudgetExhausted {
            until: 1_000 + WINDOW
        })
    );
    // The first charge leaves the window at 1_000 + WINDOW.
    assert!(admitted(
        &acquire(
            &*repo,
            "bg-3",
            AdmissionClass::Background,
            1_000 + WINDOW,
            2
        )
        .await
    ));
    let snapshot = port(repo.admission_snapshot(CONN, WINDOW, 1_000 + WINDOW).await);
    assert_eq!(snapshot.background_in_window, 2);
    assert_eq!(snapshot.oldest_background_in_window, Some(2_000));
    assert_eq!(snapshot.live_background, 1, "bg-2 expired at 7_000");
}

async fn reacquire_is_idempotent_while_live_and_refused_after<T: NativeAdmissionRepository>(
    repo: Arc<T>,
) {
    let first = acquire(&*repo, "bg-1", AdmissionClass::Background, 1_000, 1).await;
    let again = acquire(&*repo, "bg-1", AdmissionClass::Background, 1_500, 1).await;
    assert_eq!(first, again, "same lease, no second charge");
    assert!(port(repo.release_admission("bg-1", 1_600).await));
    assert!(
        !port(repo.release_admission("bg-1", 1_700).await),
        "release is idempotent"
    );
    assert_eq!(
        acquire(&*repo, "bg-1", AdmissionClass::Background, 1_800, 1).await,
        AdmissionDecision::Refused(AdmissionRefusal::AttemptSettled)
    );
}

async fn expired_leases_stop_counting_as_live<T: NativeAdmissionRepository>(repo: Arc<T>) {
    assert!(admitted(
        &acquire(&*repo, "chat-1", AdmissionClass::Interactive, 1_000, 5).await
    ));
    // expires_at = 6_000; the crashed attempt never released it.
    let before = port(repo.admission_snapshot(CONN, WINDOW, 5_999).await);
    assert_eq!(before.live_interactive, 1);
    let after = port(repo.admission_snapshot(CONN, WINDOW, 6_000).await);
    assert_eq!(after.live_interactive, 0);
    assert!(admitted(
        &acquire(&*repo, "bg-1", AdmissionClass::Background, 6_000, 5).await
    ));
    assert_eq!(
        acquire(&*repo, "chat-1", AdmissionClass::Interactive, 6_000, 5).await,
        AdmissionDecision::Refused(AdmissionRefusal::AttemptSettled)
    );
}

async fn pause_defers_background_only_and_moves_later<T: NativeAdmissionRepository>(repo: Arc<T>) {
    assert_eq!(
        port(repo.pause_connection(CONN, 5_000, "rejected", 1_000).await),
        5_000
    );
    assert_eq!(
        port(repo.pause_connection(CONN, 3_000, "rejected", 1_100).await),
        5_000,
        "an earlier pause never shortens one in force"
    );
    assert_eq!(
        acquire(&*repo, "bg-1", AdmissionClass::Background, 2_000, 5).await,
        AdmissionDecision::Deferred(AdmissionDeferral::Paused { until: 5_000 })
    );
    assert!(admitted(
        &acquire(&*repo, "chat-1", AdmissionClass::Interactive, 2_000, 5).await
    ));
    assert!(port(repo.release_admission("chat-1", 2_100).await));
    let snapshot = port(repo.admission_snapshot(CONN, WINDOW, 5_000).await);
    assert_eq!(snapshot.paused_until, None, "the pause ends at its time");
    assert!(admitted(
        &acquire(&*repo, "bg-1", AdmissionClass::Background, 5_000, 5).await
    ));
}

async fn connections_are_independent<T: NativeAdmissionRepository>(repo: Arc<T>) {
    assert!(admitted(
        &acquire(&*repo, "chat-1", AdmissionClass::Interactive, 1_000, 5).await
    ));
    port(repo.pause_connection(CONN, 9_000, "rejected", 1_000).await);
    let mut other = request("bg-1", AdmissionClass::Background, 1_100, 5);
    other.connection = "api-key".into();
    assert!(admitted(&port(repo.acquire_admission(other).await)));
}

async fn malformed_requests_are_refused<T: NativeAdmissionRepository>(repo: Arc<T>) {
    let mut empty = request("bg-1", AdmissionClass::Interactive, 1_000, 5);
    empty.connection = String::new();
    let mut expired = request("bg-2", AdmissionClass::Interactive, 1_000, 5);
    expired.expires_at = 1_000;
    let mut no_attempt = request("", AdmissionClass::Interactive, 1_000, 5);
    no_attempt.task_id = "t".into();
    for bad in [empty, expired, no_attempt] {
        assert!(matches!(
            port(repo.acquire_admission(bad).await),
            AdmissionDecision::Refused(AdmissionRefusal::Invalid { .. })
        ));
    }
}

async fn a_retry_of_an_admitted_task_is_admitted_without_a_charge<T: NativeAdmissionRepository>(
    repo: Arc<T>,
) {
    assert!(admitted(
        &acquire(&*repo, "bg-1", AdmissionClass::Background, 1_000, 1).await
    ));
    assert!(port(repo.release_admission("bg-1", 1_100).await));
    // An interactive run starts, then the engine retries the background
    // task under a new attempt id: the retry is not deferred or charged.
    assert!(admitted(
        &acquire(&*repo, "chat-1", AdmissionClass::Interactive, 1_200, 1).await
    ));
    let mut retry = request("bg-1-retry", AdmissionClass::Background, 1_300, 1);
    retry.task_id = "task-bg-1".into();
    assert!(admitted(&port(repo.acquire_admission(retry).await)));
    let snapshot = port(repo.admission_snapshot(CONN, WINDOW, 1_300).await);
    assert_eq!(snapshot.background_in_window, 1, "one task, one charge");
    port(repo.release_admission("chat-1", 1_400).await);
    assert!(matches!(
        acquire(&*repo, "bg-2", AdmissionClass::Background, 1_500, 1).await,
        AdmissionDecision::Deferred(AdmissionDeferral::BudgetExhausted { .. })
    ));
}

async fn concurrent_acquires_charge_the_budget_once<T: NativeAdmissionRepository>(repo: Arc<T>) {
    let (a, b) = tokio::join!(
        acquire(&*repo, "bg-a", AdmissionClass::Background, 1_000, 1),
        acquire(&*repo, "bg-b", AdmissionClass::Background, 1_000, 1),
    );
    assert_eq!(
        [admitted(&a), admitted(&b)].iter().filter(|x| **x).count(),
        1,
        "exactly one wins: {a:?} {b:?}"
    );
}

async fn extend_moves_a_live_lease_later_only<T: NativeAdmissionRepository>(repo: Arc<T>) {
    assert!(admitted(
        &acquire(&*repo, "chat-1", AdmissionClass::Interactive, 1_000, 1).await
    ));
    // expires_at = 6_000
    assert!(port(repo.extend_admission("chat-1", 9_000, 2_000).await));
    assert!(port(repo.extend_admission("chat-1", 4_000, 2_100).await));
    let live = port(repo.admission_snapshot(CONN, WINDOW, 8_999).await);
    assert_eq!(live.live_interactive, 1, "extended, never shortened");
    assert!(!port(repo.extend_admission("chat-1", 20_000, 9_000).await));
    assert!(!port(repo.extend_admission("missing", 20_000, 1_000).await));
    port(repo.release_admission("chat-1", 9_100).await);
    assert!(!port(repo.extend_admission("chat-1", 20_000, 9_200).await));
}

suite!(
    "native admission repository",
    NativeAdmissionRepository,
    interactive_is_admitted_and_blocks_background,
    background_off_by_default_is_refused,
    budget_is_charged_at_acquire_and_frees_with_the_window,
    reacquire_is_idempotent_while_live_and_refused_after,
    expired_leases_stop_counting_as_live,
    pause_defers_background_only_and_moves_later,
    connections_are_independent,
    malformed_requests_are_refused,
    a_retry_of_an_admitted_task_is_admitted_without_a_charge,
    concurrent_acquires_charge_the_budget_once,
    extend_moves_a_live_lease_later_only,
);
