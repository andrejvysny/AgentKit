//! The SQLite adapter of the native admission ledger (AGENTKIT-197): the
//! suite `agentkit-testkit` runs against its in-memory twin runs here too,
//! plus what only a file shows (leases survive a reopen, and a version-24
//! database gains the ledger tables on open).

use agentkit_native::{
    AcquireAdmission, AdmissionClass, AdmissionDecision, AdmissionPolicy, NativeAdmissionRepository,
};
use agentkit_store::SqliteStore;
use agentkit_testkit::conformance::native_admission;

#[tokio::test]
async fn sqlite_admission_repository_conforms() {
    native_admission::run(|| async { SqliteStore::memory(16).expect("store") }).await;
}

fn interactive(attempt: &str, now: i64) -> AcquireAdmission {
    AcquireAdmission {
        connection: "claude-local".into(),
        class: AdmissionClass::Interactive,
        task_id: format!("task-{attempt}"),
        attempt_id: attempt.into(),
        now,
        expires_at: now + 60_000,
        policy: AdmissionPolicy::default(),
    }
}

#[tokio::test]
async fn a_version_24_database_gains_the_admission_ledger_on_open() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("admission.db");
    let store = SqliteStore::open(&path, 16).expect("open");
    store
        .create_chat("chat-1", None, serde_json::json!({}), 1_000)
        .await
        .expect("chat");
    drop(store);
    {
        let raw = rusqlite::Connection::open(&path).expect("raw connection");
        raw.execute_batch(
            "DROP TABLE sandbox_clone; DROP TABLE task_admission_receipts; DROP TABLE native_connection_pauses; DROP TABLE native_admission_leases;",
        )
        .expect("drop");
        raw.pragma_update(None, "user_version", 24)
            .expect("downgrade");
    }
    let store = SqliteStore::open(&path, 16).expect("migrate");
    assert_eq!(store.list_chats(true).await.expect("chats").len(), 1);
    let decision = store
        .acquire_admission(interactive("chat-a", 2_000))
        .await
        .expect("acquire");
    assert!(matches!(decision, AdmissionDecision::Admitted(_)));
    drop(store);

    let store = SqliteStore::open(&path, 16).expect("reopen");
    let snapshot = store
        .admission_snapshot("claude-local", 3_600_000, 3_000)
        .await
        .expect("snapshot");
    assert_eq!(snapshot.live_interactive, 1, "the lease survives a reopen");
    drop(store);
    let raw = rusqlite::Connection::open(&path).expect("raw connection");
    let version: i64 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    assert_eq!(version, agentkit_store::SCHEMA_VERSION);
}
