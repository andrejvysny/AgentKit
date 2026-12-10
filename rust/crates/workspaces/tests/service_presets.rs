//! Network presets: one owner call grants exactly a preset's hosts, live,
//! and nothing else; granting it again changes nothing; it leaves other
//! hosts' requests and rejections as they were.

mod support;

use std::collections::BTreeSet;

use agentkit_testkit::Program;
use agentkit_workspaces::{
    GrantSource, NetworkDecision, NetworkPreset, OperationId, OperationPhase, RepositoryError,
    RequestState, SandboxError, WorkspaceId, WorkspaceRepository,
};
use support::{CURL, SUCCEEDED, TRUE, World, ctx, exec, home, settled};

/// Connects to crates.io:443.
const CURL_CRATES: &str = "curl https://crates.io/";
/// Connects to crates.io:443 after 5 s and exits 0 after 6 s.
const CURL_CRATES_LATER: &str = "sleep 5; curl https://crates.io/";
/// Connects to the address of no preset on port 443.
const CURL_ADDRESS: &str = "curl https://203.0.113.7/";

/// Returns once operation `op` runs on the guest.
async fn running(world: &World, op: &str) {
    for _ in 0..100_000 {
        let row = world.repo.operation(&OperationId::new(op)).await.unwrap();
        if row.is_some_and(|row| row.phase == OperationPhase::Running) {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("{op} never ran");
}

async fn active(world: &World, ws: &WorkspaceId) -> BTreeSet<String> {
    world
        .repo
        .list_active_grants(ws)
        .await
        .unwrap()
        .iter()
        .map(|grant| grant.target.to_string())
        .collect()
}

/// Granting `cargo` adds exactly its three hosts on 443, as owner grants,
/// and a command already running on the machine reaches them after the
/// grant: the policy is pushed live, not only at the next operation.
#[tokio::test]
async fn a_preset_grants_exactly_its_hosts_live() {
    let world = World::new();
    world
        .fake
        .script(CURL_CRATES, Program::connect("crates.io", 443))
        .script(CURL_ADDRESS, Program::connect("203.0.113.7", 443))
        .script(
            CURL_CRATES_LATER,
            Program::connect("crates.io", 443)
                .connects_after(5_000)
                .runs_for(6_000),
        );
    let (svc, _) = world.service();
    let binding = home("a1");
    let denied = svc
        .exec(&ctx("op-0", "a1"), &binding, exec(CURL_CRATES))
        .await
        .unwrap();
    assert_eq!(denied.network_denied.len(), 1, "crates.io is not a default");
    let ws = world.workspace(&binding).await;
    let before = active(&world, &ws.id).await;
    let waiting = {
        let (svc, context, binding) = (svc.clone(), ctx("op-1", "a1"), binding.clone());
        tokio::spawn(async move { svc.exec(&context, &binding, exec(CURL_CRATES_LATER)).await })
    };
    running(&world, "op-1").await;

    let granted = svc
        .grant_preset(&ws.id, NetworkPreset::Cargo)
        .await
        .unwrap();

    assert_eq!(granted.preset, NetworkPreset::Cargo);
    let after = active(&world, &ws.id).await;
    let added: BTreeSet<String> = after.difference(&before).cloned().collect();
    let expected: BTreeSet<String> = [
        "crates.io:443",
        "index.crates.io:443",
        "static.crates.io:443",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(added, expected);
    assert!(before.is_subset(&after), "a preset revokes nothing");
    assert_eq!(
        granted
            .grants
            .iter()
            .map(|grant| (
                grant.target.to_string(),
                grant.source,
                grant.workspace_id.clone()
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                "crates.io:443".to_owned(),
                GrantSource::Owner,
                ws.id.clone()
            ),
            (
                "index.crates.io:443".to_owned(),
                GrantSource::Owner,
                ws.id.clone()
            ),
            (
                "static.crates.io:443".to_owned(),
                GrantSource::Owner,
                ws.id.clone()
            ),
        ]
    );

    let allowed = waiting.await.unwrap().unwrap();
    assert_eq!(settled(&allowed), SUCCEEDED);
    assert!(allowed.network_denied.is_empty());
    // Exact names only: no address and no other host comes with a preset.
    let address = svc
        .exec(&ctx("op-2", "a1"), &binding, exec(CURL_ADDRESS))
        .await
        .unwrap();
    assert_eq!(address.network_denied.len(), 1);
    let other = svc
        .exec(&ctx("op-3", "a1"), &binding, exec(CURL))
        .await
        .unwrap();
    assert_eq!(other.network_denied.len(), 1);
}

/// Granting a preset again returns the same grants and adds nothing; a
/// preset whose hosts are already default grants returns those grants.
#[tokio::test]
async fn granting_a_preset_again_changes_nothing() {
    let world = World::new();
    let (svc, _) = world.service();
    let binding = home("a1");
    svc.exec(&ctx("op-0", "a1"), &binding, exec(TRUE))
        .await
        .unwrap();
    let ws = world.workspace(&binding).await;

    let first = svc
        .grant_preset(&ws.id, NetworkPreset::Github)
        .await
        .unwrap();
    let count = world.repo.list_active_grants(&ws.id).await.unwrap().len();
    let again = svc
        .grant_preset(&ws.id, NetworkPreset::Github)
        .await
        .unwrap();
    assert_eq!(again, first);
    assert_eq!(
        world.repo.list_active_grants(&ws.id).await.unwrap().len(),
        count
    );
    assert_eq!(first.grants.len(), 5);

    let pip = svc.grant_preset(&ws.id, NetworkPreset::Pip).await.unwrap();
    assert_eq!(
        pip.grants
            .iter()
            .map(|grant| (grant.target.to_string(), grant.source))
            .collect::<Vec<_>>(),
        vec![
            ("pypi.org:443".to_owned(), GrantSource::Default),
            (
                "files.pythonhosted.org:443".to_owned(),
                GrantSource::Default
            ),
        ]
    );
    assert_eq!(
        world.repo.list_active_grants(&ws.id).await.unwrap().len(),
        count
    );
}

/// A preset leaves an earlier rejection of a host outside it standing: the
/// host stays denied and its request stays rejected (nobody is asked).
#[tokio::test]
async fn a_preset_leaves_other_rejections_standing() {
    let world = World::new();
    let (svc, _) = world.service();
    let binding = home("a1");
    svc.exec(&ctx("op-1", "a1"), &binding, exec(CURL))
        .await
        .unwrap();
    let ws = world.workspace(&binding).await;
    let request = svc.pending_requests(&ws.id).await.unwrap().remove(0);
    let rejected = svc
        .decide_request(&ws.id, &request.id, NetworkDecision::Reject)
        .await
        .unwrap();
    assert_eq!(rejected.request.state, RequestState::Rejected);

    for preset in NetworkPreset::ALL {
        svc.grant_preset(&ws.id, preset).await.unwrap();
    }

    let again = svc
        .exec(&ctx("op-2", "a1"), &binding, exec(CURL))
        .await
        .unwrap();
    assert_eq!(again.network_denied.len(), 1);
    assert!(svc.pending_requests(&ws.id).await.unwrap().is_empty());
    assert!(
        !active(&world, &ws.id)
            .await
            .iter()
            .any(|target| target.starts_with("example.com")),
    );
}

/// A preset for a workspace the repository does not know is refused, like
/// a single grant, and nothing is stored.
#[tokio::test]
async fn a_preset_for_an_unknown_workspace_is_refused() {
    let world = World::new();
    let (svc, _) = world.service();
    let ws = WorkspaceId::new("ws-missing");
    let refused = svc.grant_preset(&ws, NetworkPreset::Npm).await;
    assert!(
        matches!(
            refused,
            Err(SandboxError::Repository(
                RepositoryError::WorkspaceNotFound(_)
            ))
        ),
        "{refused:?}"
    );
    assert!(world.repo.list_active_grants(&ws).await.unwrap().is_empty());
    assert_eq!(
        svc.network_presets(),
        &[
            NetworkPreset::Pip,
            NetworkPreset::Npm,
            NetworkPreset::Cargo,
            NetworkPreset::Github
        ]
    );
}
