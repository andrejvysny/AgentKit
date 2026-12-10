//! Owner grant batches (network presets): a batch never overrides an owner
//! rejection, settles the pending requests of the targets it grants, and
//! is all or nothing. Rejected requests are listed.

use std::sync::Arc;

use agentkit_workspaces::{
    GrantId, GrantSource, NetworkGrant, NetworkRequest, OwnerGrants, RepositoryError,
    RequestDecision, RequestState, WorkspaceId, WorkspaceRepository,
};

use super::network::{denial, record};
use super::{assert_invalid, create, grant, port};

async fn reject<T: WorkspaceRepository>(repo: &T, request: &NetworkRequest) -> NetworkRequest {
    let decided = port(
        repo.decide_request(&request.id, &RequestDecision::Reject)
            .await,
    );
    decided.request
}

fn approved(request: &NetworkRequest) -> NetworkRequest {
    NetworkRequest {
        state: RequestState::Approved,
        ..request.clone()
    }
}

/// Per target: an active grant is returned (a rejection does not matter);
/// else a rejection skips it; else the grant is inserted. Each granted
/// target's pending request, on exactly its port, becomes `Approved`.
pub(super) async fn owner_grants_skip_rejections_and_settle_pending<T: WorkspaceRepository>(
    repo: Arc<T>,
) {
    let ws = create(&*repo, "ws-1").await;
    let rejected = record(&*repo, &denial("r-1", &ws.id, "a.example", 443, 100)).await;
    let rejected = reject(&*repo, &rejected).await;
    let pending = record(&*repo, &denial("r-2", &ws.id, "b.example", 443, 110)).await;
    let other_port = record(&*repo, &denial("r-3", &ws.id, "b.example", 80, 120)).await;
    // Rejected, then granted explicitly: the target is already allowed.
    let overridden = record(&*repo, &denial("r-4", &ws.id, "d.example", 443, 50)).await;
    let overridden = reject(&*repo, &overridden).await;
    let explicit = grant("g-d", &ws.id, "d.example", 443, 130);
    port(repo.insert_grant(&explicit).await);
    let pypi = port(repo.list_active_grants(&ws.id).await)
        .into_iter()
        .find(|grant| grant.target.host() == "pypi.org")
        .expect("default grant");
    let neighbour = create(&*repo, "ws-2").await;
    let foreign = record(&*repo, &denial("r-9", &neighbour.id, "c.example", 443, 1)).await;
    reject(&*repo, &foreign).await;

    let batch = [
        grant("g-a", &ws.id, "a.example", 443, 200),
        grant("g-b", &ws.id, "b.example", 443, 200),
        grant("g-c", &ws.id, "c.example", 443, 200),
        grant("g-d2", &ws.id, "d.example", 443, 200),
        grant("g-p", &ws.id, "pypi.org", 443, 200),
    ];
    let outcome = port(repo.insert_owner_grants(&ws.id, &batch).await);

    assert_eq!(
        outcome,
        OwnerGrants {
            granted: vec![
                batch[1].clone(),
                batch[2].clone(),
                explicit.clone(),
                pypi.clone()
            ],
            skipped: vec![rejected.clone()],
            settled: vec![approved(&pending)],
        }
    );
    let active = port(repo.list_active_grants(&ws.id).await);
    assert!(active.contains(&batch[1]) && active.contains(&batch[2]));
    assert!(
        active
            .iter()
            .all(|grant| grant.target.host() != "a.example")
    );
    assert!(active.iter().all(|grant| grant.id != batch[3].id));
    assert_eq!(
        port(repo.list_pending_requests(&ws.id).await),
        vec![other_port]
    );
    assert_eq!(
        port(repo.list_rejected_requests(&ws.id).await),
        vec![overridden, rejected]
    );
    assert_eq!(
        port(repo.list_rejected_requests(&neighbour.id).await).len(),
        1
    );
    // The settled request is decided: it cannot be decided again.
    assert_eq!(
        repo.decide_request(&pending.id, &RequestDecision::Reject)
            .await,
        Err(RepositoryError::RequestNotPending {
            request_id: pending.id.clone(),
            state: RequestState::Approved,
        })
    );

    // The same batch again changes nothing and settles nothing.
    let again = port(repo.insert_owner_grants(&ws.id, &batch).await);
    assert_eq!(
        again,
        OwnerGrants {
            settled: Vec::new(),
            ..outcome
        }
    );
    assert_eq!(port(repo.list_active_grants(&ws.id).await), active);
}

/// Every refusal is decided before anything is written: no grant of the
/// batch is stored and no request is settled.
pub(super) async fn owner_grants_are_all_or_nothing<T: WorkspaceRepository>(repo: Arc<T>) {
    let ws = create(&*repo, "ws-1").await;
    let other = create(&*repo, "ws-2").await;
    let pending = record(&*repo, &denial("r-1", &ws.id, "a.example", 443, 100)).await;
    let first = grant("g-a", &ws.id, "a.example", 443, 200);
    let stored = grant("g-x", &ws.id, "x.example", 443, 150);
    port(repo.insert_grant(&stored).await);
    let before = port(repo.list_active_grants(&ws.id).await);

    let missing = WorkspaceId::new("nope");
    for batch in [vec![], vec![grant("g-n", &missing, "a.example", 443, 1)]] {
        assert_eq!(
            repo.insert_owner_grants(&missing, &batch).await,
            Err(RepositoryError::WorkspaceNotFound(missing.clone()))
        );
    }
    let refused = [
        NetworkGrant {
            revoked_at: Some(201),
            ..grant("g-b", &ws.id, "b.example", 443, 200)
        },
        NetworkGrant {
            source: GrantSource::Default,
            ..grant("g-b", &ws.id, "b.example", 443, 200)
        },
        grant("g-b", &other.id, "b.example", 443, 200),
        grant("g-b", &ws.id, "a.example", 443, 200),
        grant("g-a", &ws.id, "b.example", 443, 200),
        // No active grant and no rejection: inserting reuses a stored id.
        NetworkGrant {
            id: GrantId::new("g-x"),
            ..grant("g-b", &ws.id, "b.example", 443, 200)
        },
    ];
    for second in refused {
        let batch = [
            first.clone(),
            second,
            grant("g-c", &ws.id, "c.example", 443, 200),
        ];
        assert_invalid(repo.insert_owner_grants(&ws.id, &batch).await);
        assert_eq!(port(repo.list_active_grants(&ws.id).await), before);
        assert_eq!(
            port(repo.list_pending_requests(&ws.id).await),
            vec![pending.clone()]
        );
    }
    assert_eq!(port(repo.list_active_grants(&other.id).await).len(), 3);

    assert_eq!(
        port(repo.insert_owner_grants(&ws.id, &[]).await),
        OwnerGrants::default()
    );
    let outcome = port(
        repo.insert_owner_grants(&ws.id, std::slice::from_ref(&first))
            .await,
    );
    assert_eq!(
        outcome,
        OwnerGrants {
            granted: vec![first],
            skipped: Vec::new(),
            settled: vec![approved(&pending)],
        }
    );
}
