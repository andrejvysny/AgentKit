//! `AgentHost::submit_receipted` (AGENTKIT-233): refused before any row for
//! an unknown kind, and a replay or a conflict admits nothing new.

use agentkit_engine::{
    AdmissionLookup, AdmissionReceiptRepository, EngineError, HostOptions, ReceiptedAdmission,
    Runtime, SubmitTask, TaskExecutor, admission_envelope_digest,
};
use agentkit_store::SqliteStore;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

type AgentHost = agentkit_engine::AgentHost<SqliteStore>;
type ExecutionContext = agentkit_engine::ExecutionContext<SqliteStore>;

struct Clock;
impl Runtime for Clock {
    fn now_ms(&self) -> i64 {
        1_000
    }
    fn id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

struct Silent;
#[async_trait::async_trait]
impl TaskExecutor<SqliteStore> for Silent {
    async fn execute(
        &self,
        _context: ExecutionContext,
    ) -> Result<(), EngineError<agentkit_store::StoreError>> {
        Ok(())
    }
}

fn host(store: &SqliteStore) -> AgentHost {
    AgentHost::new(
        store.clone(),
        HashMap::from([(
            "watch.evaluate".to_owned(),
            Arc::new(Silent) as Arc<dyn TaskExecutor<SqliteStore>>,
        )]),
        Arc::new(Clock),
        HostOptions::default(),
    )
    .expect("host")
}

fn task(id: &str, kind: &str, seq: u32) -> SubmitTask {
    SubmitTask {
        task_id: id.into(),
        kind: kind.into(),
        scope_id: "watch-1".into(),
        payload: json!({ "seq": seq }),
        priority: 0,
        now: 1_000,
        available_at: None,
        depends_on: vec![],
        parent_task_id: None,
        exclusive_scope: false,
    }
}

#[tokio::test]
async fn unknown_kind_is_refused_before_any_receipt() {
    let store = SqliteStore::memory(16).expect("store");
    let refused = host(&store)
        .submit_receipted(task("t1", "unknown.kind", 1), "key-1")
        .await;
    assert!(matches!(refused, Err(EngineError::NoExecutorForKind(_))));
    let lookup = store
        .lookup_admission("key-1", "any")
        .await
        .expect("lookup");
    assert_eq!(lookup, AdmissionLookup::ProvenAbsent);
}

#[tokio::test]
async fn admit_then_replay_then_conflict() {
    let store = SqliteStore::memory(16).expect("store");
    let host = host(&store);
    let first = task("t1", "watch.evaluate", 1);
    let digest = admission_envelope_digest(&first);
    let admitted = host.submit_receipted(first, "key-1").await.expect("admit");
    assert!(matches!(admitted, ReceiptedAdmission::Admitted { .. }));
    let replay = host
        .submit_receipted(task("t2", "watch.evaluate", 1), "key-1")
        .await
        .expect("replay");
    assert!(
        matches!(replay, ReceiptedAdmission::Replayed { task: Some(ref t), .. } if t.task_id == "t1")
    );
    let conflict = host
        .submit_receipted(task("t3", "watch.evaluate", 2), "key-1")
        .await
        .expect("conflict");
    assert!(matches!(conflict, ReceiptedAdmission::Conflicting { .. }));
    assert!(store.get_task("t2").await.expect("get").is_none());
    assert!(store.get_task("t3").await.expect("get").is_none());
    let lookup = store
        .lookup_admission("key-1", &digest)
        .await
        .expect("lookup");
    assert!(matches!(lookup, AdmissionLookup::Matching { .. }));
}
