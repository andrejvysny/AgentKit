//! Clone records (ADR 0050 §4): one per (workspace, folder), written once,
//! the export base moved only by a compare-and-swap, ended once.

use std::sync::Arc;

use agentkit_workspaces::{
    CloneRecord, CloneState, ObjectFormat, ObjectId, OperationId, RelPath, RepositoryError, Sha256,
    WorkspaceId, WorkspaceRepository, WorkspaceState,
};

use super::{
    ACQUIRED, DURING, TTL, acquire, acquire_at, assert_invalid, assert_lost, assert_state_conflict,
    create, port,
};

fn id(fill: char) -> ObjectId {
    ObjectId::parse_any(&fill.to_string().repeat(40)).expect("id")
}

fn folder(path: &str) -> RelPath {
    RelPath::parse(path).expect("folder")
}

fn record(workspace: &WorkspaceId, path: &str, at: i64) -> CloneRecord {
    CloneRecord {
        workspace_id: workspace.clone(),
        folder: folder(path),
        object_format: ObjectFormat::Sha1,
        base_commit: id('1'),
        base_tree: id('2'),
        guest_base_commit: id('3'),
        host_base_commit: id('1'),
        export_base_tree: id('2'),
        copy_in_sha256: Sha256::of(b"tar"),
        copy_in_operation: OperationId::new("clone:1"),
        state: CloneState::Ready,
        created_at: at,
        updated_at: at,
    }
}

fn assert_clone_conflict<T: std::fmt::Debug>(outcome: Result<T, RepositoryError>) {
    assert!(
        matches!(outcome, Err(RepositoryError::CloneConflict { .. })),
        "{outcome:?}"
    );
}

fn assert_stale<T: std::fmt::Debug>(outcome: Result<T, RepositoryError>) {
    assert!(
        matches!(outcome, Err(RepositoryError::StaleCloneBase { .. })),
        "{outcome:?}"
    );
}

fn assert_not_found<T: std::fmt::Debug>(outcome: Result<T, RepositoryError>) {
    assert!(
        matches!(outcome, Err(RepositoryError::CloneNotFound { .. })),
        "{outcome:?}"
    );
}

pub(super) async fn insert_clone_writes_once_and_replays_the_same_clone<T: WorkspaceRepository>(
    repo: Arc<T>,
) {
    let ws = create(&*repo, "ws-1").await;
    let lease = acquire(&*repo, &ws.id).await;
    // The record's own times are not trusted: the write stamps `now`.
    let first = record(&ws.id, "code/s1", 0);
    assert!(port(repo.insert_clone(&lease, &first, DURING).await));
    let stored = record(&ws.id, "code/s1", DURING);
    // A redelivered copy-in writes the same clone again: nothing changes,
    // not even the times.
    let again = record(&ws.id, "code/s1", DURING + 1);
    assert!(!port(repo.insert_clone(&lease, &again, DURING + 1).await));
    assert_eq!(
        port(repo.clone_record(&ws.id, &folder("code/s1")).await),
        Some(stored)
    );
    // Another clone in the same folder is refused.
    let other = CloneRecord {
        guest_base_commit: id('4'),
        ..record(&ws.id, "code/s1", DURING)
    };
    assert_clone_conflict(repo.insert_clone(&lease, &other, DURING).await);
    // Another folder is another record.
    assert!(port(
        repo.insert_clone(&lease, &record(&ws.id, "code/s2", DURING), DURING)
            .await
    ));
    assert_eq!(
        port(repo.clone_record(&ws.id, &folder("code/none")).await),
        None
    );
}

pub(super) async fn insert_clone_checks_lease_then_workspace<T: WorkspaceRepository>(repo: Arc<T>) {
    let ws = create(&*repo, "ws-1").await;
    let other = create(&*repo, "ws-2").await;
    let lease = acquire(&*repo, &ws.id).await;
    // The lease's expiry is not trusted from the token.
    let expired = ACQUIRED + TTL;
    assert_lost(
        repo.insert_clone(&lease, &record(&ws.id, "code/s1", expired), expired)
            .await,
        &ws.id,
    );
    assert_invalid(
        repo.insert_clone(&lease, &record(&other.id, "code/s1", DURING), DURING)
            .await,
    );
    port(repo.mark_deleted(&lease, DURING).await);
    assert_state_conflict(
        repo.insert_clone(&lease, &record(&ws.id, "code/s1", DURING), DURING)
            .await,
        WorkspaceState::Deleted,
    );
    assert_eq!(
        port(repo.clone_record(&ws.id, &folder("code/s1")).await),
        None
    );
}

pub(super) async fn advance_clone_compares_and_swaps_the_export_base<T: WorkspaceRepository>(
    repo: Arc<T>,
) {
    let ws = create(&*repo, "ws-1").await;
    let lease = acquire(&*repo, &ws.id).await;
    let path = folder("code/s1");
    assert_not_found(
        repo.advance_clone(&lease, &path, &id('2'), &id('5'), &id('6'), DURING)
            .await,
    );
    assert!(port(
        repo.insert_clone(&lease, &record(&ws.id, "code/s1", DURING), DURING)
            .await
    ));
    let moved = port(
        repo.advance_clone(&lease, &path, &id('2'), &id('5'), &id('6'), DURING + 1)
            .await,
    );
    assert_eq!(
        (
            &moved.host_base_commit,
            &moved.export_base_tree,
            moved.updated_at
        ),
        (&id('5'), &id('6'), DURING + 1)
    );
    assert_eq!((&moved.base_commit, &moved.base_tree), (&id('1'), &id('2')));
    // A second accept computed against the old base loses.
    assert_stale(
        repo.advance_clone(&lease, &path, &id('2'), &id('7'), &id('8'), DURING + 2)
            .await,
    );
    assert_eq!(
        port(repo.clone_record(&ws.id, &path).await),
        Some(moved.clone())
    );
    let stale_lease = acquire_at(&*repo, &create(&*repo, "ws-3").await.id, "t", ACQUIRED).await;
    let foreign = repo
        .advance_clone(&stale_lease, &path, &id('6'), &id('7'), &id('8'), DURING)
        .await;
    assert_not_found(foreign);
}

pub(super) async fn end_clone_is_idempotent_and_stops_advances<T: WorkspaceRepository>(
    repo: Arc<T>,
) {
    let ws = create(&*repo, "ws-1").await;
    let lease = acquire(&*repo, &ws.id).await;
    let path = folder("code/s1");
    assert_not_found(repo.end_clone(&lease, &path, DURING).await);
    assert!(port(
        repo.insert_clone(&lease, &record(&ws.id, "code/s1", DURING), DURING)
            .await
    ));
    let ended = port(repo.end_clone(&lease, &path, DURING + 1).await);
    assert_eq!(
        (ended.state, ended.updated_at),
        (CloneState::Ended, DURING + 1)
    );
    let again = port(repo.end_clone(&lease, &path, DURING + 2).await);
    assert_eq!(again, ended);
    assert_stale(
        repo.advance_clone(&lease, &path, &id('2'), &id('5'), &id('6'), DURING + 3)
            .await,
    );
}
