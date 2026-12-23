mod support;

use agentkit_workspaces::{AgentId, ComputerLifetime as Life, SandboxError, WorkspaceKind};
use support::{TRUE, World, ctx, exec};

#[tokio::test]
async fn disposable_cleanup_is_scoped_and_cannot_remove_a_replacement() {
    let world = World::new();
    let (svc, _) = world.service();
    let run = Life::default().bind("tenant:user", "run").unwrap();
    assert_eq!(run.binding().kind, WorkspaceKind::ChatIsolated);
    svc.exec(&ctx("op-1", "a1"), run.binding(), exec(TRUE))
        .await
        .unwrap();
    let original = world.workspace(run.binding()).await;
    run.discard(&svc, &original.id).await.unwrap();
    run.discard(&svc, &original.id).await.unwrap();
    let replacement = svc.resolve(run.binding()).await.unwrap();
    assert_ne!(replacement.id, original.id);
    assert!(matches!(
        run.discard(&svc, &original.id).await,
        Err(SandboxError::NotAttached)
    ));
    assert_eq!(world.workspace(run.binding()).await.id, replacement.id);
}

#[tokio::test]
async fn retained_volumes_refuse_disposal_and_project_requires_membership() {
    let world = World::new();
    let (svc, _) = world.service();
    for mode in [Life::Personal, Life::Project] {
        let computer = mode.bind("tenant:user", "machine").unwrap();
        let ws = svc.resolve(computer.binding()).await.unwrap();
        assert!(computer.discard(&svc, &ws.id).await.is_err());
        assert_eq!(svc.resolve(computer.binding()).await.unwrap().id, ws.id);
        if mode == Life::Project {
            assert!(svc.check_member(&ws, &AgentId::new("other")).await.is_err());
        }
    }
}

#[test]
fn opaque_identifiers_and_modes_cannot_alias() {
    let mut keys = std::collections::HashSet::new();
    for mode in [Life::Disposable, Life::Personal, Life::Project] {
        for (scope, id) in [("a:b", "c"), ("a", "b:c"), ("a", "c")] {
            assert!(keys.insert(mode.bind(scope, id).unwrap().binding().key.clone()));
        }
        assert!(mode.bind("", "a").is_err());
        assert!(mode.bind("a", " \n").is_err());
    }
}
