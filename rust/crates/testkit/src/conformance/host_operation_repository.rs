//! Conformance suite for `agentkit_hosts::HostOperationRepository` (ADR
//! 0058): the journal behaviour every implementation (the in-memory twin
//! here, the SQLite adapter of AK-R.2) must share. Each case runs on a
//! repository built fresh by `run`.

use std::sync::Arc;

use agentkit_hosts::{
    Effect, HostId, HostOperationRepository, InsertOutcome, NewOperation, NotStartedReason,
    OperationId, OperationKind, OperationOutcome, OperationPhase, OperationUpdate, RemoteRoot,
    RepositoryError, Sha256,
};

use super::case_support::port;

suite!(
    "host operation repository",
    HostOperationRepository,
    insert_records_a_dispatching_row,
    insert_of_the_same_operation_returns_the_stored_row,
    insert_with_other_arguments_conflicts,
    changing_operation_on_an_overlapping_root_is_busy,
    read_only_operations_never_hold_or_wait_for_a_root,
    disjoint_roots_and_other_hosts_do_not_conflict,
    settled_and_uncertain_rows_free_or_hold_the_root,
    phase_moves_follow_the_documented_rules,
    finished_needs_an_outcome_and_only_finished_has_one,
    finished_repeats_only_with_the_same_outcome,
    update_of_an_unknown_id_is_not_found,
    updated_at_never_moves_backwards,
    open_operations_filter_and_order,
);

fn host(id: &str) -> HostId {
    HostId::parse(id).expect("host id")
}

fn op_id(id: &str) -> OperationId {
    OperationId::parse(id).expect("operation id")
}

fn root(path: &str) -> RemoteRoot {
    RemoteRoot::parse(path).expect("root")
}

fn digest(text: &str) -> Sha256 {
    Sha256::of(text.as_bytes())
}

fn new_op(id: &str, host_id: &str, root_path: &str, effect: Effect) -> NewOperation {
    NewOperation {
        id: op_id(id),
        host_id: host(host_id),
        root: root(root_path),
        kind: OperationKind::Command,
        effect,
        args_digest: digest(id),
    }
}

fn changing(id: &str, root_path: &str) -> NewOperation {
    new_op(id, "h1", root_path, Effect::Changing)
}

async fn insert<T: HostOperationRepository>(repo: &T, new: &NewOperation, now: i64) {
    match port(repo.insert_operation(new, now).await) {
        InsertOutcome::Inserted(_) => {}
        InsertOutcome::Existing(row) => panic!("expected a new row, got {row:?}"),
    }
}

async fn finish<T: HostOperationRepository>(repo: &T, id: &str, now: i64) {
    port(
        repo.update_operation(
            &op_id(id),
            &OperationUpdate::finished(OperationOutcome::Exited(0)),
            now,
        )
        .await,
    );
}

async fn insert_records_a_dispatching_row<T: HostOperationRepository>(repo: Arc<T>) {
    let new = changing("op-1", "/srv/app");
    let InsertOutcome::Inserted(row) = port(repo.insert_operation(&new, 10).await) else {
        panic!("expected Inserted");
    };
    assert_eq!(row.phase, OperationPhase::Dispatching);
    assert_eq!(row.outcome, None);
    assert_eq!((row.created_at, row.updated_at), (10, 10));
    assert!(new.same_as(&row));
    let stored = port(repo.operation(&new.id).await).expect("stored row");
    assert_eq!(stored, row);
    assert_eq!(port(repo.operation(&op_id("other")).await), None);
}

async fn insert_of_the_same_operation_returns_the_stored_row<T: HostOperationRepository>(
    repo: Arc<T>,
) {
    let new = changing("op-1", "/srv/app");
    insert(repo.as_ref(), &new, 10).await;
    port(
        repo.update_operation(&new.id, &OperationUpdate::to(OperationPhase::Running), 11)
            .await,
    );
    let InsertOutcome::Existing(row) = port(repo.insert_operation(&new, 20).await) else {
        panic!("expected Existing");
    };
    assert_eq!(row.phase, OperationPhase::Running);
    assert_eq!(row.updated_at, 11, "a replayed insert changes nothing");
    // The same id replays even while the row holds its root.
    assert!(matches!(
        port(repo.insert_operation(&new, 21).await),
        InsertOutcome::Existing(_)
    ));
}

