//! Guest protocol 3 through the adapter: older guests are refused during
//! handshake; a stale compare-and-swap write is an accepted operation; found
//! paths are untrusted; and the launcher's description fills the
//! descriptor, or leaves the weakest boundary, unverified.

mod support;

use std::sync::{Arc, Mutex};

use agentkit_egress::EgressPorts;
use agentkit_sandbox_proto::guest::{GuestError, GuestErrorCode, Reply, Request, SearchStatus};
use agentkit_sandbox_proto::launcher::{Boundary, Description, RecordedItem as WireItem};
use agentkit_testkit::MemoryArchive;
use agentkit_workspaces::{
    ByteSource, FileMode, FindFiles, MachineHandle, OperationId, OperationKind, OperationRequest,
    PathRoot, RecordedItem, RelPath, SandboxBackend, SandboxBoundary, SandboxError, SearchFiles,
    SearchMode, Sha256,
};
use support::guest::{Action, Script, hello, hello_at, reply, starter};
use support::{DIGEST, backend_with, spec};

/// Every request the guest got, by its `type`.
type Seen = Arc<Mutex<Vec<String>>>;

fn kind(request: &Request) -> String {
    match request {
        Request::Hello { .. } => "hello",
        Request::Write(_) => "write",
        Request::Unpack(_) => "unpack",
        Request::Find(_) => "find",
        Request::Search(_) => "search",
        _ => "other",
    }
    .to_owned()
}

fn op(m: &MachineHandle, id: &str, kind: OperationKind) -> OperationRequest {
    OperationRequest {
        id: OperationId::new(id),
        workspace_id: m.workspace_id.clone(),
        generation: m.generation,
        fence_epoch: 1,
        lease_expires_at: i64::MAX,
        args_sha256: Sha256::of(id.as_bytes()),
        kind,
    }
}

fn cas_write(expected: Option<Sha256>) -> OperationKind {
    OperationKind::WriteFile {
        root: PathRoot::Workspace,
        path: RelPath::parse("a.txt").unwrap(),
        sha256: Sha256::of(b"new"),
        bytes: ByteSource::Inline(b"new".to_vec()),
        mode: FileMode::REGULAR,
        expected_sha256: expected,
    }
}

fn unpack() -> OperationKind {
    let archive = vec![0; 1024];
    OperationKind::Unpack {
        root: PathRoot::Workspace,
        path: RelPath::parse("tree").unwrap(),
        sha256: Sha256::of(&archive),
        size: archive.len() as u64,
        source: MemoryArchive::source(archive),
    }
}

fn find() -> FindFiles {
    FindFiles {
        root: PathRoot::Workspace,
        path: RelPath::parse("src").unwrap(),
        pattern: "*.rs".to_owned(),
        max_results: 10,
    }
}

fn search() -> SearchFiles {
    SearchFiles {
        root: PathRoot::Workspace,
        path: RelPath::root(),
        pattern: "fn".to_owned(),
        glob: None,
        file_type: None,
        mode: SearchMode::FilesWithMatches,
        case_insensitive: false,
        before_context: 0,
        after_context: 0,
        multiline: false,
        line_numbers: false,
        offset: 0,
        head_limit: None,
        max_bytes: 1024,
    }
}

/// A guest speaking `protocol` that records each request and answers
/// it with `rest`.
fn guest(
    protocol: u32,
    seen: Seen,
    rest: impl Fn(u64, &Request) -> Action + Send + Sync + 'static,
) -> Script {
    Arc::new(move |id, peer, request| {
        seen.lock().unwrap().push(kind(request));
        match request {
            Request::Hello { .. } if protocol == 3 => hello(id, peer, DIGEST),
            Request::Hello { .. } => hello_at(id, peer, DIGEST, protocol),
            other => rest(id, other),
        }
    })
}

#[tokio::test]
async fn a_pre_protocol_three_guest_is_refused_during_handshake() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Seen::default();
    let script = guest(2, seen.clone(), |id, _| {
        Action::Send(vec![reply(id, Reply::Conflict)])
    });
    let (_launcher, backend) =
        backend_with(dir.path(), starter(script), |_| {}, EgressPorts::system());
    assert!(backend.ensure_machine(&spec("ws-1", 1)).await.is_err());
    assert_eq!(*seen.lock().unwrap(), vec!["hello".to_owned()]);
}

#[tokio::test]
async fn v3_search_and_fenced_unpack_reach_the_guest() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Seen::default();
    let script = guest(3, seen.clone(), |id, request| match request {
        Request::Search(_) => Action::Send(support::guest::reply_with(
            id,
            Reply::Searched(agentkit_sandbox_proto::guest::SearchData {
                status: SearchStatus::NoMatch,
                len: 0,
                truncated: false,
            }),
            &[],
        )),
        Request::Unpack(tree) if tree.fence_epoch == 1 && tree.permit > 0 => {
            Action::Send(vec![reply(id, Reply::Conflict)])
        }
        _ => Action::Close,
    });
    let (_launcher, backend) =
        backend_with(dir.path(), starter(script), |_| {}, EgressPorts::system());
    let m = backend.ensure_machine(&spec("ws-1", 1)).await.unwrap();
    assert!(
        backend
            .search(&m, &search())
            .await
            .unwrap()
            .output
            .is_empty()
    );
    let tree = op(&m, "op-tree", unpack());
    assert_eq!(
        backend.dispatch(&m, &tree).await,
        Err(SandboxError::OperationConflict(tree.id))
    );
    assert_eq!(*seen.lock().unwrap(), ["hello", "search", "unpack"]);
}

