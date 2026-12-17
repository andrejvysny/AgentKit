//! The SQLite adapter of the admission receipt ledger (AGENTKIT-233, ADR
//! 0054): the shared suite, plus what only the store can show: a receipt
//! survives every task deletion path and a reopen, and a version-25 file
//! gains the ledger on open.

use agentkit_engine::{
    AdmissionLookup, AdmissionReceiptRepository, ReceiptedAdmission, SubmitTask,
    admission_envelope_digest,
};
use agentkit_store::SqliteStore;
use agentkit_testkit::conformance::admission_receipts;
use serde_json::json;

#[tokio::test]
async fn sqlite_admission_receipts_conform() {
    admission_receipts::run(|| async { SqliteStore::memory(16).expect("store") }).await;
}

fn submit(task_id: &str, scope: &str) -> SubmitTask {
    SubmitTask {
        task_id: task_id.into(),
        kind: "watch.evaluate".into(),
        scope_id: scope.into(),
        payload: json!({"seq": 1}),
        priority: 0,
        now: 1_000,
        available_at: None,
        depends_on: Vec::new(),
        parent_task_id: None,
        exclusive_scope: false,
    }
}

async fn admit(store: &SqliteStore, task_id: &str, scope: &str, key: &str) -> String {
    let input = submit(task_id, scope);
    let digest = admission_envelope_digest(&input);
    let outcome = store.admit_with_receipt(input, key).await.expect("admit");
    assert!(matches!(outcome, ReceiptedAdmission::Admitted { .. }));
    digest
}

async fn assert_matching_without_task(store: &SqliteStore, key: &str, digest: &str) {
    let lookup = store.lookup_admission(key, digest).await.expect("lookup");
    let AdmissionLookup::Matching { receipt, task } = lookup else {
        panic!("receipt must survive deletion: {lookup:?}");
    };
    assert_eq!(receipt.admission_key, key);
    assert!(task.is_none(), "the task itself is gone");
}

#[tokio::test]
async fn receipt_survives_delete_by_scope_and_blocks_readmission() {
    let store = SqliteStore::memory(16).expect("store");
    let digest = admit(&store, "task-1", "watch-scope", "key-1").await;
    store
        .delete_by_scope("watch-scope")
        .await
        .expect("delete scope");
    assert!(store.get_task("task-1").await.expect("get").is_none());
    assert_matching_without_task(&store, "key-1", &digest).await;
    let replay = store
        .admit_with_receipt(submit("task-2", "watch-scope"), "key-1")
        .await
        .expect("replay");
    assert!(
        matches!(replay, ReceiptedAdmission::Replayed { task: None, .. }),
        "a deleted admission replays, it is never re-admitted: {replay:?}"
    );
    assert!(store.get_task("task-2").await.expect("get").is_none());
}

#[tokio::test]
async fn receipt_survives_delete_chat() {
    let store = SqliteStore::memory(16).expect("store");
    store
        .create_chat("chat-1", None, json!({}), 500)
        .await
        .expect("chat");
    let digest = admit(&store, "task-1", "chat-1", "key-1").await;
    store.cancel_task("task-1", 1_100).await.expect("cancel");
    store.delete_chat("chat-1").await.expect("delete chat");
    assert!(store.get_task("task-1").await.expect("get").is_none());
    assert_matching_without_task(&store, "key-1", &digest).await;
}

#[tokio::test]
async fn receipt_survives_a_reopen() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("receipts.db");
    let store = SqliteStore::open(&path, 16).expect("open");
    let digest = admit(&store, "task-1", "watch-scope", "key-1").await;
    drop(store);
    let store = SqliteStore::open(&path, 16).expect("reopen");
    let lookup = store
        .lookup_admission("key-1", &digest)
        .await
        .expect("lookup");
    assert!(matches!(
        lookup,
        AdmissionLookup::Matching { task: Some(_), .. }
    ));
    let receipts = store
        .admission_receipts_for_task("task-1")
        .await
        .expect("receipts");
    assert_eq!(receipts.len(), 1);
}

#[tokio::test]
async fn a_version_25_database_gains_the_receipt_ledger_on_open() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("receipts.db");
    drop(SqliteStore::open(&path, 16).expect("open"));
    {
        let raw = rusqlite::Connection::open(&path).expect("raw connection");
        // The v25 fixture predates both v26 receipts and v27 sandbox clones.
        // Leave exact schema validation enabled during the upgrade.
        raw.execute_batch("DROP TABLE sandbox_clone; DROP TABLE task_admission_receipts;")
            .expect("drop ledger");
        raw.pragma_update(None, "user_version", 25)
            .expect("downgrade");
    }
    let store = SqliteStore::open(&path, 16).expect("upgrade");
    let digest = admit(&store, "task-1", "watch-scope", "key-1").await;
    let lookup = store
        .lookup_admission("key-1", &digest)
        .await
        .expect("lookup");
    assert!(matches!(lookup, AdmissionLookup::Matching { .. }));
}
