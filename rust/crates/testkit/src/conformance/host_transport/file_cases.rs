//! Files: reads, listings, finds, searches, writes and links.

use std::sync::Arc;

use agentkit_hosts::{
    EntryKind, FindFiles, HostError, ListEntries, ReadFile, SearchFiles, Sha256, WriteExpectation,
};

use super::{HostHarness, commands, rel};
use crate::conformance::case_support::port;

fn read(h: &HostHarness, path: &str, offset: u64, limit_bytes: u64) -> ReadFile {
    ReadFile {
        root: h.root.clone(),
        path: rel(path),
        offset,
        limit_bytes,
    }
}

async fn setup_tree(h: &HostHarness, session: &agentkit_hosts::HostSession) {
    let (state, _) = h
        .run_to_end(session, &h.command("mkdirs", commands::MKDIRS))
        .await;
    assert_eq!(state, agentkit_hosts::CommandState::Exited(0));
    h.write(
        session,
        "src/main.rs",
        b"fn main() {}\n// TODO: Ship it\n",
        WriteExpectation::Absent,
    )
    .await;
    h.write(
        session,
        "src/deep/lib.rs",
        b"pub fn todo() {}\n",
        WriteExpectation::Absent,
    )
    .await;
    h.write(
        session,
        "docs/notes.md",
        b"todo list\nnothing here\n",
        WriteExpectation::Absent,
    )
    .await;
    h.write(session, "b.txt", b"b", WriteExpectation::Absent)
        .await;
    h.write(session, "a.txt", b"a", WriteExpectation::Absent)
        .await;
}

pub(super) async fn write_then_read_round_trips(h: Arc<HostHarness>) {
    let session = h.session().await;
    let receipt = port(
        h.transport
            .write_file(
                &session,
                &h.write_request("note.txt", b"first", WriteExpectation::Absent),
            )
            .await,
    );
    assert_eq!(receipt.size, 5);
    assert_eq!(receipt.sha256, Sha256::of(b"first"));
    let chunk = port(
        h.transport
            .read_file(&session, &read(&h, "note.txt", 0, 1024))
            .await,
    );
    assert_eq!(chunk.bytes, b"first");
    assert_eq!(chunk.size, 5);
    assert!(chunk.eof);
    let stat = port(h.transport.stat(&session, &h.root, &rel("note.txt")).await);
    assert_eq!((stat.kind, stat.size), (EntryKind::File, 5));
}

pub(super) async fn write_preconditions_are_checked(h: Arc<HostHarness>) {
    let session = h.session().await;
    h.write(&session, "note.txt", b"first", WriteExpectation::Absent)
        .await;
    let refusals = [
        WriteExpectation::Absent,
        WriteExpectation::Sha256(Sha256::of(b"not the content")),
    ];
    for expect in refusals {
        assert_eq!(
            h.transport
                .write_file(&session, &h.write_request("note.txt", b"second", expect))
                .await,
            Err(HostError::WriteConflict(rel("note.txt")))
        );
    }
    assert_eq!(
        h.transport
            .write_file(
                &session,
                &h.write_request("new.txt", b"x", WriteExpectation::Sha256(Sha256::of(b"x"))),
            )
            .await,
        Err(HostError::WriteConflict(rel("new.txt"))),
        "a digest expects an existing file"
    );
    let chunk = port(
        h.transport
            .read_file(&session, &read(&h, "note.txt", 0, 1024))
            .await,
    );
    assert_eq!(chunk.bytes, b"first", "a refused write changes nothing");
    h.write(
        &session,
        "note.txt",
        b"second",
        WriteExpectation::Sha256(Sha256::of(b"first")),
    )
    .await;
    h.write(&session, "note.txt", b"third", WriteExpectation::Any)
        .await;
    let chunk = port(
        h.transport
            .read_file(&session, &read(&h, "note.txt", 0, 1024))
            .await,
    );
    assert_eq!(chunk.bytes, b"third");
}

pub(super) async fn read_is_bounded_and_reports_eof(h: Arc<HostHarness>) {
    let session = h.session().await;
    h.write(
        &session,
        "digits.txt",
        b"0123456789",
        WriteExpectation::Absent,
    )
    .await;
    let chunk = port(
        h.transport
            .read_file(&session, &read(&h, "digits.txt", 2, 3))
            .await,
    );
    assert_eq!(chunk.bytes, b"234");
    assert_eq!(chunk.size, 10);
    assert!(!chunk.eof);
    let tail = port(
        h.transport
            .read_file(&session, &read(&h, "digits.txt", 8, 100))
            .await,
    );
    assert_eq!(tail.bytes, b"89");
    assert!(tail.eof);
    let past = port(
        h.transport
            .read_file(&session, &read(&h, "digits.txt", 50, 10))
            .await,
    );
    assert!(past.bytes.is_empty());
    assert!(past.eof);
}

pub(super) async fn missing_paths_are_not_found(h: Arc<HostHarness>) {
    let session = h.session().await;
    assert_eq!(
        h.transport
            .read_file(&session, &read(&h, "absent.txt", 0, 10))
            .await,
        Err(HostError::PathNotFound(rel("absent.txt")))
    );
    let answer = h
        .transport
        .write_file(
            &session,
            &h.write_request("no/such/folder.txt", b"x", WriteExpectation::Any),
        )
        .await;
    assert!(
        matches!(answer, Err(HostError::PathNotFound(_))),
        "a write needs its folder: {answer:?}"
    );
}

