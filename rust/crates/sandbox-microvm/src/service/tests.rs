use std::path::Path;

use agentkit_sandbox_proto::launcher::{LauncherErrorCode, Tier};

use super::*;
use crate::config::ImageFile;
use crate::machine::Exited;

/// SHA-256 of the three bytes `abc`.
const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

/// A service over scratch files whose disk release wait is short.
fn service(scratch: &Path) -> Service {
    service_with(scratch, |_| {})
}

fn service_with(scratch: &Path, tune: impl FnOnce(&mut VmLauncherConfig)) -> Service {
    let uid = agentkit_sys::effective_uid().unwrap();
    let image = |name: &str| {
        let path = scratch.join(name);
        std::fs::write(&path, b"abc").unwrap();
        ImageFile {
            path,
            sha256: ABC.to_owned(),
        }
    };
    let mut config = VmLauncherConfig::new(
        scratch.join("data"),
        scratch.join("sockets"),
        scratch.join("helper"),
        image("Image"),
        image("root.ext4"),
    );
    tune(&mut config);
    let images = Images::verify(&config.kernel, &config.root_disk).unwrap();
    let state_dir = scratch.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let state = StateStore::open(&state_dir).unwrap();
    let (workspace_bytes, home_bytes) = (config.workspace_disk_bytes, config.home_disk_bytes);
    let disks = Disks::new(scratch.join("workspaces"), uid, workspace_bytes, home_bytes);
    let lock = std::fs::File::create(scratch.join("socket.lock")).unwrap();
    let mut service = Service::new(Arc::new(config), images, state, disks, lock, uid);
    service.release_wait = Duration::from_millis(200);
    service
}

fn stop(ws: &str) -> Request {
    Request::Stop {
        workspace_id: ws.to_owned(),
        generation: 1,
        grace_ms: 0,
        if_epoch: None,
    }
}

fn ensure(ws: &str, image_digest: &str, fence_epoch: u64) -> Request {
    Request::Ensure {
        workspace_id: ws.to_owned(),
        generation: 1,
        fence_epoch,
        image_digest: image_digest.to_owned(),
        tier: Tier {
            cpus_milli: 2000,
            memory_bytes: 2 << 30,
            pids: 512,
        },
    }
}

fn fence(ws: &str, fence_epoch: u64) -> Request {
    Request::Fence {
        workspace_id: ws.to_owned(),
        fence_epoch,
    }
}

#[tokio::test]
async fn ownership_epoch_survives_destroy_and_restart() {
    let scratch = tempfile::tempdir().unwrap();
    let launcher = service(scratch.path());
    let ws = WorkspaceId::parse("ws").unwrap();
    let digest = launcher.config.image_digest();
    for request in [fence("ws", 0), ensure("ws", &digest, 0), fence("../ws", 1)] {
        assert!(matches!(
            launcher.handle(request).await,
            Reply::Error(error) if error.code == LauncherErrorCode::InvalidRequest
        ));
    }
    assert_eq!(launcher.state.get(&ws).await.fence_epoch, 0);
    assert_eq!(
        launcher.handle(fence("ws", 5)).await,
        Reply::Fenced { current: 5 }
    );
    assert_eq!(
        launcher.handle(fence("ws", 3)).await,
        Reply::Fenced { current: 5 }
    );
    assert_eq!(
        launcher.handle(ensure("ws", &digest, 4)).await,
        Reply::Fenced { current: 5 }
    );
    assert!(!scratch.path().join("workspaces").exists());
    assert!(!scratch.path().join("sockets").exists());

    let log = std::fs::File::create(scratch.path().join("helper.log")).unwrap();
    let machine = Arc::new(Machine::spawn(Path::new("/bin/cat"), log, 1, "token".into()).unwrap());
    launcher.state.record_created(&ws, 1).await.unwrap();
    assert!(launcher.insert(&ws, Arc::clone(&machine)));
    let reply = Reply::Ensured {
        container_id: machine_id(&machine),
        channel_token: "token".into(),
    };
    assert_eq!(launcher.handle(ensure("ws", &digest, 5)).await, reply);
    assert_eq!(launcher.handle(ensure("ws", &digest, 7)).await, reply);
    assert_eq!(
        launcher.handle(ensure("ws", &digest, 5)).await,
        Reply::Fenced { current: 7 }
    );
    assert!(matches!(
        launcher.handle(stop("ws")).await,
        Reply::Stopped { proven: true, .. }
    ));
    assert_eq!(
        launcher
            .handle(Request::Destroy {
                workspace_id: "ws".into()
            })
            .await,
        Reply::Done
    );

    drop(launcher);
    let reopened = service(scratch.path());
    assert_eq!(
        reopened.handle(fence("ws", 6)).await,
        Reply::Fenced { current: 7 }
    );
    assert_eq!(
        reopened.handle(ensure("ws", &digest, 6)).await,
        Reply::Fenced { current: 7 }
    );
    assert!(matches!(
        reopened.handle(ensure("ws", &digest, 7)).await,
        Reply::Error(error) if error.code == (LauncherErrorCode::StaleGeneration { current: 1 })
    ));
    assert_eq!(
        reopened.handle(fence("other", 1)).await,
        Reply::Fenced { current: 1 }
    );
}

