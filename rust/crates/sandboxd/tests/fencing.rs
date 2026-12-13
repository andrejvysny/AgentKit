mod support;

use std::time::{Duration, Instant};

use agentkit_sandbox_proto::encode_data;
use agentkit_sandbox_proto::guest::{
    GuestErrorCode, OperationState, PERMIT_TTL_MS, PathRoot, Reply, Request,
};
use agentkit_sandboxd::ProcessMode;
use support::{FENCE_EPOCH, Guest, assert_new, exec_request, start, start_unfenced, write_request};

const ENV: &str = "PATH=/usr/bin:/bin\n";

fn assert_stale(reply: Reply, current: u64) {
    assert!(
        matches!(&reply, Reply::Error(error) if error.code == (GuestErrorCode::StaleEpoch { current })),
        "{reply:?}"
    );
}

#[tokio::test]
async fn fence_installs_a_positive_exact_epoch_and_never_moves_back() {
    let guest = Guest::new(ENV);
    let mut host = start_unfenced(&guest, ProcessMode::Embedded).await;
    for request in [
        Request::Fence { fence_epoch: 0 },
        Request::Permit { fence_epoch: 0 },
        Request::Permit { fence_epoch: 1 },
        Request::Exec(exec_request("unfenced", "touch marker")),
    ] {
        assert_stale(host.request(request).await, 0);
    }

    host.fence(2).await;
    let permit = host.permit(2).await;
    host.fence(2).await;
    for request in [
        Request::Fence { fence_epoch: 0 },
        Request::Fence { fence_epoch: 1 },
        Request::Permit { fence_epoch: 1 },
        Request::Permit { fence_epoch: 3 },
    ] {
        assert_stale(host.request(request).await, 2);
    }

    let mut request = exec_request("old", "touch marker");
    request.fence_epoch = 2;
    request.permit = permit;
    host.fence(3).await;
    assert_stale(host.request(Request::Exec(request.clone())).await, 3);
    request.fence_epoch = 3;
    assert_stale(host.request(Request::Exec(request)).await, 3);
    assert_eq!(host.status("old").await, Reply::Unknown);
    assert!(!guest.workspace.join("marker").exists());
    assert!(!guest.workspace.join(".sandbox").exists());
}

#[tokio::test]
async fn a_permit_cannot_dispatch_twice_but_a_recorded_operation_can_be_observed() {
    let guest = Guest::new(ENV);
    let mut host = start(&guest).await;
    let mut request = exec_request("first", "printf once >> marker");
    request.permit = host.permit(FENCE_EPOCH).await;
    assert_new(&host.request(Request::Exec(request.clone())).await);
    assert_eq!(
        host.finish("first").await.state,
        OperationState::Succeeded { exit: 0 }
    );
    let mut second = request.clone();
    second.op = "second".into();
    assert_stale(host.request(Request::Exec(second)).await, FENCE_EPOCH);

    host.fence(FENCE_EPOCH + 1).await;
    assert_eq!(
        host.request(Request::Exec(request.clone())).await,
        Reply::Accepted {
            state: OperationState::Succeeded { exit: 0 },
            existing: true,
        }
    );
    assert_eq!(host.status("second").await, Reply::Unknown);
    assert_eq!(
        std::fs::read(guest.workspace.join("marker")).unwrap(),
        b"once"
    );
}

#[tokio::test]
async fn a_delayed_exec_and_write_with_expired_permits_leave_no_record_or_effect() {
    let guest = Guest::new(ENV);
    let mut host = start(&guest).await;
    let mut exec = exec_request("late-exec", "touch marker");
    exec.cwd = "late-cwd".into();
    exec.permit = host.permit(FENCE_EPOCH).await;
    let mut write = write_request(
        "late-write",
        PathRoot::Workspace,
        "late-dir/file",
        b"x",
        b"x",
    );
    write.permit = host.permit(FENCE_EPOCH).await;

    tokio::time::sleep(Duration::from_millis(PERMIT_TTL_MS + 50)).await;

    assert_stale(host.request(Request::Exec(exec)).await, FENCE_EPOCH);
    let id = host.send(Request::Write(write)).await;
    host.send_data(id, b"x").await;
    assert_stale(host.reply_to(id).await, FENCE_EPOCH);
    assert_eq!(host.status("late-exec").await, Reply::Unknown);
    assert_eq!(host.status("late-write").await, Reply::Unknown);
    assert_eq!(std::fs::read_dir(&guest.workspace).unwrap().count(), 0);
}

#[tokio::test]
async fn an_overtaken_write_drains_its_stream_and_keeps_operation_evidence() {
    pending_write_does_not_publish(true).await;
}

#[tokio::test]
async fn a_write_whose_permit_expires_after_preparation_does_not_publish() {
    pending_write_does_not_publish(false).await;
}

async fn pending_write_does_not_publish(advance: bool) {
    let guest = Guest::new(ENV);
    std::fs::write(guest.workspace.join("target"), b"original").unwrap();
    let mut host = start(&guest).await;
    let bytes = b"replacement";
    let mut write = write_request("pending", PathRoot::Workspace, "target", bytes, bytes);
    write.permit = host.permit(FENCE_EPOCH).await;
    let id = host.send(Request::Write(write.clone())).await;
    host.send_frame(&encode_data(id, 0, bytes).unwrap()).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let prepared = std::fs::read_dir(&guest.workspace).unwrap().any(|entry| {
            let entry = entry.unwrap();
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".sandboxd-")
                && entry.metadata().unwrap().len() == bytes.len() as u64
        });
        if prepared {
            break;
        }
        assert!(Instant::now() < deadline, "the write was not prepared");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    if advance {
        host.fence(FENCE_EPOCH + 1).await;
    } else {
        tokio::time::sleep(Duration::from_millis(PERMIT_TTL_MS + 50)).await;
    }
    host.send_frame(&encode_data(id, 1, b"").unwrap()).await;
    assert_new(&host.reply_to(id).await);

    let failed = OperationState::Failed {
        exit: Some(1),
        signal: None,
    };
    assert_eq!(host.status("pending").await, Reply::State { state: failed });
    let id = host.send(Request::Write(write)).await;
    host.send_data(id, bytes).await;
    assert_eq!(
        host.reply_to(id).await,
        Reply::Accepted {
            state: failed,
            existing: true
        }
    );
    assert_eq!(
        std::fs::read(guest.workspace.join("target")).unwrap(),
        b"original"
    );
    assert_eq!(std::fs::read_dir(&guest.workspace).unwrap().count(), 1);
}
