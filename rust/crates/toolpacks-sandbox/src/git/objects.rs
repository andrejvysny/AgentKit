//! Object reads through hardened git: the object format, a revision's id,
//! a tree's recursive listing and blob bytes. Nothing is checked out.

use std::path::Path;

use agentkit_workspaces::{ObjectFormat, ObjectId, TreeEntry, TreeMode, blob_id};

use super::error::{GitFlowError, cut};
use super::run::{GitCall, HardenedGit};
use crate::ports::RepoEntry;

/// Most bytes one `ls-tree` may print: far above 50,000 entries of
/// average paths, small enough to hold in memory.
const LISTING_MAX_BYTES: usize = 128 * 1024 * 1024;
/// Most bytes one `cat-file --batch` may print: one file at the copy-in
/// limit plus headers.
pub(crate) const BATCH_MAX_BYTES: usize = 257 * 1024 * 1024;

/// The repository's object format.
pub(crate) async fn object_format(
    git: &HardenedGit,
    repo: &Path,
    filters: &[String],
) -> Result<ObjectFormat, GitFlowError> {
    let call = GitCall::new("rev-parse", &["rev-parse", "--show-object-format"]);
    let output = git.run(repo, filters, call).await?;
    if !output.success() {
        return Err(output.failed("rev-parse"));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    ObjectFormat::parse(text.trim()).ok_or_else(|| GitFlowError::GitFailed {
        command: "rev-parse",
        detail: format!("unknown object format {:?}", cut(&text)),
    })
}

/// The id `rev` names as an object of `kind` (`commit`, `tree`), or `None`
/// when it names none. `rev` is `HEAD` or an id the host parsed; it is
/// passed after `--end-of-options`.
pub(crate) async fn resolve(
    git: &HardenedGit,
    repo: &Path,
    filters: &[String],
    format: ObjectFormat,
    rev: &str,
    kind: &str,
) -> Result<Option<ObjectId>, GitFlowError> {
    let call = GitCall::new(
        "rev-parse",
        &["rev-parse", "--verify", "--quiet", "--end-of-options"],
    )
    .arg(format!("{rev}^{{{kind}}}"));
    let output = git.run(repo, filters, call).await?;
    if output.code == Some(1) && output.stdout.is_empty() {
        return Ok(None);
    }
    if !output.success() {
        // `--verify` of a missing object exits 128 on some versions.
        if output.code == Some(128) {
            return Ok(None);
        }
        return Err(output.failed("rev-parse"));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    ObjectId::parse(format, text.trim())
        .map(Some)
        .map_err(|error| GitFlowError::GitFailed {
            command: "rev-parse",
            detail: format!("not an object id: {error}"),
        })
}

/// Every entry below `tree_ish` (`ls-tree -r -z -l --full-tree`), with
/// blob sizes. An entry type the copy-in does not know, a path that is not
/// UTF-8, or a record outside the grammar refuses the listing.
pub(crate) async fn list_tree(
    git: &HardenedGit,
    repo: &Path,
    filters: &[String],
    format: ObjectFormat,
    tree_ish: &ObjectId,
) -> Result<Vec<RepoEntry>, GitFlowError> {
    let call = GitCall::new(
        "ls-tree",
        &[
            "ls-tree",
            "-r",
            "-z",
            "-l",
            "--full-tree",
            "--end-of-options",
        ],
    )
    .arg(tree_ish.as_str())
    .max_stdout(LISTING_MAX_BYTES);
    let output = git.run(repo, filters, call).await?;
    if !output.success() {
        return Err(output.failed("ls-tree"));
    }
    parse_listing(format, &output.stdout)
}

fn parse_listing(format: ObjectFormat, bytes: &[u8]) -> Result<Vec<RepoEntry>, GitFlowError> {
    let grammar = |detail: &str| GitFlowError::GitFailed {
        command: "ls-tree",
        detail: detail.to_owned(),
    };
    let mut entries = Vec::new();
    if bytes.is_empty() {
        return Ok(entries);
    }
    let Some(body) = bytes.strip_suffix(b"\0") else {
        return Err(grammar("the listing does not end with NUL"));
    };
    for record in body.split(|b| *b == 0) {
        let tab = record
            .iter()
            .position(|b| *b == b'\t')
            .ok_or_else(|| grammar("a record has no TAB"))?;
        let (head, path) = (&record[..tab], &record[tab + 1..]);
        let head = std::str::from_utf8(head).map_err(|_| grammar("a record head is not UTF-8"))?;
        let path = std::str::from_utf8(path).map_err(|_| GitFlowError::CloneRefused {
            path: agentkit_workspaces::escape_path(&String::from_utf8_lossy(path)),
            detail: "the path is not UTF-8".to_owned(),
        })?;
        let fields: Vec<&str> = head.split(' ').filter(|f| !f.is_empty()).collect();
        let [mode, kind, oid, size] = fields[..] else {
            return Err(grammar("a record head is not mode, type, id and size"));
        };
        let mode = TreeMode::parse(mode).ok_or_else(|| GitFlowError::CloneRefused {
            path: agentkit_workspaces::escape_path(path),
            detail: format!("tree entry mode {mode} is not a file, link or gitlink"),
        })?;
        let expected_kind = if mode == TreeMode::Gitlink {
            "commit"
        } else {
            "blob"
        };
        if kind != expected_kind {
            return Err(grammar("an entry's type does not match its mode"));
        }
        let oid =
            ObjectId::parse(format, oid).map_err(|_| grammar("an entry id is not full hex"))?;
        let size = match (mode, size) {
            (TreeMode::Gitlink, "-") => None,
            (TreeMode::Gitlink, _) => return Err(grammar("a gitlink has a size")),
            (_, size) => Some(
                size.parse::<u64>()
                    .ok()
                    .filter(|_| size.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or_else(|| grammar("a blob size is not decimal"))?,
            ),
        };
        entries.push(RepoEntry {
            entry: TreeEntry {
                mode,
                path: path.to_owned(),
                oid,
            },
            size,
        });
    }
    Ok(entries)
}

/// The bytes of `ids` from `cat-file --batch`. Its stdin carries only the
/// host-written ids, one per line. Every answer must be a blob of the
/// asked id whose bytes hash to that id.
pub(crate) async fn blobs(
    git: &HardenedGit,
    repo: &Path,
    filters: &[String],
    format: ObjectFormat,
    ids: &[ObjectId],
) -> Result<Vec<Vec<u8>>, GitFlowError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = Vec::new();
    for id in ids {
        if id.format() != format {
            return Err(GitFlowError::GitFailed {
                command: "cat-file",
                detail: "an id of another object format".to_owned(),
            });
        }
        input.extend_from_slice(id.as_str().as_bytes());
        input.push(b'\n');
    }
    let call = GitCall::new("cat-file", &["cat-file", "--batch"])
        .stdin(input)
        .max_stdout(BATCH_MAX_BYTES);
    let output = git.run(repo, filters, call).await?;
    if !output.success() {
        return Err(output.failed("cat-file"));
    }
    parse_batch(format, ids, &output.stdout)
}

fn parse_batch(
    format: ObjectFormat,
    ids: &[ObjectId],
    mut bytes: &[u8],
) -> Result<Vec<Vec<u8>>, GitFlowError> {
    let grammar = |detail: String| GitFlowError::GitFailed {
        command: "cat-file",
        detail,
    };
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let newline = bytes
            .iter()
            .position(|b| *b == b'\n')
            .ok_or_else(|| grammar("an answer has no header".to_owned()))?;
        let header = std::str::from_utf8(&bytes[..newline])
            .map_err(|_| grammar("a header is not UTF-8".to_owned()))?;
        bytes = &bytes[newline + 1..];
        let fields: Vec<&str> = header.split(' ').collect();
        match fields[..] {
            [answered, "missing"] if answered == id.as_str() => {
                return Err(GitFlowError::CloneBaseMissing {
                    detail: format!("blob {id} is missing from the repository"),
                });
            }
            [answered, "blob", size] if answered == id.as_str() => {
                let size: usize = size
                    .parse()
                    .map_err(|_| grammar(format!("blob {id} has no decimal size")))?;
                if bytes.len() < size + 1 || bytes[size] != b'\n' {
                    return Err(grammar(format!("blob {id} is cut")));
                }
                let blob = bytes[..size].to_vec();
                bytes = &bytes[size + 1..];
                if blob_id(format, &blob) != *id {
                    return Err(grammar(format!("blob {id} does not hash to its id")));
                }
                out.push(blob);
            }
            _ => return Err(grammar(format!("unexpected answer {:?}", cut(header)))),
        }
    }
    if !bytes.is_empty() {
        return Err(grammar("bytes after the last answer".to_owned()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "ce013625030ba8dba906f756967f9e9ca394464a";

    #[test]
    fn a_listing_parses_modes_sizes_and_gitlinks() {
        let text = format!(
            "100644 blob {A}       6\ta b.txt\0100755 blob {A}       6\tbin/x\0\
             120000 blob {A}       6\tlink\0160000 commit {A}       -\tsub\0"
        );
        let entries = parse_listing(ObjectFormat::Sha1, text.as_bytes()).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].entry.path, "a b.txt");
        assert_eq!(entries[0].size, Some(6));
        assert_eq!(entries[1].entry.mode, TreeMode::Executable);
        assert_eq!(entries[2].entry.mode, TreeMode::Symlink);
        assert_eq!(entries[3].entry.mode, TreeMode::Gitlink);
        assert_eq!(entries[3].size, None);
    }

    #[test]
    fn a_listing_outside_the_grammar_is_refused() {
        for bad in [
            format!("100644 blob {A} 6\tx"),
            format!("100644 blob {A} 6 x\0"),
            format!("100644 commit {A} 6\tx\0"),
            format!("160000 commit {A} 6\tx\0"),
            format!("100644 blob {A} +6\tx\0"),
            "100644 blob abc 6\tx\0".to_owned(),
        ] {
            assert!(
                parse_listing(ObjectFormat::Sha1, bad.as_bytes()).is_err(),
                "{bad:?}"
            );
        }
        let mode = format!("100664 blob {A} 6\tx\0");
        assert!(matches!(
            parse_listing(ObjectFormat::Sha1, mode.as_bytes()),
            Err(GitFlowError::CloneRefused { .. })
        ));
    }

    #[test]
    fn a_batch_answer_must_hash_to_its_id() {
        let id = ObjectId::parse(ObjectFormat::Sha1, A).unwrap();
        let good = format!("{A} blob 6\nhello\n\n");
        assert_eq!(
            parse_batch(
                ObjectFormat::Sha1,
                std::slice::from_ref(&id),
                good.as_bytes()
            )
            .unwrap(),
            vec![b"hello\n".to_vec()]
        );
        let forged = format!("{A} blob 6\nHELLO\n\n");
        assert!(
            parse_batch(
                ObjectFormat::Sha1,
                std::slice::from_ref(&id),
                forged.as_bytes()
            )
            .is_err()
        );
        let missing = format!("{A} missing\n");
        assert!(matches!(
            parse_batch(
                ObjectFormat::Sha1,
                std::slice::from_ref(&id),
                missing.as_bytes()
            ),
            Err(GitFlowError::CloneBaseMissing { .. })
        ));
        let tree = format!("{A} tree 6\nhello\n\n");
        assert!(
            parse_batch(
                ObjectFormat::Sha1,
                std::slice::from_ref(&id),
                tree.as_bytes()
            )
            .is_err()
        );
    }
}