async fn insert_with_other_arguments_conflicts<T: HostOperationRepository>(repo: Arc<T>) {
    let new = changing("op-1", "/srv/app");
    insert(repo.as_ref(), &new, 10).await;
    let variants = [
        NewOperation {
            args_digest: digest("other"),
            ..new.clone()
        },
        NewOperation {
            root: root("/srv/other"),
            ..new.clone()
        },
        NewOperation {
            host_id: host("h2"),
            ..new.clone()
        },
        NewOperation {
            kind: OperationKind::Write,
            ..new.clone()
        },
        NewOperation {
            effect: Effect::ReadOnly,
            ..new.clone()
        },
    ];
    for variant in variants {
        assert_eq!(
            repo.insert_operation(&variant, 11).await,
            Err(RepositoryError::OperationConflict(new.id.clone())),
            "{variant:?}"
        );
    }
}

async fn changing_operation_on_an_overlapping_root_is_busy<T: HostOperationRepository>(
    repo: Arc<T>,
) {
    insert(repo.as_ref(), &changing("op-1", "/srv/app"), 10).await;
    for (id, path) in [
        ("same", "/srv/app"),
        ("inner", "/srv/app/sub"),
        ("outer", "/srv"),
    ] {
        assert_eq!(
            repo.insert_operation(&changing(id, path), 11).await,
            Err(RepositoryError::RootBusy {
                holder: op_id("op-1")
            }),
            "{path}"
        );
        assert_eq!(
            port(repo.operation(&op_id(id)).await),
            None,
            "refusal writes nothing"
        );
    }
    // A sibling whose name only starts the same is not inside the root.
    insert(repo.as_ref(), &changing("sibling", "/srv/application"), 12).await;
}

async fn read_only_operations_never_hold_or_wait_for_a_root<T: HostOperationRepository>(
    repo: Arc<T>,
) {
    insert(repo.as_ref(), &changing("writer", "/srv/app"), 10).await;
    insert(
        repo.as_ref(),
        &new_op("reader", "h1", "/srv/app", Effect::ReadOnly),
        11,
    )
    .await;
    finish(repo.as_ref(), "writer", 12).await;
    insert(
        repo.as_ref(),
        &new_op("reader-2", "h1", "/srv/app", Effect::ReadOnly),
        13,
    )
    .await;
    // Open readers do not hold the root against a writer.
    insert(repo.as_ref(), &changing("writer-2", "/srv/app"), 14).await;
}

async fn disjoint_roots_and_other_hosts_do_not_conflict<T: HostOperationRepository>(repo: Arc<T>) {
    insert(repo.as_ref(), &changing("a", "/srv/app"), 10).await;
    insert(repo.as_ref(), &changing("b", "/srv/other"), 11).await;
    insert(
        repo.as_ref(),
        &new_op("c", "h2", "/srv/app", Effect::Changing),
        12,
    )
    .await;
}

async fn settled_and_uncertain_rows_free_or_hold_the_root<T: HostOperationRepository>(
    repo: Arc<T>,
) {
    insert(repo.as_ref(), &changing("a", "/srv/app"), 10).await;
    port(
        repo.update_operation(
            &op_id("a"),
            &OperationUpdate::to(OperationPhase::Uncertain),
            11,
        )
        .await,
    );
    assert_eq!(
        repo.insert_operation(&changing("b", "/srv/app"), 12).await,
        Err(RepositoryError::RootBusy { holder: op_id("a") }),
        "an uncertain operation keeps its root"
    );
    port(
        repo.update_operation(
            &op_id("a"),
            &OperationUpdate::finished(OperationOutcome::Abandoned),
            13,
        )
        .await,
    );
    insert(repo.as_ref(), &changing("b", "/srv/app"), 14).await;
}

async fn phase_moves_follow_the_documented_rules<T: HostOperationRepository>(repo: Arc<T>) {
    use OperationPhase::{Dispatching, Finished, Running, Uncertain};
    let phases = [Dispatching, Running, Uncertain, Finished];
    for (index, from) in phases.iter().enumerate() {
        for (target_index, to) in phases.iter().enumerate() {
            let id = format!("op-{index}-{target_index}");
            let new = new_op(&id, "h1", "/srv/app", Effect::ReadOnly);
            insert(repo.as_ref(), &new, 10).await;
            let into = |phase: OperationPhase| {
                if phase == Finished {
                    OperationUpdate::finished(OperationOutcome::Cancelled)
                } else {
                    OperationUpdate::to(phase)
                }
            };
            if *from != Dispatching {
                port(repo.update_operation(&new.id, &into(*from), 11).await);
            }
            let answer = repo.update_operation(&new.id, &into(*to), 12).await;
            let allowed = from.may_move_to(*to);
            assert_eq!(answer.is_ok(), allowed, "{from:?} -> {to:?}: {answer:?}");
            if !allowed {
                assert_eq!(
                    answer,
                    Err(RepositoryError::InvalidTransition {
                        operation_id: new.id.clone(),
                        from: *from,
                        to: *to,
                    })
                );
                let stored = port(repo.operation(&new.id).await).expect("row");
                assert_eq!(stored.phase, *from, "a refused move changes nothing");
            }
        }
    }
    assert!(!Finished.may_move_to(Running));
    assert!(!Running.may_move_to(Dispatching));
}

