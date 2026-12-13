//! Images (WP-5.3) and the orphan report and cap under load (WP-5.2): a
//! workspace keeps its image across stops and app updates until the owner
//! updates it; an update empties `/home/agent` and keeps `/workspace`; a
//! rollback returns to the previous image while the backend still boots it.

mod support;

use agentkit_workspaces::{
    FileMode, FileRef, Generation, ImageChange, MachineSpec, NetworkPolicy, OrphanReason, PathRoot,
    SandboxBackend, SandboxError, ServiceConfig, WorkspaceId, WriteRequest,
};
use support::{IMAGE, TRUE, World, ctx, exec, home, rel};

const NEW: &str = "sha256:image-2";

fn write(root: PathRoot, path: &str, bytes: &[u8]) -> WriteRequest {
    WriteRequest {
        file: FileRef {
            root,
            path: rel(path),
        },
        bytes: bytes.to_vec(),
        mode: FileMode::REGULAR,
    }
}

/// A world whose workspace `home("a1")` was created and used on `IMAGE`,
/// with a file in `/workspace` and one in `/home/agent`.
async fn used_on_the_old_image() -> World {
    let world = World::new();
    let (svc, _) = world.service();
    let binding = home("a1");
    let kept = write(PathRoot::Workspace, "notes.md", b"kept");
    svc.write_file(&ctx("op-1", "a1"), &binding, kept)
        .await
        .unwrap();
    let tool = write(PathRoot::Home, ".local/bin/tool", b"tool");
    svc.write_file(&ctx("op-2", "a1"), &binding, tool)
        .await
        .unwrap();
    world
}

/// The app now ships `NEW`; the old image is retained when `retain`.
fn updated(world: &mut World, retain: bool) {
    world.config = ServiceConfig {
        retained_images: if retain { vec![IMAGE.into()] } else { vec![] },
        ..ServiceConfig::new(NEW)
    };
}

/// A stop, a restart on a new app version and the next use all keep the
/// workspace's own image while the backend still boots it.
#[tokio::test]
async fn a_workspace_keeps_its_image_across_stops_and_app_updates() {
    let mut world = used_on_the_old_image().await;
    updated(&mut world, true);
    let (svc, _) = world.service();
    let ws = world.workspace(&home("a1")).await;
    svc.stop(&ws.id).await.unwrap();
    svc.exec(&ctx("op-3", "a1"), &home("a1"), exec(TRUE))
        .await
        .unwrap();
    let after = world.workspace(&home("a1")).await;
    assert_eq!(after.image_digest, IMAGE);
    assert_eq!(after.previous_image_digest, None);
    assert_eq!(world.fake.image_of(&ws.id).as_deref(), Some(IMAGE));
    let fresh = svc
        .exec(&ctx("op-4", "a2"), &home("a2"), exec(TRUE))
        .await
        .unwrap();
    assert_eq!(fresh.image_digest, NEW, "a new workspace starts on NEW");
}

/// Without the old image on the backend, the workspace answers
/// `sandbox_image_unavailable` and starts nothing until it is updated.
/// The update empties the home, keeps the workspace files, and the next
/// machine starts from the new image.
#[tokio::test]
async fn an_update_resets_home_keeps_files_and_moves_to_the_new_image() {
    let mut world = used_on_the_old_image().await;
    updated(&mut world, false);
    let (svc, _) = world.service();
    let ws = world.workspace(&home("a1")).await;
    let started = world.fake.machines_started();
    let refused = svc.exec(&ctx("op-3", "a1"), &home("a1"), exec(TRUE)).await;
    assert_eq!(refused.unwrap_err().code(), "sandbox_image_unavailable");
    assert_eq!(world.fake.machines_started(), started);
    let change = svc.update_image(&ws.id).await.unwrap();
    let ImageChange::Changed {
        from,
        to,
        generation,
    } = change
    else {
        panic!("{change:?}");
    };
    assert_eq!((from.as_str(), to.as_str()), (IMAGE, NEW));
    assert!(generation > ws.generation);
    assert_eq!(world.fake.home_resets(&ws.id), 1);
    assert_eq!(world.fake.home_file(&ws.id, ".local/bin/tool"), None);
    assert_eq!(
        world.fake.volume_file(&ws.id, "notes.md").as_deref(),
        Some(&b"kept"[..])
    );
    svc.exec(&ctx("op-4", "a1"), &home("a1"), exec(TRUE))
        .await
        .unwrap();
    assert_eq!(world.fake.image_of(&ws.id).as_deref(), Some(NEW));
    let record = world.workspace(&home("a1")).await;
    assert_eq!(record.previous_image_digest.as_deref(), Some(IMAGE));
    assert_eq!(
        svc.update_image(&ws.id).await.unwrap(),
        ImageChange::Unchanged {
            image_digest: NEW.into()
        }
    );
    assert_eq!(
        world.fake.home_resets(&ws.id),
        1,
        "unchanged resets nothing"
    );
    assert_eq!(world.generations_proven().await, Vec::<String>::new());
}

