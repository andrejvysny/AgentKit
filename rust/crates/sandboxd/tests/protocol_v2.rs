//! Filesystem protocol features over the channel: version negotiation, `find`, `search`
//! (with the image's ripgrep), the compare-and-swap write, the file mode
//! of a read and `unpack`.

mod support;

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use agentkit_sandbox_proto::guest::{
    EXIT_STALE, EXIT_UNPACK_REFUSED, EXIT_UNPACK_TOO_LARGE, FindRequest, GuestErrorCode,
    OperationState, PERMIT_TTL_MS, PathRoot, Reply, Request, SEARCH_MAX_BYTES, SearchData,
    SearchMode, SearchRequest, SearchStatus, UNPACK_STREAM_MAX_BYTES, UnpackRequest,
};
use agentkit_sandbox_proto::tar::TarBuilder;
use agentkit_sandbox_proto::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, encode_data};
use agentkit_sandboxd::ProcessMode;
use support::{
    GENERATION, Guest, Host, assert_new, connect, failed, path_exists, read_request, sha256_hex,
    start, write_request,
};

const ENV: &str = "PATH=/usr/bin:/bin\n";
const WS: PathRoot = PathRoot::Workspace;

fn put(root: &Path, path: &str, bytes: &[u8]) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn rg_available() -> bool {
    support::ripgrep().is_file()
}

async fn hello(host: &mut Host, protocol: u32, max_protocol: Option<u32>) -> Reply {
    host.request(Request::Hello {
        protocol,
        generation: GENERATION,
        max_protocol,
    })
    .await
}

#[tokio::test]
async fn the_guest_answers_the_highest_version_both_speak() {
    let guest = Guest::new(ENV);
    // Older versions cannot perform fenced mutations.
    let mut host = connect(&guest, ProcessMode::Embedded);
    match hello(&mut host, 1, None).await {
        Reply::Error(error) => assert_eq!(error.code, GuestErrorCode::ProtocolMismatch),
        other => panic!("protocol 1 must be refused, got {other:?}"),
    }
    // An offer of v3 through v3 gets v3.
    let mut host = connect(&guest, ProcessMode::Embedded);
    match hello(&mut host, MIN_PROTOCOL_VERSION, Some(PROTOCOL_VERSION)).await {
        Reply::Hello { protocol, .. } => assert_eq!(protocol, PROTOCOL_VERSION),
        other => panic!("expected hello, got {other:?}"),
    }
    // An offer below v3 through v9 negotiates v3.
    let mut host = connect(&guest, ProcessMode::Embedded);
    match hello(&mut host, 1, Some(9)).await {
        Reply::Hello { protocol, .. } => assert_eq!(protocol, PROTOCOL_VERSION),
        other => panic!("expected hello, got {other:?}"),
    }
    // Nothing in common, or an inverted range: refused.
    for (low, high) in [
        (PROTOCOL_VERSION + 1, Some(PROTOCOL_VERSION + 3)),
        (2, Some(2)),
        (0, None),
    ] {
        let mut host = connect(&guest, ProcessMode::Embedded);
        match hello(&mut host, low, high).await {
            Reply::Error(error) => assert_eq!(error.code, GuestErrorCode::ProtocolMismatch),
            other => panic!("{low}..={high:?} must be refused, got {other:?}"),
        }
    }
}

fn find(path: &str, pattern: &str, max_results: u32) -> Request {
    Request::Find(FindRequest {
        root: WS,
        path: path.to_owned(),
        pattern: pattern.to_owned(),
        max_results,
    })
}

