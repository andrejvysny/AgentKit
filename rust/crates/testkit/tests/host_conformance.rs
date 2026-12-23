//! The hosts context's suites on the in-memory journal and the fake
//! transport (ADR 0058).

use agentkit_testkit::InMemoryHostOperationRepository;
use agentkit_testkit::conformance::{host_operation_repository, host_transport};

#[tokio::test]
async fn in_memory_host_operation_repository_conforms() {
    host_operation_repository::run(|| async { InMemoryHostOperationRepository::new() }).await;
}

#[tokio::test]
async fn fake_host_transport_conforms() {
    host_transport::run(|| async { host_transport::fake_harness() }).await;
}
