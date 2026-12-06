//! Where a proven git command may read repository data from, and whether it
//! may recurse into another repository.
//!
//! - The git dir and its common dir must resolve inside the root, and no
//!   entry in either may be a symlink (a valid top-level `HEAD` aside): a
//!   symlinked `.git`, `objects` or `refs` points git at another repository,
//!   whose contents `git log -p` prints, and `info/grafts` or a worktree
//!   `HEAD` linked outside prints that file.
//! - `git status` and `git diff` run `git status` in every gitlink (submodule
//!   entry) of the index that has a checkout, `.gitmodules` or not, and that
//!   nested repository's config and hooks are never checked. So an index with
//!   a gitlink is refused.
//! - git reads a threaded index (`EOIE`, `IEOT` extensions) in blocks at
//!   recorded offsets, not in the order walked here, so one is refused.

use std::path::{Path, PathBuf};

use super::git_repo::{read_capped, valid_head};
use super::rules::Fail;

/// An index larger than this is not parsed, and the command not proven.
const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;
/// Entries walked in one git home. `gc --auto` packs loose objects at
/// about 6,700, so an ordinary repository stays far below.
const MAX_STORE_ENTRIES: usize = 50_000;
const GITLINK_TYPE: u32 = 0o160000;
const TYPE_MASK: u32 = 0o170000;

fn fail(detail: &str) -> Fail {
    format!("git_repo_config: {detail}")
}

/// `dir` canonicalized, required inside the canonical `root`.
fn inside(dir: &Path, root: &Path, what: &str) -> Result<PathBuf, Fail> {
    let real = dir
        .canonicalize()
        .map_err(|_| fail(&format!("unresolvable_{what}")))?;
    if real.starts_with(root) {
        Ok(real)
    } else {
        Err(fail(&format!("{what}_outside_root")))
    }
}

/// Refuses a symlink anywhere under `dir`. The one exception is the home's
/// own `HEAD` (`top`), and only when git would accept it: a link to
/// `refs/...` without `..` (`git_repo::valid_head`).
fn no_symlinks(dir: &Path, top: bool, seen: &mut usize) -> Result<(), Fail> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(fail("unreadable_store")),
    };
    for entry in entries {
        let entry = entry.map_err(|_| fail("unreadable_store"))?;
        *seen += 1;
        if *seen > MAX_STORE_ENTRIES {
            return Err(fail("store_too_large"));
        }
        let path = entry.path();
        let file_type = entry.file_type().map_err(|_| fail("unreadable_store"))?;
        if file_type.is_symlink() {
            if top && entry.file_name() == "HEAD" && valid_head(&path) {
                continue;
            }
            return Err(fail(&format!("symlink {}", path.display())));
        }
        if file_type.is_dir() {
            no_symlinks(&path, false, seen)?;
        }
    }
    Ok(())
}

/// The checks on one git home (the git dir, or the common dir): it resolves
/// inside the root, and nothing in it is a symlink. git reads `info/grafts`,
/// `logs/`, `worktrees/*/HEAD`, `packed-refs` and more through a link.
pub(super) fn confine_home(home: &Path, root: &Path) -> Result<(), Fail> {
    let real = inside(home, root, "git_dir")?;
    no_symlinks(&real, true, &mut 0)
}

/// The object id width from the raw `extensions.objectformat` value as
/// `git_config::scan` read it: SHA-1 when unset. git compares the name
/// exactly (`hash_algo_by_name`); a quote, an escape or any other spelling
/// is refused rather than interpreted.
pub(super) fn oid_width(raw: Option<&str>) -> Result<usize, Fail> {
    let Some(raw) = raw else {
        return Ok(20);
    };
    if raw.contains(['"', '\\']) {
        return Err(fail("object_format"));
    }
    let value = raw.split([';', '#']).next().unwrap_or("");
    match value.trim_matches([' ', '\t']) {
        "sha1" => Ok(20),
        "sha256" => Ok(32),
        _ => Err(fail("object_format")),
    }
}

/// Refuses an index that holds a gitlink, a split index, or one that cannot
/// be read as git reads it.
pub(super) fn refuse_gitlinks(git_dir: &Path, oid: usize) -> Result<(), Fail> {
    // Non-blocking open and a size check first: a FIFO or a huge sparse
    // file named `index` must not hang or exhaust the guard.
    let bytes = match read_capped(&git_dir.join("index"), MAX_INDEX_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(fail("unreadable_index")),
    };
    match parse_index(&bytes, oid) {
        None => Err(fail("unreadable_index")),
        Some(Index { split: true, .. }) => Err(fail("split_index")),
        Some(Index { threaded: true, .. }) => Err(fail("threaded_index")),
        Some(Index { gitlink: true, .. }) => Err(fail("gitlink")),
        Some(_) => Ok(()),
    }
}