async fn finished_needs_an_outcome_and_only_finished_has_one<T: HostOperationRepository>(
    repo: Arc<T>,
) {
    insert(repo.as_ref(), &changing("a", "/srv/app"), 10).await;
    let missing = OperationUpdate {
        phase: OperationPhase::Finished,
        outcome: None,
    };
    assert!(matches!(
        repo.update_operation(&op_id("a"), &missing, 11).await,
        Err(RepositoryError::InvalidInput(_))
    ));
    let stray = OperationUpdate {
        phase: OperationPhase::Running,
        outcome: Some(OperationOutcome::Exited(0)),
    };
    assert!(matches!(
        repo.update_operation(&op_id("a"), &stray, 11).await,
        Err(RepositoryError::InvalidInput(_))
    ));
    let row = port(repo.operation(&op_id("a")).await).expect("row");
    assert_eq!(row.phase, OperationPhase::Dispatching);
}

async fn finished_repeats_only_with_the_same_outcome<T: HostOperationRepository>(repo: Arc<T>) {
    insert(repo.as_ref(), &changing("a", "/srv/app"), 10).await;
    let outcome = OperationOutcome::NotStarted(NotStartedReason::Unreachable);
    port(
        repo.update_operation(&op_id("a"), &OperationUpdate::finished(outcome.clone()), 11)
            .await,
    );
    let repeated = port(
        repo.update_operation(&op_id("a"), &OperationUpdate::finished(outcome.clone()), 12)
            .await,
    );
    assert_eq!(repeated.outcome, Some(outcome.clone()));
    assert_eq!(
        repo.update_operation(
            &op_id("a"),
            &OperationUpdate::finished(OperationOutcome::Exited(1)),
            13,
        )
        .await,
        Err(RepositoryError::InvalidTransition {
            operation_id: op_id("a"),
            from: OperationPhase::Finished,
            to: OperationPhase::Finished,
        })
    );
    let stored = port(repo.operation(&op_id("a")).await).expect("row");
    assert_eq!(stored.outcome, Some(outcome));
}

async fn update_of_an_unknown_id_is_not_found<T: HostOperationRepository>(repo: Arc<T>) {
    assert_eq!(
        repo.update_operation(
            &op_id("none"),
            &OperationUpdate::to(OperationPhase::Running),
            1
        )
        .await,
        Err(RepositoryError::OperationNotFound(op_id("none")))
    );
}

async fn updated_at_never_moves_backwards<T: HostOperationRepository>(repo: Arc<T>) {
    insert(repo.as_ref(), &changing("a", "/srv/app"), 50).await;
    let row = port(
        repo.update_operation(
            &op_id("a"),
            &OperationUpdate::to(OperationPhase::Running),
            40,
        )
        .await,
    );
    assert_eq!(row.updated_at, 50);
    assert_eq!(row.created_at, 50);
    let row = port(
        repo.update_operation(
            &op_id("a"),
            &OperationUpdate::to(OperationPhase::Uncertain),
            60,
        )
        .await,
    );
    assert_eq!(row.updated_at, 60);
}

async fn open_operations_filter_and_order<T: HostOperationRepository>(repo: Arc<T>) {
    insert(
        repo.as_ref(),
        &new_op("late", "h1", "/srv/a", Effect::ReadOnly),
        30,
    )
    .await;
    insert(
        repo.as_ref(),
        &new_op("b-early", "h1", "/srv/b", Effect::ReadOnly),
        10,
    )
    .await;
    insert(
        repo.as_ref(),
        &new_op("a-early", "h1", "/srv/c", Effect::ReadOnly),
        10,
    )
    .await;
    insert(
        repo.as_ref(),
        &new_op("done", "h1", "/srv/d", Effect::ReadOnly),
        5,
    )
    .await;
    insert(
        repo.as_ref(),
        &new_op("other-host", "h2", "/srv/a", Effect::ReadOnly),
        1,
    )
    .await;
    finish(repo.as_ref(), "done", 6).await;
    let ids = |rows: Vec<agentkit_hosts::HostOperation>| -> Vec<String> {
        rows.into_iter().map(|row| row.id.to_string()).collect()
    };
    assert_eq!(
        ids(port(repo.open_operations(Some(&host("h1"))).await)),
        ["a-early", "b-early", "late"]
    );
    assert_eq!(
        ids(port(repo.open_operations(None).await)),
        ["other-host", "a-early", "b-early", "late"]
    );
}
