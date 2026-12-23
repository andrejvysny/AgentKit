//! Streams longer than one data frame (1 MiB) through the real supervisor:
//! a write sent while its reply is awaited, a read and command output
//! collected from many frames, and an unpack archive streamed from its
//! source (one that ends short is refused at once, and the channel stays).

mod support;

use std::time::{Duration, Instant};

use agentkit_egress::EgressPorts;
use agentkit_sandbox_proto::tar::TarBuilder;
use agentkit_testkit::MemoryArchive;
use agentkit_workspaces::{
    ByteSource, FileMode, Generation, MachineHandle, OBSERVE_CHUNK_MAX_BYTES, OperationId,
    OperationKind, OperationRequest, OperationState, OutputLimit, PathRoot, ReadFile, RelPath,
    SandboxBackend, SandboxError, Sha256,
};
use support::{DIGEST, backend_with, embedded, spec};

const MIB: usize = 1024 * 1024;

fn request(m: &MachineHandle, id: &str, kind: OperationKind, args: &[u8]) -> OperationRequest {
    OperationRequest {
        id: OperationId::new(id),
        workspace_id: m.workspace_id.clone(),
        generation: m.generation,
        fence_epoch: 1,
        lease_expires_at: i64::MAX,
        args_sha256: Sha256::of(args),
        kind,
    }
}

/// Observe `id` to its receipt; answers the state and all output.
async fn finish(
    backend: &dyn SandboxBackend,
    m: &MachineHandle,
    id: &OperationId,
) -> (OperationState, Vec<u8>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let (mut seq, mut output) = (0, Vec::new());
    loop {
        let seen = backend.observe(m, id, seq).await.unwrap();
        assert!(seen.output.len() as u64 <= OBSERVE_CHUNK_MAX_BYTES);
        seq = seen.next_seq;
        output.extend_from_slice(&seen.output);
        if seen.state.is_terminal() && seen.eof {
            return (seen.state, output);
        }
        assert!(Instant::now() < deadline, "{id} has no receipt in time");
        if seen.output.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_reads_and_output_cross_many_data_frames() {
    let dir = tempfile::tempdir().unwrap();
    let starter = embedded::starter(dir.path().join("data"), DIGEST);
    let (_launcher, backend) = backend_with(dir.path(), starter, |_| {}, EgressPorts::system());
    let m = backend.ensure_machine(&spec("ws-1", 1)).await.unwrap();
    assert_eq!(m.generation, Generation(1));

    let bytes: Vec<u8> = (0..3 * MIB + 17).map(|i| b'a' + (i % 26) as u8).collect();
    let path = RelPath::parse("big/file.txt").unwrap();
    let write = OperationKind::WriteFile {
        root: PathRoot::Workspace,
        path: path.clone(),
        sha256: Sha256::of(&bytes),
        bytes: ByteSource::Inline(bytes.clone()),
        mode: FileMode::REGULAR,
        expected_sha256: None,
    };
    let op = request(&m, "op-write", write, &bytes);
    backend.dispatch(&m, &op).await.unwrap();
    let (state, _) = finish(&backend, &m, &op.id).await;
    assert_eq!(state, OperationState::Succeeded { exit: 0 });

    let read = ReadFile {
        root: PathRoot::Workspace,
        path,
        offset: 0,
        limit_bytes: 10 * MIB as u64,
        max_file_bytes: 10 * MIB as u64,
        raw: false,
    };
    let chunk = backend.read_file(&m, &read).await.unwrap();
    assert!(chunk.eof && !chunk.binary);
    assert_eq!(
        Sha256::of(&chunk.bytes),
        Sha256::of(&bytes),
        "one read, many frames"
    );

    let command = "yes a | head -c 2500000";
    let exec = OperationKind::Exec {
        command: command.to_owned(),
        cwd: RelPath::root(),
        timeout_ms: 60_000,
        output_limit: OutputLimit::LOG,
    };
    let op = request(&m, "op-print", exec, command.as_bytes());
    backend.dispatch(&m, &op).await.unwrap();
    let (state, output) = finish(&backend, &m, &op.id).await;
    assert_eq!(state, OperationState::Succeeded { exit: 0 });
    assert_eq!(output.len(), 2_500_000);
    assert!(output.chunks(2).all(|pair| pair == b"a\n"));
}

fn unpack(path: &str, archive: &[u8], declared: u64) -> OperationKind {
    OperationKind::Unpack {
        root: PathRoot::Workspace,
        path: RelPath::parse(path).unwrap(),
        sha256: Sha256::of(archive),
        size: declared,
        source: MemoryArchive::source(archive.to_vec()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unpack_archive_crosses_many_data_frames_and_a_short_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let starter = embedded::starter(dir.path().join("data"), DIGEST);
    let (_launcher, backend) = backend_with(dir.path(), starter, |_| {}, EgressPorts::system());
    let m = backend.ensure_machine(&spec("ws-1", 1)).await.unwrap();

    let big: Vec<u8> = (0..3 * MIB + 5).map(|i| b'a' + (i % 26) as u8).collect();
    let archive = TarBuilder::new()
        .dir("pkg")
        .file("pkg/big.txt", false, &big)
        .file("pkg/run.sh", true, b"#!/bin/sh\n")
        .finish();
    assert!(archive.len() > 3 * MIB);
    let size = archive.len() as u64;
    let op = request(&m, "op-unpack", unpack("tree", &archive, size), &archive);
    backend.dispatch(&m, &op).await.unwrap();
    let (state, _) = finish(&backend, &m, &op.id).await;
    assert_eq!(state, OperationState::Succeeded { exit: 0 });
    let read = ReadFile {
        root: PathRoot::Workspace,
        path: RelPath::parse("tree/pkg/big.txt").unwrap(),
        offset: 0,
        limit_bytes: 10 * MIB as u64,
        max_file_bytes: 10 * MIB as u64,
        raw: false,
    };
    let chunk = backend.read_file(&m, &read).await.unwrap();
    assert_eq!(Sha256::of(&chunk.bytes), Sha256::of(&big));

    // A source that ends before the declared size: the stream ends short,
    // the guest refuses it well before the unpack wait, nothing lands,
    // and the channel still answers.
    let started = Instant::now();
    let short = request(
        &m,
        "op-short",
        unpack("short", &archive, size + 1),
        &archive,
    );
    match backend.dispatch(&m, &short).await {
        Ok(_) => {
            let (state, _) = finish(&backend, &m, &short.id).await;
            assert!(
                !matches!(state, OperationState::Succeeded { .. }),
                "{state:?}"
            );
        }
        Err(error) => assert!(
            !matches!(error, SandboxError::Unavailable { .. }),
            "{error:?}"
        ),
    }
    assert!(started.elapsed() < Duration::from_secs(30));
    let gone = ReadFile {
        path: RelPath::parse("short/pkg/run.sh").unwrap(),
        ..read
    };
    assert!(matches!(
        backend.read_file(&m, &gone).await,
        Err(SandboxError::NotFound { .. })
    ));
}