#[derive(Debug, PartialEq)]
struct Index {
    gitlink: bool,
    /// A `link` extension: the entries live in a shared index file.
    split: bool,
    /// An `EOIE` or `IEOT` extension.
    threaded: bool,
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(slice.try_into().ok()?))
}

/// git's `decode_varint`; returns the value and the bytes it used.
fn varint(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut used = 1;
    let mut c = *bytes.first()?;
    let mut value = u64::from(c & 127);
    while c & 128 != 0 {
        value = value.checked_add(1)?;
        if value >> 57 != 0 {
            return None;
        }
        c = *bytes.get(used)?;
        used += 1;
        value = (value << 7) + u64::from(c & 127);
    }
    Some((value, used))
}

/// Walks the entries exactly as git's `create_from_disk` sizes them (the
/// name length comes from the flags, not from a NUL), then the extensions.
/// `None` when the bytes are not an index git would read the same way.
fn parse_index(bytes: &[u8], oid: usize) -> Option<Index> {
    if bytes.get(..4)? != b"DIRC" {
        return None;
    }
    let version = be32(bytes, 4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let end = bytes.len().checked_sub(oid)?;
    let count = be32(bytes, 8)? as usize;
    let mut at = 12;
    let mut gitlink = false;
    let mut previous_len = 0usize;
    for _ in 0..count {
        let start = at;
        let mode = be32(bytes, start + 24)?;
        gitlink |= mode & TYPE_MASK == GITLINK_TYPE;
        let flags_at = start + 40 + oid;
        let flags = u16::from_be_bytes(bytes.get(flags_at..flags_at + 2)?.try_into().ok()?);
        let mut name_at = flags_at + 2;
        if flags & 0x4000 != 0 {
            name_at += 2;
        }
        let mut copy_len = 0;
        if version == 4 {
            let (strip, used) = varint(bytes.get(name_at..)?)?;
            copy_len = previous_len.checked_sub(usize::try_from(strip).ok()?)?;
            name_at += used;
        }
        let mut len = usize::from(flags & 0x0FFF);
        if len == 0x0FFF {
            len = bytes.get(name_at..end)?.iter().position(|&b| b == 0)? + copy_len;
        }
        let suffix = len.checked_sub(copy_len)?;
        // The name must end where git ends it.
        if *bytes.get(name_at + suffix)? != 0 {
            return None;
        }
        at = if version == 4 {
            name_at + suffix + 1
        } else {
            start + ((name_at - start + len + 8) & !7)
        };
        if at > end {
            return None;
        }
        previous_len = len;
    }
    let (mut split, mut threaded) = (false, false);
    while at < end {
        let signature = bytes.get(at..at + 4)?;
        let size = be32(bytes, at + 4)? as usize;
        split |= signature == b"link";
        threaded |= signature == b"EOIE" || signature == b"IEOT";
        at = at.checked_add(8)?.checked_add(size)?;
    }
    (at == end).then_some(Index {
        gitlink,
        split,
        threaded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A v2 index entry for `path` with `mode`, 20-byte object ids.
    fn entry(path: &str, mode: u32) -> Vec<u8> {
        let mut e = vec![0u8; 24];
        e.extend(mode.to_be_bytes());
        e.extend([0u8; 12]);
        e.extend([0u8; 20]);
        e.extend((path.len() as u16).to_be_bytes());
        e.extend(path.as_bytes());
        let len = (e.len() + 8) & !7;
        e.resize(len, 0);
        e
    }

    fn index(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = b"DIRC".to_vec();
        bytes.extend(2u32.to_be_bytes());
        bytes.extend((entries.len() as u32).to_be_bytes());
        for e in entries {
            bytes.extend(e);
        }
        bytes.extend([0u8; 20]);
        bytes
    }

    fn parse(bytes: &[u8]) -> Option<Index> {
        parse_index(bytes, 20)
    }

    const CLEAN: Option<Index> = Some(Index {
        gitlink: false,
        split: false,
        threaded: false,
    });

    #[test]
    fn a_gitlink_entry_is_found() {
        let plain = index(&[entry("a.txt", 0o100644), entry("b", 0o100755)]);
        assert_eq!(parse(&plain), CLEAN);
        let linked = index(&[entry("a.txt", 0o100644), entry("sub", 0o160000)]);
        assert_eq!(parse(&linked).map(|i| i.gitlink), Some(true));
        assert_eq!(parse(b"DIRC\0\0\0\x02\0\0\0\x01"), None);
        assert_eq!(parse(b"junk"), None);
    }

    #[test]
    fn entries_are_sized_by_the_flags_length_like_git() {
        // Review round 5: the name length in the flags said 13 while a NUL
        // followed `a.txt`; git skipped to the gitlink this parse missed.
        let flags_at = 40 + 20;
        let mut lying = vec![0u8; 24];
        lying.extend(0o100644u32.to_be_bytes());
        lying.extend([0u8; 12 + 20]);
        lying.extend(13u16.to_be_bytes());
        lying.extend(b"a.txt\0junkjun");
        lying.resize((flags_at + 2 + 13 + 8) & !7, 0);
        let bytes = index(&[lying, entry("sub", 0o160000)]);
        assert_eq!(parse(&bytes).map(|i| i.gitlink), Some(true));
        // An extended-flags entry in a v2 index is read too (git does).
        let mut extended = vec![0u8; 24];
        extended.extend(0o100644u32.to_be_bytes());
        extended.extend([0u8; 12 + 20]);
        extended.extend((0x4000u16 | 5).to_be_bytes());
        extended.extend([0u8; 2]);
        extended.extend(b"a.txt");
        extended.resize((flags_at + 4 + 5 + 8) & !7, 0);
        assert_eq!(parse(&index(&[extended, entry("b", 0o100644)])), CLEAN);
    }

    #[test]
    fn a_link_extension_marks_a_split_index() {
        let mut bytes = index(&[entry("a.txt", 0o100644)]);
        let checksum = bytes.split_off(bytes.len() - 20);
        bytes.extend(b"link");
        bytes.extend(20u32.to_be_bytes());
        bytes.extend([0u8; 20]);
        bytes.extend(checksum);
        assert_eq!(parse(&bytes).map(|i| i.split), Some(true));
        // Trailing bytes that are not a whole extension do not parse.
        let mut bad = index(&[entry("a.txt", 0o100644)]);
        bad.splice(bad.len() - 20..bad.len() - 20, [1u8, 2, 3]);
        assert_eq!(parse(&bad), None);
    }

    #[test]
    fn a_real_git_index_with_a_gitlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(status.status.success(), "{args:?}: {status:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(root.join("a.txt"), "a").unwrap();
        git(&["add", "a.txt"]);
        assert_eq!(refuse_gitlinks(&root.join(".git"), 20), Ok(()));
        let oid = "0123456789abcdef0123456789abcdef01234567";
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{oid},sub"),
        ]);
        assert_eq!(
            refuse_gitlinks(&root.join(".git"), 20),
            Err(fail("gitlink"))
        );
        // Review round 5: a renamed `SharedIndex.*` (APFS ignores case) hid
        // the split; the `link` extension in the main index does not.
        git(&["update-index", "--split-index"]);
        for entry in std::fs::read_dir(root.join(".git")).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if let Some(rest) = name.strip_prefix("sharedindex.") {
                let from = root.join(".git").join(&name);
                std::fs::rename(from, root.join(".git").join(format!("SharedIndex.{rest}")))
                    .unwrap();
            }
        }
        assert_eq!(
            refuse_gitlinks(&root.join(".git"), 20),
            Err(fail("split_index"))
        );
    }

    #[test]
    fn the_object_format_is_read_exactly() {
        assert_eq!(oid_width(None), Ok(20));
        for (raw, width) in [(" sha256", 32), (" sha1 ; c", 20), ("sha256\t# c", 32)] {
            assert_eq!(oid_width(Some(raw)), Ok(width), "{raw:?}");
        }
        for raw in ["", " SHA256", " \"sha256\"", " sha2\\56", " sha512"] {
            assert_eq!(oid_width(Some(raw)), Err(fail("object_format")), "{raw:?}");
        }
    }

    #[test]
    fn a_threaded_index_is_refused() {
        // Review round 6: with `index.threads`, git reads entries at the
        // `IEOT` offsets, not in the order walked here.
        for signature in [b"EOIE", b"IEOT"] {
            let mut bytes = index(&[entry("a.txt", 0o100644)]);
            let checksum = bytes.split_off(bytes.len() - 20);
            bytes.extend(signature);
            bytes.extend(4u32.to_be_bytes());
            bytes.extend([0u8; 4]);
            bytes.extend(checksum);
            assert_eq!(parse(&bytes).map(|i| i.threaded), Some(true));
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_stores_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("root");
        let outside = base.join("outside");
        for d in [&root, &outside] {
            std::fs::create_dir_all(d.join("objects")).unwrap();
            std::fs::create_dir_all(d.join("refs/heads")).unwrap();
        }
        assert_eq!(confine_home(&root, &root), Ok(()));
        assert!(confine_home(&outside, &root).is_err());
        std::fs::remove_dir(root.join("objects")).unwrap();
        std::os::unix::fs::symlink(outside.join("objects"), root.join("objects")).unwrap();
        assert!(confine_home(&root, &root).is_err());
        std::fs::remove_file(root.join("objects")).unwrap();
        std::fs::create_dir(root.join("objects")).unwrap();
        std::os::unix::fs::symlink(outside.join("refs/heads"), root.join("refs/x")).unwrap();
        assert!(confine_home(&root, &root).is_err());
    }
}
