//! Conformance suite for `agentkit_engine::AdmissionReceiptRepository`
//! (AGENTKIT-233, ADR 0054): the behaviour the in-memory twin here and the
//! SQLite adapter in `agentkit-store` must share. Survival of a receipt
//! across task deletion needs a deletion path, which only the SQLite store
//! has; its own tests cover that.

use std::sync::Arc;

use agentkit_engine::{
    AdmissionLookup, AdmissionReceiptRepository, ReceiptedAdmission, RepositoryFault, SubmitTask,
    TaskRepository, admission_envelope_digest,
};
use serde_json::{Value, json};

use super::case_support::port;

/// Both ports on one store: a receipt is only meaningful next to its task.
pub trait ReceiptStore:
    TaskRepository + AdmissionReceiptRepository<Error = <Self as TaskRepository>::Error>
{
}

impl<T> ReceiptStore for T where
    T: TaskRepository + AdmissionReceiptRepository<Error = <T as TaskRepository>::Error>
{
}

fn submit(task_id: &str, payload: Value, now: i64) -> SubmitTask {
    SubmitTask {
        task_id: task_id.into(),
        kind: "watch.evaluate".into(),
        scope_id: "watch-scope".into(),
        payload,
        priority: 0,
        now,
        available_at: None,
        depends_on: Vec::new(),
        parent_task_id: None,
        exclusive_scope: false,
    }
}

async fn first_admission_creates_task_and_receipt<T: ReceiptStore>(repo: Arc<T>) {
    let input = submit("task-1", json!({"seq": 1}), 1_000);
    let digest = admission_envelope_digest(&input);
    let outcome = port(repo.admit_with_receipt(input, "key-1").await);
    let ReceiptedAdmission::Admitted { receipt, task } = outcome else {
        panic!("first admission must create: {outcome:?}");
    };
    assert_eq!(receipt.admission_key, "key-1");
    assert_eq!(receipt.task_id, "task-1");
    assert_eq!(receipt.envelope_digest, digest);
    assert_eq!(receipt.admitted_at, 1_000);
    assert_eq!(task.task_id, "task-1");
    let stored = port(repo.get_task("task-1").await);
    assert_eq!(stored.map(|task| task.task_id), Some("task-1".into()));
}

async fn lookup_of_admitted_key_matches<T: ReceiptStore>(repo: Arc<T>) {
    let input = submit("task-1", json!({"seq": 1}), 1_000);
    let digest = admission_envelope_digest(&input);
    port(repo.admit_with_receipt(input, "key-1").await);
    let lookup = port(repo.lookup_admission("key-1", &digest).await);
    let AdmissionLookup::Matching { receipt, task } = lookup else {
        panic!("admitted key must match: {lookup:?}");
    };
    assert_eq!(receipt.task_id, "task-1");
    assert_eq!(task.map(|task| task.task_id), Some("task-1".into()));
}

async fn unknown_key_is_proven_absent<T: ReceiptStore>(repo: Arc<T>) {
    let lookup = port(repo.lookup_admission("never", "digest").await);
    assert_eq!(lookup, AdmissionLookup::ProvenAbsent);
}

async fn different_digest_conflicts_on_lookup<T: ReceiptStore>(repo: Arc<T>) {
    port(
        repo.admit_with_receipt(submit("task-1", json!({"seq": 1}), 1_000), "key-1")
            .await,
    );
    let other = admission_envelope_digest(&submit("task-1", json!({"seq": 2}), 1_000));
    let lookup = port(repo.lookup_admission("key-1", &other).await);
    let AdmissionLookup::Conflicting { receipt } = lookup else {
        panic!("a different envelope must conflict: {lookup:?}");
    };
    assert_eq!(receipt.task_id, "task-1");
}

async fn replay_with_fresh_task_id_returns_original<T: ReceiptStore>(repo: Arc<T>) {
    port(
        repo.admit_with_receipt(submit("task-1", json!({"seq": 1}), 1_000), "key-1")
            .await,
    );
    let replay = port(
        repo.admit_with_receipt(submit("task-2", json!({"seq": 1}), 2_000), "key-1")
            .await,
    );
    let ReceiptedAdmission::Replayed { receipt, task } = replay else {
        panic!("same envelope must replay: {replay:?}");
    };
    assert_eq!(receipt.task_id, "task-1");
    assert_eq!(receipt.admitted_at, 1_000);
    assert_eq!(task.map(|task| task.task_id), Some("task-1".into()));
    assert!(port(repo.get_task("task-2").await).is_none());
}

async fn conflicting_admission_writes_nothing<T: ReceiptStore>(repo: Arc<T>) {
    port(
        repo.admit_with_receipt(submit("task-1", json!({"seq": 1}), 1_000), "key-1")
            .await,
    );
    let conflict = port(
        repo.admit_with_receipt(submit("task-2", json!({"seq": 2}), 2_000), "key-1")
            .await,
    );
    assert!(
        matches!(conflict, ReceiptedAdmission::Conflicting { ref receipt } if receipt.task_id == "task-1"),
        "a different envelope under one key must conflict: {conflict:?}"
    );
    assert!(port(repo.get_task("task-2").await).is_none());
}

async fn task_id_collision_without_receipt_is_refused<T: ReceiptStore>(repo: Arc<T>) {
    port(
        repo.submit(submit("task-1", json!({"seq": 1}), 1_000))
            .await,
    );
    let collision = repo
        .admit_with_receipt(submit("task-1", json!({"seq": 1}), 2_000), "key-1")
        .await;
    match collision {
        Err(error) => assert!(error.is_duplicate(), "expected duplicate: {error}"),
        Ok(outcome) => panic!("an unreceipted task id must not be adopted: {outcome:?}"),
    }
    let lookup = port(repo.lookup_admission("key-1", "any").await);
    assert_eq!(lookup, AdmissionLookup::ProvenAbsent);
}

async fn empty_key_is_invalid_input<T: ReceiptStore>(repo: Arc<T>) {
    let admit = repo
        .admit_with_receipt(submit("task-1", json!({}), 1_000), "")
        .await;
    assert!(
        admit
            .as_ref()
            .err()
            .and_then(|e| e.invalid_input())
            .is_some(),
        "empty key must be invalid input"
    );
    let lookup = repo.lookup_admission("", "digest").await;
    assert!(
        lookup
            .err()
            .and_then(|e| e.invalid_input().map(str::to_owned))
            .is_some()
    );
    assert!(port(repo.get_task("task-1").await).is_none());
}

async fn digest_ignores_task_id_priority_and_timing<T: ReceiptStore>(_repo: Arc<T>) {
    let mut first = submit("a", json!({"x": [1, 2]}), 1);
    let mut second = submit("b", json!({"x": [1, 2]}), 99);
    first.priority = 1;
    second.priority = 7;
    second.available_at = Some(500);
    assert_eq!(
        admission_envelope_digest(&first),
        admission_envelope_digest(&second)
    );
    second.scope_id = "other".into();
    assert_ne!(
        admission_envelope_digest(&first),
        admission_envelope_digest(&second)
    );
}

suite!(
    "admission receipts",
    ReceiptStore,
    first_admission_creates_task_and_receipt,
    lookup_of_admitted_key_matches,
    unknown_key_is_proven_absent,
    different_digest_conflicts_on_lookup,
    replay_with_fresh_task_id_returns_original,
    conflicting_admission_writes_nothing,
    task_id_collision_without_receipt_is_refused,
    empty_key_is_invalid_input,
    digest_ignores_task_id_priority_and_timing,
);