#[tokio::test]
async fn held_disks_refuse_a_stop_proof_and_a_start() {
    let scratch = tempfile::tempdir().unwrap();
    let service = service(scratch.path());
    let ws = WorkspaceId::parse("ws").unwrap();
    let files = service.disks.prepare(&ws).unwrap();
    // A VM that outlived its helper, played by this process.
    let held = std::fs::File::open(&files.workspace_disk).unwrap();
    match service.handle(stop("ws")).await {
        Reply::Stopped {
            proven: false,
            reason: Some(reason),
        } => assert!(reason.contains("still open"), "{reason}"),
        other => panic!("expected an unproven stop, got {other:?}"),
    }
    assert_eq!(service.state.get(&ws).await.stopped_through, 0);
    let digest = service.config.image_digest();
    match service.handle(ensure("ws", &digest, 1)).await {
        Reply::Error(error) => {
            assert_eq!(error.code, LauncherErrorCode::RuntimeFailed);
            assert!(error.message.contains("still open"), "{}", error.message);
        }
        other => panic!("expected a refused start, got {other:?}"),
    }
    let record = service.state.get(&ws).await;
    assert_eq!(
        record.created_through, 0,
        "a refused start records no generation"
    );
    drop(held);
    let proven = service.handle(stop("ws")).await;
    assert!(
        matches!(proven, Reply::Stopped { proven: true, .. }),
        "{proven:?}"
    );
}

#[tokio::test]
async fn a_low_disk_refuses_a_start_but_not_the_reset_that_frees_space() {
    let scratch = tempfile::tempdir().unwrap();
    std::fs::create_dir(scratch.path().join("data")).unwrap();
    // No disk has this much free, so every free-space admission fails.
    let launcher = service_with(scratch.path(), |config| {
        config.recovery_reserve_bytes = u64::MAX;
    });
    let ws = WorkspaceId::parse("ws").unwrap();
    let files = launcher.disks.prepare(&ws).unwrap();
    std::fs::write(&files.home_disk, vec![7_u8; 2 << 20]).unwrap();
    let home = std::fs::File::options()
        .write(true)
        .open(&files.home_disk)
        .unwrap();
    home.set_len(launcher.config.home_disk_bytes).unwrap();
    drop(home);
    assert!(launcher.disks.usage(&ws).unwrap().1 >= 2 << 20);

    let digest = launcher.config.image_digest();
    match launcher.handle(ensure("ws", &digest, 1)).await {
        Reply::Error(error) => {
            assert_eq!(error.code, LauncherErrorCode::RuntimeFailed);
            let said = &error.message;
            assert!(said.starts_with("not enough free disk space"), "{said}");
            assert!(said.ends_with("for recovery_reserve_bytes"), "{said}");
        }
        other => panic!("expected a refused start, got {other:?}"),
    }
    let reset = |ws: &str| Request::ResetHome {
        workspace_id: ws.to_owned(),
    };
    assert_eq!(launcher.handle(reset("ws")).await, Reply::Done);
    assert!(launcher.disks.usage(&ws).unwrap().1 < 1 << 20, "freed");
}

#[tokio::test]
async fn a_reset_that_would_make_new_disks_keeps_the_aggregate_limit() {
    let scratch = tempfile::tempdir().unwrap();
    let launcher = service_with(scratch.path(), |config| {
        config.aggregate_disk_bytes = config.workspace_disk_bytes + config.home_disk_bytes;
    });
    let ws = WorkspaceId::parse("ws").unwrap();
    launcher.disks.prepare(&ws).unwrap();
    let reset = |ws: &str| Request::ResetHome {
        workspace_id: ws.to_owned(),
    };
    assert_eq!(launcher.handle(reset("ws")).await, Reply::Done);
    match launcher.handle(reset("other")).await {
        Reply::Error(error) => assert!(
            error.message.starts_with("aggregate_disk_bytes reached"),
            "{}",
            error.message
        ),
        other => panic!("expected a refused reset, got {other:?}"),
    }
}

