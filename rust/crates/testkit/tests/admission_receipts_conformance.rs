//! The in-memory twin of the task store passes the admission receipt suite
//! (AGENTKIT-233); the SQLite adapter runs the same suite in
//! `agentkit-store`.

use agentkit_testkit::InMemoryTaskRepository;
use agentkit_testkit::conformance::admission_receipts;

#[tokio::test]
async fn in_memory_admission_receipts_conform() {
    admission_receipts::run(|| async { InMemoryTaskRepository::new() }).await;
}
