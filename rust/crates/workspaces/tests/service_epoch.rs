//! An order of events the pre-dispatch renewal alone cannot protect.
mod support;

use std::sync::atomic::Ordering::SeqCst;

use agentkit_workspaces::{
    OperationId, OperationPhase, OperationState, SandboxError, WorkspaceRepository,
};
use support::hooks::Hooked;
use support::{MARK, TRUE, World, ctx, exec, home, settled};

#[tokio::test]
async fn a_failed_activation_never_hands_out_a_lease() {
    let world = World::new();
    let hooks = Hooked::new(world.backend.clone());
    let service = world.service_with(hooks.clone());
    hooks.refuse_fence.store(true, SeqCst);
    let binding = home("a");
    let result = service.exec(&ctx("old", "a"), &binding, exec(MARK)).await;
    assert!(matches!(result, Err(SandboxError::Unavailable { .. })));
    let ws = world.workspace(&binding).await;
    assert_eq!(world.fake.machines_started(), 0);
    assert!(world.repo.list_leases().await.unwrap().is_empty());
    assert_eq!(world.repo.last_fencing(&ws.id).await.unwrap(), 1);
    service
        .exec(&ctx("new", "a"), &binding, exec(TRUE))
        .await
        .unwrap();
    assert_eq!(hooks.epoch.load(SeqCst), 2);
    assert_eq!(world.fake.volume_file(&ws.id, "mark.txt"), None);
}

#[tokio::test]
async fn a_fence_ack_after_expiry_cannot_activate_the_old_grant() {
    let world = World::new();
    let hooks = Hooked::new(world.backend.clone());
    let (a, pause) = world.service_paused(hooks.clone());
    pause.freeze();
    hooks.gate_fence.store(true, SeqCst);
    let call = tokio::spawn(async move { a.exec(&ctx("a", "a"), &home("a"), exec(MARK)).await });
    hooks.entered.notified().await;
    world.clock.advance(world.config.lease_ttl_ms);
    hooks.release.notify_one();
    assert!(matches!(
        call.await.unwrap(),
        Err(SandboxError::Repository(
            agentkit_workspaces::RepositoryError::LeaseLost { .. }
        ))
    ));
    assert_eq!(world.fake.dispatch_calls_total(), 0);
    assert_eq!(world.fake.machines_started(), 0);
}

#[tokio::test]
async fn a_delayed_original_sender_records_a_definitive_refusal_without_replay() {
    for successor in ["none", "recovery", "writer"] {
        let world = World::new();
        let hooks = Hooked::new(world.backend.clone());
        let (a, pause) = world.service_paused(hooks.clone());
        pause.freeze();
        hooks.gate_dispatch.store(true, SeqCst);
        let call =
            tokio::spawn(async move { a.exec(&ctx("a", "a"), &home("a"), exec(MARK)).await });
        hooks.entered.notified().await;
        let binding = home("a");
        let ws = world.workspace(&binding).await;
        let id = OperationId::new("a");
        assert_eq!(
            world.repo.operation(&id).await.unwrap().unwrap().phase,
            OperationPhase::Dispatching
        );
        world.clock.advance(world.config.lease_ttl_ms + 1);
        let b = world.service_with(hooks.clone());
        if successor == "recovery" {
            b.recover_all().await.unwrap();
            assert!(hooks.epoch.load(SeqCst) > 1);
            assert_eq!(world.fake.dispatch_calls_total(), 0);
        } else if successor == "writer" {
            let done = b.exec(&ctx("b", "a"), &binding, exec(TRUE)).await.unwrap();
            assert_eq!(settled(&done), support::SUCCEEDED);
            assert!(hooks.epoch.load(SeqCst) > 1);
        }
        hooks.release.notify_one();
        let refused = call.await.unwrap().unwrap();
        assert_eq!(
            settled(&refused),
            OperationState::NotDispatched,
            "{successor}"
        );
        assert!(refused.log_path.is_none());
        assert_eq!(
            world.repo.operation(&id).await.unwrap().unwrap().phase,
            OperationPhase::Terminal(OperationState::NotDispatched)
        );
        let replay = b.exec(&ctx("a", "a"), &binding, exec(MARK)).await.unwrap();
        assert!(replay.replayed);
        assert!(replay.log_path.is_none());
        assert_eq!(settled(&replay), OperationState::NotDispatched);
        assert_eq!(world.fake.dispatch_calls(&id), 1);
        assert_eq!(world.fake.volume_file(&ws.id, "mark.txt"), None);
    }
}

#[tokio::test]
async fn a_delayed_sender_cannot_reconcile_over_an_idle_successors_live_lease() {
    let world = World::new();
    let sender = Hooked::new(world.backend.clone());
    let owner = Hooked::new(world.backend.clone());
    let (a, a_clock) = world.service_paused(sender.clone());
    let (b, b_clock) = world.service_paused(owner.clone());
    a_clock.freeze();
    b_clock.freeze();
    sender.gate_dispatch.store(true, SeqCst);
    let call = tokio::spawn(async move { a.exec(&ctx("a", "a"), &home("a"), exec(MARK)).await });
    sender.entered.notified().await;
    let ws = world.workspace(&home("a")).await;
    world.clock.advance(world.config.lease_ttl_ms);
    // Pause B after its backend fence, before it observes or stops A's machine.
    owner.gate_fence.store(true, SeqCst);
    let recovery = tokio::spawn(async move { b.recover_all().await });
    owner.entered.notified().await;
    assert_eq!(owner.epoch.load(SeqCst), 2);
    sender.release.notify_one();
    let id = OperationId::new("a");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while world.fake.dispatch_calls(&id) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("A must reach the backend even while B is paused");
    assert_eq!(world.fake.volume_file(&ws.id, "mark.txt"), None);
    assert_eq!(
        world.repo.operation(&id).await.unwrap().unwrap().phase,
        OperationPhase::Dispatching
    );
    assert!(!call.is_finished());
    owner.release.notify_one();
    b_clock.thaw();
    recovery.await.unwrap().unwrap();
    a_clock.thaw();
    assert_eq!(
        settled(&call.await.unwrap().unwrap()),
        OperationState::NotDispatched
    );
    assert_eq!(world.fake.dispatch_calls_total(), 1);
    assert_eq!(world.fake.volume_file(&ws.id, "mark.txt"), None);
}