#[tokio::test]
async fn inspect_reports_an_exited_helper_while_its_disks_are_held() {
    let scratch = tempfile::tempdir().unwrap();
    let launcher = service(scratch.path());
    let ws = WorkspaceId::parse("ws").unwrap();
    let files = launcher.disks.prepare(&ws).unwrap();
    let held = std::fs::File::open(&files.workspace_disk).unwrap();
    let log = std::fs::File::create(scratch.path().join("helper.log")).unwrap();
    let machine = Arc::new(Machine::spawn(Path::new("/bin/cat"), log, 1, "token".into()).unwrap());
    assert!(launcher.insert(&ws, Arc::clone(&machine)));
    machine.stop(Duration::from_secs(5)).await.unwrap();

    let inspect = Request::Inspect {
        workspace_id: ws.as_str().into(),
    };
    assert_eq!(
        launcher.handle(inspect.clone()).await,
        Reply::Inspected {
            running: Some(1),
            stopped_through: None
        }
    );
    drop(held);
    assert_eq!(
        launcher.handle(inspect).await,
        Reply::Inspected {
            running: None,
            stopped_through: None
        }
    );
}

#[tokio::test]
async fn conditional_stop_requires_the_exact_ownership_epoch() {
    let scratch = tempfile::tempdir().unwrap();
    let launcher = service(scratch.path());
    let ws = WorkspaceId::parse("ws").unwrap();
    let stop = |if_epoch| Request::Stop {
        workspace_id: "ws".into(),
        generation: 1,
        grace_ms: 0,
        if_epoch: Some(if_epoch),
    };
    assert_eq!(launcher.handle(stop(1)).await, Reply::Fenced { current: 0 });
    let log = std::fs::File::create(scratch.path().join("helper.log")).unwrap();
    let machine = Arc::new(Machine::spawn(Path::new("/bin/cat"), log, 1, "token".into()).unwrap());
    assert!(launcher.insert(&ws, Arc::clone(&machine)));
    assert_eq!(
        launcher.handle(fence("ws", 2)).await,
        Reply::Fenced { current: 2 }
    );
    assert_eq!(launcher.handle(stop(1)).await, Reply::Fenced { current: 2 });
    assert_eq!(launcher.handle(stop(3)).await, Reply::Fenced { current: 2 });
    assert!(machine.running());
    assert!(matches!(
        launcher.handle(stop(2)).await,
        Reply::Stopped { proven: true, .. }
    ));
    assert!(!machine.running());
}

#[tokio::test]
async fn a_shutdown_refuses_requests_and_holds_no_new_machine() {
    let scratch = tempfile::tempdir().unwrap();
    let service = service(scratch.path());
    let ws = WorkspaceId::parse("ws").unwrap();
    let log = std::fs::File::create(scratch.path().join("helper.log")).unwrap();
    // `cat` speaks no event, but it ends at EOF on stdin like a helper.
    let machine = Arc::new(Machine::spawn(Path::new("/bin/cat"), log, 1, "t".into()).unwrap());
    assert!(service.close_and_held().is_empty());
    assert!(!service.insert(&ws, Arc::clone(&machine)), "refused");
    assert!(service.machine(&ws).is_none());
    let inspect = Request::Inspect {
        workspace_id: "ws".into(),
    };
    match service.handle(inspect).await {
        Reply::Error(error) => {
            assert_eq!(error.code, LauncherErrorCode::RuntimeFailed);
            assert_eq!(error.message, "the launcher is shutting down");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    match machine.stop(Duration::from_secs(5)).await.unwrap() {
        Exited::Status(status) => assert!(status.success(), "{status}"),
        Exited::Unknown => panic!("the waiter reaps its own child"),
    }
}

#[tokio::test]
async fn a_stop_below_a_held_newer_machine_leaves_its_disks_to_it() {
    let scratch = tempfile::tempdir().unwrap();
    let service = service(scratch.path());
    let ws = WorkspaceId::parse("ws").unwrap();
    let files = service.disks.prepare(&ws).unwrap();
    let log = std::fs::File::create(scratch.path().join("helper.log")).unwrap();
    let newer = Arc::new(Machine::spawn(Path::new("/bin/cat"), log, 2, "t".into()).unwrap());
    assert!(service.insert(&ws, Arc::clone(&newer)));
    // The disks belong to the running generation 2.
    let held = std::fs::File::open(&files.workspace_disk).unwrap();
    let reply = service.handle(stop("ws")).await;
    assert!(
        matches!(reply, Reply::Stopped { proven: true, .. }),
        "{reply:?}"
    );
    assert!(newer.running(), "the newer machine is left alone");
    assert_eq!(service.state.get(&ws).await.stopped_through, 1);
    drop(held);
    newer.stop(Duration::from_secs(5)).await.unwrap();
}
