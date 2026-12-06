//! The admission ledger's in-memory twin must satisfy the port exactly as
//! the SQLite adapter does (AGENTKIT-197).

use agentkit_testkit::{InMemoryAdmissionRepository, conformance::native_admission};

#[tokio::test]
async fn in_memory_admission_repository_conforms() {
    native_admission::run(|| async { InMemoryAdmissionRepository::new() }).await;
}

#[test]
fn suite_has_unique_case_names() {
    let mut names = native_admission::CASES.to_vec();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), native_admission::CASES.len());
}
