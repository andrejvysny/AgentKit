use super::*;

/// Records what the reader hands on.
#[derive(Default)]
struct Collect {
    entries: Vec<TarEntry>,
    files: Vec<(String, Vec<u8>)>,
    open: Option<(String, Vec<u8>)>,
}

impl TarVisitor for Collect {
    type Error = std::convert::Infallible;

    fn entry(&mut self, entry: &TarEntry) -> Result<(), Self::Error> {
        if matches!(entry.kind, TarEntryKind::File { .. }) {
            self.open = Some((entry.path.clone(), Vec::new()));
        }
        self.entries.push(entry.clone());
        Ok(())
    }

    fn data(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
        self.open.as_mut().unwrap().1.extend_from_slice(bytes);
        Ok(())
    }

    fn end_file(&mut self) -> Result<(), Self::Error> {
        self.files.push(self.open.take().unwrap());
        Ok(())
    }
}

/// Read `archive` pushed in chunks of `chunk` bytes.
fn read(archive: &[u8], chunk: usize) -> Result<(Collect, TarSummary), TarError> {
    let mut reader = TarReader::new();
    let mut collect = Collect::default();
    for part in archive.chunks(chunk) {
        match reader.push(part, &mut collect) {
            Ok(()) => {}
            Err(TarFailure::Archive(error)) => return Err(error),
            Err(TarFailure::Visitor(never)) => match never {},
        }
    }
    let summary = reader.finish()?;
    Ok((collect, summary))
}

fn refusal(archive: &[u8]) -> TarError {
    read(archive, 4096)
        .err()
        .expect("the archive must be refused")
}

#[test]
fn files_directories_and_links_round_trip_in_any_chunking() {
    let long = format!("{}/{}", "d".repeat(120), "f".repeat(90));
    let longest = format!(
        "{}/{}/{}/leaf",
        "p".repeat(100),
        "q".repeat(100),
        "r".repeat(100)
    );
    let archive = TarBuilder::new()
        .dir("src/")
        .file("src/main.rs", false, b"fn main() {}\n")
        .file("run.sh", true, b"#!/bin/sh\n")
        .file("empty", false, b"")
        .symlink("src/link", "../run.sh")
        .file(&long, false, &[7; 1000])
        .file(&longest, false, b"x")
        .symlink("deep", &"a/".repeat(80))
        .finish();
    for chunk in [1, 7, 511, 512, 513, 100_000] {
        let (collect, summary) = read(&archive, chunk).unwrap();
        assert_eq!(summary.entries, 8);
        assert_eq!(summary.content_bytes, 13 + 10 + 1000 + 1);
        assert_eq!(collect.entries[0].path, "src", "the trailing slash goes");
        assert_eq!(collect.entries[0].kind, TarEntryKind::Directory);
        assert_eq!(
            collect.entries[2].kind,
            TarEntryKind::File {
                size: 10,
                executable: true
            }
        );
        assert_eq!(
            collect.entries[4].kind,
            TarEntryKind::Symlink {
                target: "../run.sh".into()
            }
        );
        assert_eq!(collect.entries[5].path, long);
        assert_eq!(collect.entries[6].path, longest, "pax carries a long path");
        assert_eq!(
            collect.entries[7].kind,
            TarEntryKind::Symlink {
                target: "a/".repeat(80)
            },
            "pax carries a long link target"
        );
        assert_eq!(
            collect.files,
            vec![
                ("src/main.rs".to_owned(), b"fn main() {}\n".to_vec()),
                ("run.sh".to_owned(), b"#!/bin/sh\n".to_vec()),
                ("empty".to_owned(), Vec::new()),
                (long.clone(), vec![7; 1000]),
                (longest.clone(), b"x".to_vec()),
            ]
        );
    }
}

#[test]
fn paths_outside_or_not_normalised_are_refused() {
    for path in [
        "../x",
        "a/../../x",
        "/etc/passwd",
        "a//b",
        "./a",
        "a/./b",
        "a/..",
        "",
    ] {
        let archive = TarBuilder::new().file(path, false, b"x").finish();
        assert_eq!(refusal(&archive), TarError::InvalidPath, "{path:?}");
    }
    let nul = TarBuilder::new()
        .file(&"a".repeat(4097), false, b"")
        .finish();
    assert_eq!(refusal(&nul), TarError::InvalidPath, "over 4096 bytes");
}

#[test]
fn devices_fifos_hard_links_and_gnu_headers_are_refused() {
    for typeflag in *b"13467gLKS" {
        let archive = TarBuilder::new()
            .raw(typeflag, "x", "y", 0o644, &[])
            .finish();
        assert_eq!(
            refusal(&archive),
            TarError::UnsupportedType(typeflag),
            "type {}",
            typeflag as char
        );
    }
}