/// A rollback goes back to the previous image only while the backend
/// still boots it, and resets the home again.
#[tokio::test]
async fn a_rollback_needs_the_previous_image_on_the_backend() {
    let mut world = used_on_the_old_image().await;
    updated(&mut world, true);
    let (svc, _) = world.service();
    let ws = world.workspace(&home("a1")).await;
    let none = svc.rollback_image(&ws.id).await;
    assert!(
        matches!(none, Err(SandboxError::NotFound { .. })),
        "{none:?}"
    );
    svc.update_image(&ws.id).await.unwrap();
    let back = svc.rollback_image(&ws.id).await.unwrap();
    assert!(
        matches!(&back, ImageChange::Changed { to, .. } if to == IMAGE),
        "{back:?}"
    );
    assert_eq!(world.fake.home_resets(&ws.id), 2);
    svc.exec(&ctx("op-3", "a1"), &home("a1"), exec(TRUE))
        .await
        .unwrap();
    assert_eq!(world.fake.image_of(&ws.id).as_deref(), Some(IMAGE));
    updated(&mut world, false);
    let (later, _) = world.service();
    later.update_image(&ws.id).await.unwrap();
    world.config.retained_images.clear();
    world.config.image_digest = "sha256:image-3".into();
    let (third, _) = world.service();
    let gone = third.rollback_image(&ws.id).await;
    assert_eq!(gone.unwrap_err().code(), "sandbox_image_unavailable");
}

/// An update while a machine runs proves it stopped first; the machine of
/// the old generation never runs again.
#[tokio::test]
async fn an_update_stops_the_running_machine_first() {
    let mut world = used_on_the_old_image().await;
    let ws = world.workspace(&home("a1")).await;
    assert_eq!(
        world.fake.live_machines(),
        vec![(ws.id.clone(), ws.generation)]
    );
    updated(&mut world, true);
    let (svc, _) = world.service();
    svc.update_image(&ws.id).await.unwrap();
    assert!(world.fake.live_machines().is_empty());
    let after = world.workspace(&home("a1")).await;
    assert_eq!(after.generation, Generation(ws.generation.0 + 1));
    assert!(
        world.backend.violations().is_empty(),
        "{:?}",
        world.backend.violations()
    );
}

/// A fenced workspace is not updated: recover comes first.
#[tokio::test]
async fn a_fenced_workspace_is_not_updated() {
    let mut world = used_on_the_old_image().await;
    let ws = world.workspace(&home("a1")).await;
    world.fake.refuse_stop(true);
    updated(&mut world, true);
    let (svc, _) = world.service();
    let refused = svc.update_image(&ws.id).await;
    assert_eq!(refused.unwrap_err().code(), "sandbox_fenced");
    let again = svc.update_image(&ws.id).await;
    assert_eq!(again.unwrap_err().code(), "sandbox_fenced");
    assert_eq!(world.workspace(&home("a1")).await.image_digest, IMAGE);
}

/// The orphan report names machines and storage with no record or a
/// deleted one, and deletes nothing.
#[tokio::test]
async fn orphans_are_reported_and_left_alone() {
    let world = World::new();
    let (svc, _) = world.service();
    svc.exec(&ctx("op-1", "a1"), &home("a1"), exec(TRUE))
        .await
        .unwrap();
    let ghost = WorkspaceId::new("ws-ghost");
    world.fake.serve_generation(&ghost, Generation(4));
    let gone = world.workspace(&home("a1")).await;
    svc.delete(&gone.id).await.unwrap();
    let spec = MachineSpec {
        fence_epoch: 9,
        workspace_id: gone.id.clone(),
        generation: Generation(9),
        image_digest: IMAGE.into(),
        limits: world.config.limits,
        network: NetworkPolicy::default(),
    };
    world.backend.ensure_machine(&spec).await.unwrap();
    let orphans = svc.orphans().await.unwrap();
    let found: Vec<_> = orphans
        .iter()
        .map(|orphan| {
            (
                orphan.resource.workspace_id.as_str(),
                orphan.reason,
                orphan.resource.running,
            )
        })
        .collect();
    assert_eq!(
        found,
        vec![
            (gone.id.as_str(), OrphanReason::Deleted, Some(Generation(9))),
            ("ws-ghost", OrphanReason::NoRecord, None),
        ]
    );
    assert_eq!(svc.orphans().await.unwrap(), orphans, "nothing was deleted");
    assert_eq!(world.fake.live_machines().len(), 1);
}

/// Under load (eight agents using their homes at once, twice, with a cap
/// of two) no more than two machines ever run and every call ends either
/// done or refused as unavailable.
#[tokio::test]
async fn the_machine_cap_holds_under_load() {
    let mut world = World::new();
    world.config.max_active_machines = 2;
    let (svc, _) = world.service();
    let agents: Vec<String> = (0..8).map(|n| format!("a{n}")).collect();
    for round in 0..2 {
        let tasks: Vec<_> = agents
            .iter()
            .map(|agent| {
                let (svc, agent) = (svc.clone(), agent.clone());
                tokio::spawn(async move {
                    let op = format!("op-{round}-{agent}");
                    svc.exec(&ctx(&op, &agent), &home(&agent), exec(TRUE)).await
                })
            })
            .collect();
        for task in tasks {
            if let Err(error) = task.await.unwrap() {
                assert_eq!(error.code(), "sandbox_unavailable", "{error:?}");
            }
            let live = world.fake.live_machines();
            assert!(live.len() <= 2, "{live:?} run under a cap of two");
        }
    }
    assert!(
        world.backend.violations().is_empty(),
        "{:?}",
        world.backend.violations()
    );
}