pub(super) async fn list_is_sorted_and_does_not_follow_links(h: Arc<HostHarness>) {
    let session = h.session().await;
    setup_tree(&h, &session).await;
    h.run_to_end(&session, &h.command("link", commands::LINK_OUT))
        .await;
    let listing = port(
        h.transport
            .list(
                &session,
                &ListEntries {
                    root: h.root.clone(),
                    path: rel(""),
                    max_entries: 100,
                },
            )
            .await,
    );
    let names: Vec<(&str, EntryKind)> = listing
        .entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.kind))
        .collect();
    assert_eq!(
        names,
        [
            ("a.txt", EntryKind::File),
            ("b.txt", EntryKind::File),
            ("docs", EntryKind::Dir),
            ("escape", EntryKind::Link),
            ("src", EntryKind::Dir),
        ]
    );
    assert!(!listing.truncated);
    let short = port(
        h.transport
            .list(
                &session,
                &ListEntries {
                    root: h.root.clone(),
                    path: rel(""),
                    max_entries: 2,
                },
            )
            .await,
    );
    assert_eq!(short.entries.len(), 2);
    assert!(short.truncated);
    let stat = port(h.transport.stat(&session, &h.root, &rel("escape")).await);
    assert_eq!(
        stat.kind,
        EntryKind::Link,
        "stat does not follow a final link"
    );
}

pub(super) async fn links_out_of_the_root_are_refused(h: Arc<HostHarness>) {
    let session = h.session().await;
    h.run_to_end(&session, &h.command("link", commands::LINK_OUT))
        .await;
    assert_eq!(
        h.transport
            .read_file(&session, &read(&h, "escape/passwd", 0, 10))
            .await,
        Err(HostError::OutsideRoot(rel("escape/passwd")))
    );
    assert_eq!(
        h.transport
            .write_file(
                &session,
                &h.write_request("escape/agentkit-probe", b"x", WriteExpectation::Any),
            )
            .await,
        Err(HostError::OutsideRoot(rel("escape/agentkit-probe")))
    );
    let answer = h
        .transport
        .list(
            &session,
            &ListEntries {
                root: h.root.clone(),
                path: rel("escape"),
                max_entries: 10,
            },
        )
        .await;
    assert_eq!(answer, Err(HostError::OutsideRoot(rel("escape"))));
}

pub(super) async fn links_within_the_root_are_followed(h: Arc<HostHarness>) {
    let session = h.session().await;
    setup_tree(&h, &session).await;
    h.run_to_end(&session, &h.command("link-in", commands::LINK_IN))
        .await;
    let chunk = port(
        h.transport
            .read_file(&session, &read(&h, "inside/notes.md", 0, 100))
            .await,
    );
    assert_eq!(chunk.bytes, b"todo list\nnothing here\n");
}

pub(super) async fn find_matches_globs_below_a_folder(h: Arc<HostHarness>) {
    let session = h.session().await;
    setup_tree(&h, &session).await;
    let find = |glob: &str, path: &str, max_results: u32| FindFiles {
        root: h.root.clone(),
        path: rel(path),
        glob: glob.to_owned(),
        max_results,
    };
    let found = port(h.transport.find(&session, &find("**/*.rs", "", 100)).await);
    assert_eq!(found.paths, [rel("src/deep/lib.rs"), rel("src/main.rs")]);
    assert!(!found.truncated);
    let top = port(h.transport.find(&session, &find("*.txt", "", 100)).await);
    assert_eq!(top.paths, [rel("a.txt"), rel("b.txt")]);
    let below = port(
        h.transport
            .find(&session, &find("src/deep/*", "src/deep", 100))
            .await,
    );
    assert_eq!(below.paths, [rel("src/deep/lib.rs")]);
    let capped = port(h.transport.find(&session, &find("**", "", 1)).await);
    assert_eq!(capped.paths.len(), 1);
    assert!(capped.truncated);
}

pub(super) async fn search_finds_fixed_strings(h: Arc<HostHarness>) {
    let session = h.session().await;
    setup_tree(&h, &session).await;
    let search = |needle: &str, case_sensitive: bool| SearchFiles {
        root: h.root.clone(),
        path: rel(""),
        needle: needle.to_owned(),
        case_sensitive,
        max_matches: 100,
    };
    let folded = port(h.transport.search(&session, &search("todo", false)).await);
    let hits: Vec<(String, u32)> = folded
        .matches
        .iter()
        .map(|m| (m.path.to_string(), m.line))
        .collect();
    assert_eq!(
        hits,
        [
            ("docs/notes.md".to_owned(), 1),
            ("src/deep/lib.rs".to_owned(), 1),
            ("src/main.rs".to_owned(), 2),
        ]
    );
    let exact = port(h.transport.search(&session, &search("TODO", true)).await);
    assert_eq!(exact.matches.len(), 1);
    assert_eq!(exact.matches[0].text, "// TODO: Ship it");
    let literal = port(
        h.transport
            .search(&session, &search("fn main() {}", true))
            .await,
    );
    assert_eq!(literal.matches.len(), 1, "the needle is not a pattern");
}