async fn found(host: &mut Host, req: Request) -> (SearchStatus, BTreeSet<String>, bool) {
    match host.request(req).await {
        Reply::Found {
            status,
            paths,
            truncated,
        } => (status, paths.into_iter().collect(), truncated),
        other => panic!("expected found, got {other:?}"),
    }
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

#[tokio::test]
async fn find_lists_matching_files_below_the_directory_and_no_further() {
    if !rg_available() {
        eprintln!("skipped: no ripgrep on this machine");
        return;
    }
    let guest = Guest::new(ENV);
    let ws = &guest.workspace;
    put(ws, "a.rs", b"a");
    put(ws, "sub/b.rs", b"b");
    put(ws, ".hidden.rs", b"h");
    put(ws, "ignored.rs", b"i");
    put(ws, ".gitignore", b"ignored.rs\n");
    put(ws, ".git/x.rs", b"x");
    put(ws, "notes.txt", b"n");
    std::os::unix::fs::symlink(ws.join("sub"), ws.join("ln")).unwrap();
    std::os::unix::fs::symlink(guest.dir.path(), ws.join("out")).unwrap();
    let mut host = start(&guest).await;

    let (status, paths, truncated) = found(&mut host, find("", "*.rs", 100)).await;
    assert_eq!(status, SearchStatus::Matched);
    // Hidden and gitignored files are listed, `.git` is not, links are not
    // followed.
    assert_eq!(
        paths,
        set(&["a.rs", "sub/b.rs", ".hidden.rs", "ignored.rs"])
    );
    assert!(!truncated);

    let (_, paths, _) = found(&mut host, find("sub", "*.rs", 100)).await;
    assert_eq!(paths, set(&["sub/b.rs"]));

    let (status, paths, truncated) = found(&mut host, find("", "*.rs", 1)).await;
    assert_eq!(
        (status, paths.len(), truncated),
        (SearchStatus::Matched, 1, true)
    );

    let (status, paths, _) = found(&mut host, find("", "*.zig", 100)).await;
    assert_eq!((status, paths.len()), (SearchStatus::NoMatch, 0));

    let (status, _, _) = found(&mut host, find("", "a[", 100)).await;
    assert_eq!(status, SearchStatus::InvalidPattern);

    // A directory that is, or passes through, a link is refused.
    for path in ["ln", "out", "out/workspace", "../workspace"] {
        match host.request(find(path, "*", 100)).await {
            Reply::Error(_) => {}
            other => panic!("{path} must be refused, got {other:?}"),
        }
    }
}

fn search(pattern: &str, mode: SearchMode) -> SearchRequest {
    SearchRequest {
        root: WS,
        path: String::new(),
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

async fn searched(host: &mut Host, req: SearchRequest) -> (SearchData, String) {
    let id = host.send(Request::Search(req)).await;
    match host.reply_to(id).await {
        Reply::Searched(header) => {
            let bytes = host.stream_of(id).await;
            assert_eq!(bytes.len() as u64, header.len);
            (header, String::from_utf8(bytes).unwrap())
        }
        other => panic!("expected searched, got {other:?}"),
    }
}

#[tokio::test]
async fn search_prints_each_mode_with_paths_below_the_root() {
    if !rg_available() {
        eprintln!("skipped: no ripgrep on this machine");
        return;
    }
    let guest = Guest::new(ENV);
    let ws = &guest.workspace;
    put(ws, "src/main.rs", b"fn main() {}\nlet x = 1;\nlet y = 2;\n");
    put(ws, "src/lib.py", b"let z = 3\n");
    put(ws, "ignored.rs", b"let ignored = 0;\n");
    put(ws, ".gitignore", b"ignored.rs\n");
    std::fs::create_dir(ws.join(".git")).unwrap();
    let mut host = start(&guest).await;

    let (header, text) = searched(&mut host, search("let", SearchMode::FilesWithMatches)).await;
    assert_eq!(header.status, SearchStatus::Matched);
    let files: BTreeSet<&str> = text.lines().collect();
    assert_eq!(files, BTreeSet::from(["src/main.rs", "src/lib.py"]));

    let req = SearchRequest {
        path: "src".to_owned(),
        file_type: Some("rust".to_owned()),
        ..search("let", SearchMode::Content)
    };
    let (_, text) = searched(&mut host, req).await;
    assert_eq!(text, "src/main.rs:2:let x = 1;\nsrc/main.rs:3:let y = 2;\n");

    let req = SearchRequest {
        glob: Some("*.rs".to_owned()),
        before_context: 1,
        ..search("let x", SearchMode::Content)
    };
    let (_, text) = searched(&mut host, req).await;
    assert_eq!(
        text,
        "src/main.rs:1-fn main() {}\nsrc/main.rs:2:let x = 1;\n"
    );

    let req = SearchRequest {
        glob: Some("*.rs".to_owned()),
        ..search("let", SearchMode::Count)
    };
    let (_, text) = searched(&mut host, req).await;
    // A glob names files outright, so it lists a gitignored file too, as
    // ripgrep does.
    let counts: BTreeSet<&str> = text.lines().collect();
    assert_eq!(counts, BTreeSet::from(["src/main.rs:2", "ignored.rs:1"]));

    let req = SearchRequest {
        glob: Some("*.rs".to_owned()),
        offset: 1,
        head_limit: Some(1),
        ..search("let", SearchMode::Content)
    };
    // Sorted by path: `ignored.rs` first, so the second line is line 2.
    let (header, text) = searched(&mut host, req.clone()).await;
    assert_eq!(text, "src/main.rs:2:let x = 1;\n");
    assert!(header.truncated, "a third line was left out");
    let req = SearchRequest { offset: 2, ..req };
    let (header, text) = searched(&mut host, req).await;
    assert_eq!(text, "src/main.rs:3:let y = 2;\n");
    assert!(!header.truncated);

    let req = SearchRequest {
        head_limit: Some(1),
        glob: Some("*.rs".to_owned()),
        ..search("let", SearchMode::Content)
    };
    let (header, text) = searched(&mut host, req).await;
    assert_eq!((text.lines().count(), header.truncated), (1, true));

    let req = SearchRequest {
        case_insensitive: true,
        ..search("FN MAIN", SearchMode::FilesWithMatches)
    };
    assert_eq!(searched(&mut host, req).await.1, "src/main.rs\n");

    let (header, text) = searched(&mut host, search("absent", SearchMode::Content)).await;
    assert_eq!((header.status, text.as_str()), (SearchStatus::NoMatch, ""));

    let (header, text) = searched(&mut host, search("(", SearchMode::Content)).await;
    assert_eq!(header.status, SearchStatus::InvalidPattern);
    assert!(!text.is_empty() && text.len() <= 4096, "{text}");

    let req = SearchRequest {
        file_type: Some("nosuchtype".to_owned()),
        ..search("let", SearchMode::Content)
    };
    assert_eq!(
        searched(&mut host, req).await.0.status,
        SearchStatus::InvalidPattern
    );
}

#[tokio::test]
async fn no_field_of_a_search_becomes_a_flag() {
    if !rg_available() {
        eprintln!("skipped: no ripgrep on this machine");
        return;
    }
    let guest = Guest::new(ENV);
    let ws = &guest.workspace;
    put(ws, "a.txt", b"--pre=sh\n--files\n");
    let mut host = start(&guest).await;

    // A pattern that looks like a flag is a pattern.
    let (header, text) = searched(&mut host, search("--pre=sh", SearchMode::Content)).await;
    assert_eq!(header.status, SearchStatus::Matched);
    assert_eq!(text, "a.txt:1:--pre=sh\n");
    let (_, text) = searched(&mut host, search("--files", SearchMode::Content)).await;
    assert_eq!(text, "a.txt:2:--files\n");

    // A glob that looks like a flag is a glob.
    let req = SearchRequest {
        glob: Some("--pre=sh".to_owned()),
        ..search("pre", SearchMode::Content)
    };
    assert_eq!(
        searched(&mut host, req).await.0.status,
        SearchStatus::NoMatch
    );

    // A type that is not a bare name never reaches ripgrep.
    for name in ["x --type-add", "--pre=sh", "rust,py", "", "A"] {
        let req = SearchRequest {
            file_type: Some(name.to_owned()),
            ..search("pre", SearchMode::Content)
        };
        assert_eq!(
            searched(&mut host, req).await.0.status,
            SearchStatus::InvalidPattern,
            "{name:?}"
        );
    }

    // An empty pattern, an over-long context: refused.
    let req = search("", SearchMode::Content);
    assert!(matches!(
        host.request(Request::Search(req)).await,
        Reply::Error(_)
    ));
    let req = SearchRequest {
        after_context: 1000,
        ..search("pre", SearchMode::Content)
    };
    assert!(matches!(
        host.request(Request::Search(req)).await,
        Reply::Error(_)
    ));
}

#[tokio::test]
async fn a_write_with_an_expected_digest_lands_only_over_that_file() {
    let guest = Guest::new(ENV);
    let mut host = start(&guest).await;
    let ws = &guest.workspace;
    put(ws, "f.txt", b"one");

    let mut req = write_request("op-cas-1", WS, "f.txt", b"two", b"two");
    req.expected_sha256 = Some(sha256_hex(b"one"));
    assert_new(&host.write(req, b"two").await);
    assert_eq!(
        host.finish("op-cas-1").await.state,
        OperationState::Succeeded { exit: 0 }
    );
    assert_eq!(std::fs::read(ws.join("f.txt")).unwrap(), b"two");

    // The file changed since "one" was read: stale, nothing written.
    let mut req = write_request("op-cas-2", WS, "f.txt", b"three", b"three");
    req.expected_sha256 = Some(sha256_hex(b"one"));
    match host.write(req.clone(), b"three").await {
        Reply::Error(error) => assert_eq!(error.code, GuestErrorCode::Stale),
        other => panic!("expected stale, got {other:?}"),
    }
    assert_eq!(std::fs::read(ws.join("f.txt")).unwrap(), b"two");
    assert_eq!(host.finish("op-cas-2").await.state, failed(EXIT_STALE));
    // A replay answers the receipt.
    assert_eq!(
        host.write(req, b"three").await,
        Reply::Accepted {
            state: failed(EXIT_STALE),
            existing: true
        }
    );

    // A missing target, or a link at it, is stale too.
    let mut req = write_request("op-cas-3", WS, "missing.txt", b"x", b"x");
    req.expected_sha256 = Some(sha256_hex(b"x"));
    assert!(matches!(host.write(req, b"x").await, Reply::Error(_)));
    assert!(!path_exists(&ws.join("missing.txt")));
    std::os::unix::fs::symlink(ws.join("f.txt"), ws.join("link.txt")).unwrap();
    let mut req = write_request("op-cas-4", WS, "link.txt", b"x", b"x");
    req.expected_sha256 = Some(sha256_hex(b"two"));
    assert!(matches!(host.write(req, b"x").await, Reply::Error(_)));
    assert_eq!(std::fs::read(ws.join("f.txt")).unwrap(), b"two");

    // A malformed expected digest is refused and not recorded.
    let mut req = write_request("op-cas-5", WS, "f.txt", b"x", b"x");
    req.expected_sha256 = Some("NOT-HEX".to_owned());
    match host.write(req, b"x").await {
        Reply::Error(error) => assert_eq!(error.code, GuestErrorCode::InvalidRequest),
        other => panic!("expected invalid_request, got {other:?}"),
    }
    assert_eq!(host.status("op-cas-5").await, Reply::Unknown);
}

#[tokio::test]
async fn a_read_reports_the_file_mode() {
    let guest = Guest::new(ENV);
    let ws = &guest.workspace;
    put(ws, "run.sh", b"#!/bin/sh\n");
    std::fs::set_permissions(ws.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    put(ws, "plain.txt", b"x");
    std::fs::set_permissions(ws.join("plain.txt"), std::fs::Permissions::from_mode(0o640)).unwrap();
    let mut host = start(&guest).await;
    let (header, _) = host.read(read_request(WS, "run.sh")).await.unwrap();
    assert_eq!(header.mode, Some(0o755));
    let (header, _) = host.read(read_request(WS, "plain.txt")).await.unwrap();
    assert_eq!(header.mode, Some(0o640));
}

fn unpack_request(op: &str, path: &str, archive: &[u8]) -> UnpackRequest {
    UnpackRequest {
        op: op.to_owned(),
        args_sha256: sha256_hex(&[path.as_bytes(), archive].concat()),
        fence_epoch: 1,
        permit: 1,
        root: WS,
        path: path.to_owned(),
        sha256: sha256_hex(archive),
        size: archive.len() as u64,
    }
}

async fn unpack(host: &mut Host, mut req: UnpackRequest, bytes: &[u8]) -> Reply {
    req.permit = host.permit(req.fence_epoch).await;
    let id = host.send(Request::Unpack(req)).await;
    host.send_data(id, bytes).await;
    host.reply_to(id).await
}

#[tokio::test]
async fn unpack_without_a_dispatch_permit_is_rejected_before_staging() {
    let guest = Guest::new(ENV);
    let mut host = start(&guest).await;
    let mut req = unpack_request("unfenced-unpack", "clones/proj", b"");
    req.permit = 0;
    let id = host.send(Request::Unpack(req)).await;
    host.send_data(id, b"").await;
    assert!(matches!(
        host.reply_to(id).await,
        Reply::Error(error) if matches!(error.code, GuestErrorCode::StaleEpoch { current: 1 })
    ));
    assert!(!guest.workspace.join("clones").exists());
}

#[tokio::test]
async fn takeover_invalidates_an_issued_unpack_permit_before_staging() {
    let guest = Guest::new(ENV);
    let mut host = start(&guest).await;
    let archive = TarBuilder::new().file("a", false, b"a").finish();
    let mut req = unpack_request("old-unpack", "clones/proj", &archive);
    req.permit = host.permit(req.fence_epoch).await;
    host.fence(2).await;
    let id = host.send(Request::Unpack(req)).await;
    host.send_data(id, &archive).await;
    assert!(matches!(
        host.reply_to(id).await,
        Reply::Error(error) if matches!(error.code, GuestErrorCode::StaleEpoch { current: 2 })
    ));
    assert!(!guest.workspace.join("clones").exists());
}

/// Send `archive` in two halves, `between` them after the first one was
/// staged; answers the receipt.
async fn unpack_in_halves(
    guest: &Guest,
    host: &mut Host,
    op: &str,
    archive: &[u8],
    between: impl AsyncFnOnce(&mut Host),
) -> OperationState {
    let mut req = unpack_request(op, "proj", archive);
    req.permit = host.permit(req.fence_epoch).await;
    let id = host.send(Request::Unpack(req)).await;
    let (first, rest) = archive.split_at(archive.len() / 2);
    host.send_frame(&encode_data(id, 0, first).unwrap()).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    let staged = |entry: std::io::Result<std::fs::DirEntry>| entry.unwrap().path().join("a");
    while !std::fs::read_dir(&guest.workspace)
        .unwrap()
        .any(|entry| path_exists(&staged(entry)))
    {
        assert!(Instant::now() < deadline, "nothing was staged");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    between(host).await;
    host.send_frame(&encode_data(id, 1, rest).unwrap()).await;
    host.send_frame(&encode_data(id, 2, b"").unwrap()).await;
    assert_new(&host.reply_to(id).await);
    host.finish(op).await.state
}

#[tokio::test]
async fn an_unpack_admitted_in_time_may_outlast_its_permit_but_not_its_epoch() {
    let guest = Guest::new(ENV);
    let mut host = start(&guest).await;
    let archive = TarBuilder::new()
        .file("a", false, b"a")
        .file("b", false, &[b'b'; 4096])
        .finish();

    let state = unpack_in_halves(&guest, &mut host, "overtaken", &archive, async |host| {
        host.fence(2).await;
    })
    .await;
    assert_eq!(state, failed(1));
    assert_eq!(std::fs::read_dir(&guest.workspace).unwrap().count(), 0);

    let guest = Guest::new(ENV);
    let mut host = start(&guest).await;
    let state = unpack_in_halves(&guest, &mut host, "slow", &archive, async |_| {
        tokio::time::sleep(Duration::from_millis(PERMIT_TTL_MS + 50)).await;
    })
    .await;
    assert_eq!(state, OperationState::Succeeded { exit: 0 });
    let landed = std::fs::read(guest.workspace.join("proj/b")).unwrap();
    assert_eq!(landed, [b'b'; 4096]);
}

/// Unpack `archive` at `path` as a new operation; answers the receipt.
async fn unpack_receipt(host: &mut Host, op: &str, path: &str, archive: &[u8]) -> OperationState {
    let ack = unpack(host, unpack_request(op, path, archive), archive).await;
    assert_new(&ack);
    host.finish(op).await.state
}

fn no_staging_left(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(
            !name.to_string_lossy().starts_with(".sandboxd-unpack-"),
            "staging left behind: {name:?}"
        );
    }
}

#[tokio::test]
async fn unpack_creates_the_tree_with_masked_modes_and_links_as_links() {
    let guest = Guest::new(ENV);
    let ws = &guest.workspace;
    let mut host = start(&guest).await;
    let archive = TarBuilder::new()
        .dir("src")
        .file("src/main.rs", false, b"fn main() {}\n")
        .file("bin/run", true, b"#!/bin/sh\n")
        .file(".hidden", false, b"h")
        .symlink("link", "src/main.rs")
        .symlink("src/up", "../bin")
        .dir("empty")
        .finish();
    let state = unpack_receipt(&mut host, "op-unpack-1", "clones/proj", &archive).await;
    assert_eq!(state, OperationState::Succeeded { exit: 0 });
    let proj = ws.join("clones/proj");
    assert_eq!(
        std::fs::read(proj.join("src/main.rs")).unwrap(),
        b"fn main() {}\n"
    );
    let mode = |path: &str| {
        std::fs::symlink_metadata(proj.join(path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode("src/main.rs"), 0o644);
    assert_eq!(mode("bin/run"), 0o755);
    // The root is the published staging directory, private while it
    // filled; it ends as an ordinary directory, set explicitly, so the
    // umask does not matter. (Directories below it follow the umask.)
    assert_eq!(mode(""), 0o755);
    assert_eq!(
        std::fs::read_link(proj.join("link")).unwrap(),
        Path::new("src/main.rs")
    );
    assert_eq!(
        std::fs::read_link(proj.join("src/up")).unwrap(),
        Path::new("../bin")
    );
    assert!(proj.join("empty").is_dir());
    assert!(proj.join(".hidden").is_file());
    no_staging_left(&ws.join("clones"));

    // The same operation again answers its receipt and starts nothing.
    assert_eq!(
        unpack(
            &mut host,
            unpack_request("op-unpack-1", "clones/proj", &archive),
            &archive
        )
        .await,
        Reply::Accepted {
            state: OperationState::Succeeded { exit: 0 },
            existing: true
        }
    );
    // An existing target is never replaced.
    let state = unpack_receipt(&mut host, "op-unpack-2", "clones/proj", &archive).await;
    assert_eq!(state, failed(1));
    no_staging_left(&ws.join("clones"));
}

#[tokio::test]
async fn unpack_refuses_archives_that_leave_the_tree_or_break_a_rule() {
    let guest = Guest::new(ENV);
    let ws = &guest.workspace;
    let mut host = start(&guest).await;
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "escape",
            TarBuilder::new().file("../x", false, b"x").finish(),
        ),
        (
            "absolute",
            TarBuilder::new().file("/etc/x", false, b"x").finish(),
        ),
        (
            "device",
            TarBuilder::new().raw(b'3', "dev", "", 0o644, &[]).finish(),
        ),
        (
            "fifo",
            TarBuilder::new().raw(b'6', "fifo", "", 0o644, &[]).finish(),
        ),
        (
            "hardlink",
            TarBuilder::new()
                .file("a", false, b"a")
                .raw(b'1', "b", "a", 0o644, &[])
                .finish(),
        ),
        (
            "link-out",
            TarBuilder::new().symlink("l", "../../etc").finish(),
        ),
        ("link-abs", TarBuilder::new().symlink("l", "/etc").finish()),
        (
            "below-link",
            TarBuilder::new()
                .dir("d")
                .symlink("l", "d")
                .file("l/x", false, b"x")
                .finish(),
        ),
        (
            "twice",
            TarBuilder::new()
                .file("a", false, b"1")
                .file("a", false, b"2")
                .finish(),
        ),
        (
            "truncated",
            TarBuilder::new().file("a", false, b"a").unfinished(),
        ),
    ];
    for (index, (name, archive)) in cases.iter().enumerate() {
        let op = format!("op-refused-{index}");
        let state = unpack_receipt(&mut host, &op, name, archive).await;
        assert_eq!(state, failed(EXIT_UNPACK_REFUSED), "{name}");
        assert!(!path_exists(&ws.join(name)), "{name} left a target");
    }
    assert!(!path_exists(&guest.dir.path().join("x")));
    no_staging_left(ws);

    // A file declared over the per-file limit.
    let mut big = TarBuilder::header(b'0', "big", "", "", 0o644, 300 << 20).to_vec();
    big.extend_from_slice(&[0; 1024]);
    let state = unpack_receipt(&mut host, "op-too-large", "big", &big).await;
    assert_eq!(state, failed(EXIT_UNPACK_TOO_LARGE));
    assert!(!path_exists(&ws.join("big")));

    // Bytes that do not hash to the request's digest.
    let archive = TarBuilder::new().file("a", false, b"a").finish();
    let mut req = unpack_request("op-digest", "digest", &archive);
    req.sha256 = sha256_hex(b"something else");
    assert_new(&unpack(&mut host, req, &archive).await);
    assert_eq!(host.finish("op-digest").await.state, failed(1));
    assert!(!path_exists(&ws.join("digest")));
    no_staging_left(ws);

    // Over the stream limit, or into a link: refused up front.
    let mut req = unpack_request("op-huge", "huge", &archive);
    req.size = UNPACK_STREAM_MAX_BYTES + 1;
    let id = host.send(Request::Unpack(req)).await;
    host.send_data(id, &[]).await;
    assert!(matches!(host.reply_to(id).await, Reply::Error(_)));
    std::os::unix::fs::symlink(guest.dir.path(), ws.join("out")).unwrap();
    let state = unpack_receipt(&mut host, "op-through-link", "out/escaped", &archive).await;
    assert_eq!(state, failed(1));
    assert!(!path_exists(&guest.dir.path().join("escaped")));
}
