//! Guest protocol 2 (ADR 0050 §2): `find`, `search`, the compare-and-swap
//! write, the file mode of a read, and `unpack`. Patterns are plain words
//! and globs are `*.ext` or `dir/*`, so the fake's smaller language and a
//! real guest's ripgrep answer alike; results are compared as sets where
//! the order is the backend's.

use std::collections::BTreeSet;
use std::sync::Arc;

use agentkit_sandbox_proto::tar::TarBuilder;
use agentkit_workspaces::{
    ByteSource, EXIT_STALE, EXIT_UNPACK_REFUSED, FileMode, FindFiles, MachineHandle, OperationKind,
    OperationRequest, OperationState, PathRoot, RelPath, SEARCH_MAX_BYTES, SearchFiles, SearchMode,
    SearchStatus, Sha256,
};

use super::{SandboxHarness, port, read_all, read_req, rel, request, run_op, start, write};
use crate::MemoryArchive;

fn find_req(path: &str, pattern: &str, max_results: u32) -> FindFiles {
    FindFiles {
        root: PathRoot::Workspace,
        path: rel(path),
        pattern: pattern.to_owned(),
        max_results,
    }
}

fn paths(found: &[RelPath]) -> BTreeSet<&str> {
    found.iter().map(RelPath::as_str).collect()
}

fn search_req(path: &str, pattern: &str, mode: SearchMode) -> SearchFiles {
    SearchFiles {
        root: PathRoot::Workspace,
        path: rel(path),
        pattern: pattern.to_owned(),
        glob: None,
        file_type: None,
        mode,
        case_insensitive: false,
        before_context: 0,
        after_context: 0,
        multiline: false,
        line_numbers: true,
        offset: 0,
        head_limit: None,
        max_bytes: SEARCH_MAX_BYTES,
    }
}

async fn seed(h: &SandboxHarness, m: &MachineHandle) {
    let files: [(&str, &[u8]); 4] = [
        ("notes/a.txt", b"alpha\nbeta\n"),
        ("notes/deep/b.txt", b"gamma beta\n"),
        ("src/main.rs", b"fn main() {}\n"),
        ("top.txt", b"nothing here\n"),
    ];
    for (index, (path, bytes)) in files.iter().enumerate() {
        let op = write(&format!("op-seed-{index}"), m, path, bytes);
        assert_eq!(
            run_op(h, m, &op).await.state,
            OperationState::Succeeded { exit: 0 }
        );
    }
}

pub(super) async fn find_lists_files_by_glob_below_a_directory(h: Arc<SandboxHarness>) {
    let m = start(&h, 1).await;
    seed(&h, &m).await;
    let found = port(h.backend.find(&m, &find_req("", "*.txt", 100)).await);
    assert_eq!(found.status, SearchStatus::Matched);
    assert_eq!(
        paths(&found.paths),
        BTreeSet::from(["notes/a.txt", "notes/deep/b.txt", "top.txt"])
    );
    assert!(!found.truncated);
    let found = port(h.backend.find(&m, &find_req("notes", "*.txt", 100)).await);
    assert_eq!(
        paths(&found.paths),
        BTreeSet::from(["notes/a.txt", "notes/deep/b.txt"]),
        "paths are below the root, not below the searched directory"
    );
    let found = port(h.backend.find(&m, &find_req("", "*.txt", 2)).await);
    assert_eq!((found.paths.len(), found.truncated), (2, true));
    let found = port(h.backend.find(&m, &find_req("", "*.zig", 100)).await);
    assert_eq!(
        (found.status, found.paths.len()),
        (SearchStatus::NoMatch, 0)
    );
}

pub(super) async fn search_prints_files_lines_and_counts(h: Arc<SandboxHarness>) {
    let m = start(&h, 1).await;
    seed(&h, &m).await;
    let files = port(
        h.backend
            .search(&m, &search_req("", "beta", SearchMode::FilesWithMatches))
            .await,
    );
    assert_eq!(files.status, SearchStatus::Matched);
    let text = String::from_utf8(files.output).unwrap();
    assert_eq!(
        text.lines().collect::<BTreeSet<_>>(),
        BTreeSet::from(["notes/a.txt", "notes/deep/b.txt"])
    );
    let content = port(
        h.backend
            .search(&m, &search_req("notes/deep", "beta", SearchMode::Content))
            .await,
    );
    assert_eq!(content.output, b"notes/deep/b.txt:1:gamma beta\n");
    let count = port(
        h.backend
            .search(&m, &search_req("notes", "a", SearchMode::Count))
            .await,
    );
    let text = String::from_utf8(count.output).unwrap();
    assert_eq!(
        text.lines().collect::<BTreeSet<_>>(),
        BTreeSet::from(["notes/a.txt:2", "notes/deep/b.txt:1"])
    );
    let limited = SearchFiles {
        head_limit: Some(1),
        ..search_req("notes", "a", SearchMode::Content)
    };
    let limited = port(h.backend.search(&m, &limited).await);
    assert_eq!(
        (
            limited.output.iter().filter(|b| **b == b'\n').count(),
            limited.truncated
        ),
        (1, true)
    );
    let typed = SearchFiles {
        glob: Some("*.rs".to_owned()),
        ..search_req("", "main", SearchMode::FilesWithMatches)
    };
    assert_eq!(
        port(h.backend.search(&m, &typed).await).output,
        b"src/main.rs\n"
    );
    let none = port(
        h.backend
            .search(&m, &search_req("", "absent", SearchMode::Content))
            .await,
    );
    assert_eq!((none.status, none.output.len()), (SearchStatus::NoMatch, 0));
    let bad = port(
        h.backend
            .search(&m, &search_req("", "(", SearchMode::Content))
            .await,
    );
    assert_eq!(bad.status, SearchStatus::InvalidPattern);
}