#[tokio::test]
async fn a_stale_compare_and_swap_write_is_an_accepted_operation() {
    let dir = tempfile::tempdir().unwrap();
    let script = guest(3, Seen::default(), |id, request| {
        let code = match request {
            Request::Write(write) if write.expected_sha256.is_some() => GuestErrorCode::Stale,
            _ => GuestErrorCode::Internal,
        };
        Action::Send(vec![reply(
            id,
            Reply::Error(GuestError {
                code,
                message: "scripted".to_owned(),
            }),
        )])
    });
    let (_launcher, backend) =
        backend_with(dir.path(), starter(script), |_| {}, EgressPorts::system());
    let m = backend.ensure_machine(&spec("ws-1", 1)).await.unwrap();
    assert_eq!(backend.guest_protocol(&m).await, Ok(3));
    let cas = op(&m, "op-cas", cas_write(Some(Sha256::of(b"old"))));
    let ack = backend.dispatch(&m, &cas).await.unwrap();
    assert!(!ack.existing);
    // `stale` answers only a compare-and-swap write: elsewhere it is a
    // failed dispatch like any other refusal.
    let plain = op(&m, "op-plain", cas_write(None));
    assert!(backend.dispatch(&m, &plain).await.is_err());
}

#[tokio::test]
async fn found_paths_outside_the_directory_make_the_machine_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    let script = guest(3, Seen::default(), |id, request| match request {
        Request::Find(find) if find.pattern == "*.rs" => Action::Send(vec![reply(
            id,
            Reply::Found {
                status: SearchStatus::Matched,
                paths: vec!["src/main.rs".to_owned()],
                truncated: false,
            },
        )]),
        Request::Find(_) => Action::Send(vec![reply(
            id,
            Reply::Found {
                status: SearchStatus::Matched,
                paths: vec!["etc/passwd".to_owned()],
                truncated: false,
            },
        )]),
        _ => Action::Close,
    });
    let (_launcher, backend) =
        backend_with(dir.path(), starter(script), |_| {}, EgressPorts::system());
    let m = backend.ensure_machine(&spec("ws-1", 1)).await.unwrap();
    let found = backend.find(&m, &find()).await.unwrap();
    assert_eq!(found.paths, vec![RelPath::parse("src/main.rs").unwrap()]);
    let outside = FindFiles {
        pattern: "*".to_owned(),
        ..find()
    };
    let outcome = backend.find(&m, &outside).await;
    assert!(
        matches!(outcome, Err(SandboxError::Unavailable { .. })),
        "{outcome:?}"
    );
    let again = backend.find(&m, &find()).await;
    assert!(
        matches!(again, Err(SandboxError::Unavailable { .. })),
        "{again:?}"
    );
}

#[tokio::test]
async fn the_launcher_description_fills_the_descriptor_once_checked() {
    let dir = tempfile::tempdir().unwrap();
    let script = guest(3, Seen::default(), |_, _| Action::Close);
    let pinned = |config: &mut agentkit_sandbox_container::ContainerBackendConfig| {
        config.image_digest = Some(DIGEST.to_owned());
    };
    let (launcher, backend) =
        backend_with(dir.path(), starter(script), pinned, EgressPorts::system());

    // Before a probe, and after one against a launcher that predates
    // `describe`: the weakest boundary, unverified.
    let fallback = backend.describe();
    assert_eq!(fallback.boundary, SandboxBoundary::SharedKernel);
    assert!(!fallback.boundary_verified);
    let old = backend.probe().await.unwrap();
    assert_eq!(old.descriptor, fallback);
    assert_eq!(old.runtime, None);

    let mut description = Description {
        boundary: Boundary::UserSpaceKernel,
        runtime: "runsc".to_owned(),
        runtime_version: "20261101".to_owned(),
        image_digest: "sha256:elsewhere".to_owned(),
        unmet: vec![WireItem::R4],
    };
    launcher.describe_as(description.clone());
    let refused = backend.probe().await;
    assert!(
        matches!(&refused, Err(SandboxError::Unavailable { reason }) if reason.contains("sha256:elsewhere")),
        "{refused:?}"
    );
    assert_eq!(
        backend.describe(),
        fallback,
        "a refused answer leaves the fallback"
    );

    description.image_digest = DIGEST.to_owned();
    launcher.describe_as(description.clone());
    let probe = backend.probe().await.unwrap();
    assert_eq!(probe.runtime.as_deref(), Some("runsc"));
    assert_eq!(probe.runtime_version.as_deref(), Some("20261101"));
    let described = probe.descriptor;
    assert_eq!(described.boundary, SandboxBoundary::UserSpaceKernel);
    assert!(described.boundary_verified);
    assert_eq!(described.unmet, vec![RecordedItem::R4]);
    assert_eq!(backend.describe(), described);

    // A later refused answer drops the recorded boundary: `describe` must
    // not keep reporting a verified boundary the launcher no longer
    // stands behind.
    description.image_digest = "sha256:elsewhere".to_owned();
    launcher.describe_as(description);
    assert!(backend.probe().await.is_err());
    assert_eq!(
        backend.describe(),
        fallback,
        "a failed probe falls back to the weakest boundary, unverified"
    );
}

#[tokio::test]
async fn an_unreachable_launcher_fails_the_probe() {
    let dir = tempfile::tempdir().unwrap();
    let launcher = support::launcher::FakeLauncher::start(
        dir.path(),
        DIGEST,
        support::guest::silent_starter(),
        None,
    );
    let mut config = support::config(&launcher);
    config.launcher_socket = dir.path().join("nobody.sock");
    let backend =
        agentkit_sandbox_container::ContainerBackend::new(config, EgressPorts::system()).unwrap();
    assert!(matches!(
        backend.probe().await,
        Err(SandboxError::Unavailable { .. })
    ));
}