#[test]
fn links_pointing_out_are_refused() {
    for (path, target) in [
        ("l", "/etc"),
        ("l", ".."),
        ("a/l", "../.."),
        ("a/l", "x/../../.."),
        ("a/l", "b/../c"),
        ("l", ""),
    ] {
        let archive = TarBuilder::new().symlink(path, target).finish();
        assert_eq!(
            refusal(&archive),
            TarError::LinkTarget,
            "{path} -> {target}"
        );
    }
    for (path, target) in [("a/l", ".."), ("a/b/l", "../../c"), ("l", "./x/y/")] {
        let archive = TarBuilder::new().symlink(path, target).finish();
        assert!(read(&archive, 512).is_ok(), "{path} -> {target}");
    }
}

#[test]
fn duplicates_and_entries_below_files_or_links_are_refused() {
    let twice = TarBuilder::new()
        .file("a", false, b"1")
        .file("a", false, b"2")
        .finish();
    assert_eq!(refusal(&twice), TarError::Duplicate);
    let below_file = TarBuilder::new()
        .file("a", false, b"1")
        .file("a/b", false, b"2")
        .finish();
    assert_eq!(refusal(&below_file), TarError::Duplicate);
    let file_over_dir = TarBuilder::new()
        .file("a/b", false, b"1")
        .file("a", false, b"2")
        .finish();
    assert_eq!(refusal(&file_over_dir), TarError::Duplicate);
    let below_link = TarBuilder::new()
        .symlink("link", "real")
        .file("link/x", false, b"x")
        .finish();
    assert_eq!(refusal(&below_link), TarError::BelowLink);
    let dir_after_its_files = TarBuilder::new().file("a/b", false, b"1").dir("a").finish();
    assert!(read(&dir_after_its_files, 512).is_ok());
}

#[test]
fn limits_are_counted_before_the_visitor_sees_an_entry() {
    let big = TarBuilder::header(b'0', "big", "", "", 0o644, FILE_MAX_BYTES + 1);
    let archive = TarBuilder::new().bytes(&big).unfinished();
    let error = refusal(&archive);
    assert_eq!(
        error,
        TarError::FileTooLarge {
            size: FILE_MAX_BYTES + 1
        }
    );
    assert!(error.is_too_large());
    assert!(!TarError::Duplicate.is_too_large());
}

#[test]
fn implied_parent_directories_count_against_the_entry_limit() {
    // Each file sits 128 parts deep below its own top directory, so it
    // implies 127 new directories. 400 such files are far fewer listed
    // entries than ENTRIES_MAX but 51,200 paths, which the reader must
    // refuse before it remembers or hands on that many.
    let deep = |i: usize| {
        let mut path = format!("t{i}");
        for _ in 0..126 {
            path.push_str("/a");
        }
        path.push_str("/f");
        path
    };
    let per_file = 128;
    let fits = ENTRIES_MAX / per_file;
    let mut builder = TarBuilder::new();
    for i in 0..=fits {
        builder = builder.file(&deep(i), false, b"");
    }
    let archive = builder.finish();
    let mut reader = TarReader::new();
    let mut collect = Collect::default();
    let error = match reader.push(&archive, &mut collect) {
        Err(TarFailure::Archive(error)) => error,
        Err(TarFailure::Visitor(never)) => match never {},
        Ok(()) => panic!("the archive must be refused"),
    };
    assert_eq!(error, TarError::TooManyEntries);
    assert!(error.is_too_large());
    assert_eq!(collect.entries.len(), fits);

    // Just under the limit, the same shape is accepted.
    let mut builder = TarBuilder::new();
    for i in 0..fits {
        builder = builder.file(&deep(i), false, b"");
    }
    let (collect, summary) = read(&builder.finish(), 4096).expect("under the limit");
    assert_eq!(collect.entries.len(), fits);
    assert_eq!(summary.entries, fits);
}

#[test]
fn malformed_streams_are_refused() {
    let good = TarBuilder::new().file("a", false, b"hello").finish();
    let mut bad_sum = good.clone();
    bad_sum[0] = b'b';
    assert_eq!(refusal(&bad_sum), TarError::Header("checksum"));
    let mut gnu = good.clone();
    gnu[257..265].copy_from_slice(b"ustar  \0");
    assert!(matches!(refusal(&gnu), TarError::Header(_)));
    let cut = &good[..good.len() - 1024];
    assert_eq!(read(cut, 512).err(), Some(TarError::Truncated));
    let mut trailing = good.clone();
    trailing.extend_from_slice(&[0; 512]);
    assert!(read(&trailing, 512).is_ok(), "zero padding may follow");
    trailing.push(1);
    assert_eq!(refusal(&trailing), TarError::TrailingData);
    let pax_other = TarBuilder::new()
        .raw(b'x', "pax", "", 0o644, b"16 uname=root\n")
        .file("a", false, b"")
        .finish();
    assert!(matches!(refusal(&pax_other), TarError::Pax(_)));
}

#[test]
fn after_a_failure_every_push_answers_it() {
    let archive = TarBuilder::new().file("../x", false, b"").finish();
    let mut reader = TarReader::new();
    let mut collect = Collect::default();
    assert!(reader.push(&archive, &mut collect).is_err());
    assert_eq!(
        reader.push(&[0; 1024], &mut collect),
        Err(TarFailure::Archive(TarError::InvalidPath))
    );
    assert_eq!(reader.finish(), Err(TarError::InvalidPath));
    assert!(collect.entries.is_empty());
}