fn cas_write(
    id: &str,
    m: &MachineHandle,
    path: &str,
    bytes: &[u8],
    expected: &[u8],
) -> OperationRequest {
    let kind = OperationKind::WriteFile {
        root: PathRoot::Workspace,
        path: rel(path),
        sha256: Sha256::of(bytes),
        bytes: ByteSource::Inline(bytes.to_vec()),
        mode: FileMode::REGULAR,
        expected_sha256: Some(Sha256::of(expected)),
    };
    request(id, m, &[path.as_bytes(), bytes, expected].concat(), kind)
}

pub(super) async fn compare_and_swap_write_lands_only_over_the_read_file(h: Arc<SandboxHarness>) {
    let m = start(&h, 1).await;
    run_op(&h, &m, &write("op-1", &m, "f.txt", b"one")).await;
    let done = run_op(&h, &m, &cas_write("op-2", &m, "f.txt", b"two", b"one")).await;
    assert_eq!(done.state, OperationState::Succeeded { exit: 0 });
    assert_eq!(read_all(&h, &m, "f.txt").await, b"two");
    let stale = run_op(&h, &m, &cas_write("op-3", &m, "f.txt", b"three", b"one")).await;
    assert_eq!(
        stale.state,
        OperationState::Failed {
            exit: Some(EXIT_STALE),
            signal: None
        }
    );
    assert_eq!(read_all(&h, &m, "f.txt").await, b"two", "nothing written");
    let missing = run_op(&h, &m, &cas_write("op-4", &m, "gone.txt", b"x", b"x")).await;
    assert_eq!(missing.state.exit(), Some(EXIT_STALE));
}

pub(super) async fn read_reports_the_file_mode(h: Arc<SandboxHarness>) {
    let m = start(&h, 1).await;
    let kind = OperationKind::WriteFile {
        root: PathRoot::Workspace,
        path: rel("run.sh"),
        sha256: Sha256::of(b"#!/bin/sh\n"),
        bytes: ByteSource::Inline(b"#!/bin/sh\n".to_vec()),
        mode: FileMode::EXECUTABLE,
        expected_sha256: None,
    };
    run_op(&h, &m, &request("op-1", &m, b"run.sh", kind)).await;
    let chunk = port(h.backend.read_file(&m, &read_req("run.sh")).await);
    assert_eq!(chunk.mode, Some(0o755));
    run_op(&h, &m, &write("op-2", &m, "plain.txt", b"x")).await;
    let chunk = port(h.backend.read_file(&m, &read_req("plain.txt")).await);
    assert_eq!(chunk.mode, Some(0o644));
}

fn unpack(id: &str, m: &MachineHandle, path: &str, archive: Vec<u8>) -> OperationRequest {
    let kind = OperationKind::Unpack {
        root: PathRoot::Workspace,
        path: rel(path),
        sha256: Sha256::of(&archive),
        size: archive.len() as u64,
        source: MemoryArchive::source(archive.clone()),
    };
    request(id, m, &[path.as_bytes(), &archive].concat(), kind)
}

pub(super) async fn unpack_creates_a_new_directory_whole(h: Arc<SandboxHarness>) {
    let m = start(&h, 1).await;
    let archive = TarBuilder::new()
        .dir("src")
        .file("src/main.rs", false, b"fn main() {}\n")
        .file("bin/run", true, b"#!/bin/sh\n")
        .finish();
    let done = run_op(&h, &m, &unpack("op-1", &m, "clone", archive.clone())).await;
    assert_eq!(done.state, OperationState::Succeeded { exit: 0 });
    assert_eq!(
        read_all(&h, &m, "clone/src/main.rs").await,
        b"fn main() {}\n"
    );
    let run = port(h.backend.read_file(&m, &read_req("clone/bin/run")).await);
    assert_eq!(run.mode, Some(0o755));
    let again = run_op(&h, &m, &unpack("op-2", &m, "clone", archive)).await;
    assert_eq!(again.state.exit(), Some(1), "an existing target is kept");
    assert_eq!(
        read_all(&h, &m, "clone/src/main.rs").await,
        b"fn main() {}\n"
    );
    let escaping = TarBuilder::new()
        .file("ok.txt", false, b"x")
        .file("../out.txt", false, b"x")
        .finish();
    let refused = run_op(&h, &m, &unpack("op-3", &m, "bad", escaping)).await;
    assert_eq!(refused.state.exit(), Some(EXIT_UNPACK_REFUSED));
    let listing = port(h.backend.list(&m, &super::list_req("", 1, 100)).await);
    assert!(
        listing
            .entries
            .iter()
            .all(|entry| !["bad", "out.txt"].contains(&entry.path.as_str())
                && !entry.path.as_str().starts_with(".sandboxd-unpack-")),
        "a refused archive leaves nothing: {listing:?}"
    );
}
