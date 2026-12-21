//! One pass over the patch: each `diff --git` section's headers, names and
//! content, checked on its own. Rules that span sections are in `check`.

use crate::git::{ObjectFormat, ObjectId, RepoPathRefusal, TreeMode, check_repo_path};

use super::binary::{self, Block};
use super::lines::Lines;
use super::quote::{unquote_prefix, unquote_whole};
use super::{
    PATCH_MAX_FILES, PatchChange, PatchContent, PatchFile, PatchFlag, PatchRefusalReason, Refuse,
    grammar, refusal, too_large,
};

/// The headers git writes between `diff --git` and the content.
#[derive(Default)]
struct Headers {
    old_mode: Option<TreeMode>,
    new_mode: Option<TreeMode>,
    deleted: Option<TreeMode>,
    new_file: Option<TreeMode>,
    index: Option<Index>,
}

struct Index {
    old: ObjectId,
    new: ObjectId,
    mode: Option<TreeMode>,
}

/// Names on the `---` and `+++` lines (`None` is `/dev/null`).
struct Sides {
    minus: Option<String>,
    plus: Option<String>,
}

/// Every section of `bytes`, each checked on its own.
pub(super) fn sections(bytes: &[u8], format: ObjectFormat) -> Result<Vec<PatchFile>, Refuse> {
    let mut lines = Lines::split(bytes)
        .ok_or_else(|| grammar("", "the last line does not end with a newline"))?;
    let mut files = Vec::new();
    // Bound the old and new trees independently. Both sides of a
    // reversible patch can contain inflated literals or delta results.
    let mut remaining_old = super::PATCH_BINARY_MAX_BYTES;
    let mut remaining_new = super::PATCH_BINARY_MAX_BYTES;
    while let Some(line) = lines.next() {
        if line.starts_with(b"diff --cc ") || line.starts_with(b"diff --combined ") {
            return Err(grammar("", "combined diffs are refused"));
        }
        let rest = line
            .strip_prefix(b"diff --git ")
            .ok_or_else(|| grammar("", "expected a `diff --git` line"))?;
        if files.len() == PATCH_MAX_FILES {
            return Err(too_large("", "the patch changes more than 10,000 files"));
        }
        let path = diff_git_path(rest)?;
        let headers = headers(&mut lines, &path, format)?;
        let (sides, content) = content(&mut lines, &path)?;
        if let PatchContent::Binary { old_size, new_size } = &content {
            for (remaining, size) in [
                (&mut remaining_old, old_size),
                (&mut remaining_new, new_size),
            ] {
                *remaining = remaining
                    .checked_sub(size.unwrap_or_default())
                    .ok_or_else(|| too_large(&path, "binary results exceed 64 MiB in aggregate"))?;
            }
        }
        files.push(file(path, headers, sides, content)?);
    }
    debug_assert!(lines.done());
    Ok(files)
}

/// A path's own rules, mapped onto the refusal reasons.
fn checked(bytes: Vec<u8>) -> Result<String, Refuse> {
    let path = String::from_utf8(bytes).map_err(|error| {
        let lossy = String::from_utf8_lossy(error.as_bytes()).into_owned();
        refusal(
            PatchRefusalReason::PathEscape,
            &lossy,
            "the path is not UTF-8",
        )
    })?;
    match check_repo_path(&path) {
        Ok(()) => Ok(path),
        Err(RepoPathRefusal::GitDir) => Err(refusal(
            PatchRefusalReason::GitDir,
            &path,
            "a part of the path names the git directory",
        )),
        Err(other) => Err(refusal(
            PatchRefusalReason::PathEscape,
            &path,
            &other.to_string(),
        )),
    }
}

/// `name` without its `a/` or `b/` prefix, checked.
fn prefixed(name: Vec<u8>, prefix: &[u8]) -> Result<String, Refuse> {
    let Some(path) = name.strip_prefix(prefix) else {
        let shown = String::from_utf8_lossy(&name).into_owned();
        return Err(grammar(&shown, "a name lacks its `a/` or `b/` prefix"));
    };
    checked(path.to_vec())
}

/// The one path of a `diff --git a/X b/X` line. Both names must be the
/// same path after unquoting.
fn diff_git_path(rest: &[u8]) -> Result<String, Refuse> {
    let (a, b) = if rest.starts_with(b"\"") {
        let (a, after) =
            unquote_prefix(rest).ok_or_else(|| grammar("", "a malformed quoted name"))?;
        let after = after
            .strip_prefix(b" ")
            .ok_or_else(|| grammar("", "a malformed `diff --git` line"))?;
        let b = if after.starts_with(b"\"") {
            unquote_whole(after).ok_or_else(|| grammar("", "a malformed quoted name"))?
        } else {
            after.to_vec()
        };
        (a, b)
    } else {
        // Unquoted names may hold spaces; both are the same path, so the
        // line is `a/P b/P` and splits in the middle.
        let mid = rest.len() / 2;
        if rest.len().is_multiple_of(2) || rest[mid] != b' ' {
            let shown = String::from_utf8_lossy(rest).into_owned();
            return Err(grammar(&shown, "the `diff --git` names disagree"));
        }
        (rest[..mid].to_vec(), rest[mid + 1..].to_vec())
    };
    let a = prefixed(a, b"a/")?;
    let b = prefixed(b, b"b/")?;
    if a != b {
        return Err(grammar(&b, "the `diff --git` names disagree"));
    }
    Ok(a)
}

/// A mode header's value: only `100644` and `100755` pass.
fn mode(text: &[u8], path: &str) -> Result<TreeMode, Refuse> {
    match std::str::from_utf8(text).ok().and_then(TreeMode::parse) {
        Some(mode @ (TreeMode::Regular | TreeMode::Executable)) => Ok(mode),
        Some(TreeMode::Symlink) => Err(refusal(
            PatchRefusalReason::Symlink,
            path,
            "symlinks are refused",
        )),
        Some(TreeMode::Gitlink) => Err(refusal(
            PatchRefusalReason::Gitlink,
            path,
            "gitlinks are refused",
        )),
        None => Err(refusal(
            PatchRefusalReason::Mode,
            path,
            "only modes 100644 and 100755 are accepted",
        )),
    }
}

fn index(text: &[u8], path: &str, format: ObjectFormat) -> Result<Index, Refuse> {
    let bad_ids = || {
        grammar(
            path,
            "index ids are not full-length hex of the object format",
        )
    };
    let text = std::str::from_utf8(text).map_err(|_| bad_ids())?;
    let (ids, mode_text) = match text.split_once(' ') {
        Some((ids, mode)) => (ids, Some(mode)),
        None => (text, None),
    };
    let (old, new) = ids.split_once("..").ok_or_else(bad_ids)?;
    let old = ObjectId::parse(format, old).map_err(|_| bad_ids())?;
    let new = ObjectId::parse(format, new).map_err(|_| bad_ids())?;
    let mode = mode_text.map(|m| mode(m.as_bytes(), path)).transpose()?;
    Ok(Index { old, new, mode })
}

const REFUSED_HEADERS: [&[u8]; 6] = [
    b"similarity index ",
    b"dissimilarity index ",
    b"rename from ",
    b"rename to ",
    b"copy from ",
    b"copy to ",
];

fn headers(lines: &mut Lines<'_>, path: &str, format: ObjectFormat) -> Result<Headers, Refuse> {
    let mut h = Headers::default();
    let twice = || grammar(path, "a header appears twice");
    while let Some(line) = lines.peek() {
        if REFUSED_HEADERS
            .iter()
            .any(|header| line.starts_with(header))
        {
            return Err(grammar(
                path,
                "rename, copy and similarity headers are refused",
            ));
        }
        if let Some(value) = line.strip_prefix(b"old mode ") {
            if h.old_mode.replace(mode(value, path)?).is_some() {
                return Err(twice());
            }
        } else if let Some(value) = line.strip_prefix(b"new mode ") {
            if h.new_mode.replace(mode(value, path)?).is_some() {
                return Err(twice());
            }
        } else if let Some(value) = line.strip_prefix(b"deleted file mode ") {
            if h.deleted.replace(mode(value, path)?).is_some() {
                return Err(twice());
            }
        } else if let Some(value) = line.strip_prefix(b"new file mode ") {
            if h.new_file.replace(mode(value, path)?).is_some() {
                return Err(twice());
            }
        } else if let Some(value) = line.strip_prefix(b"index ") {
            if h.index.replace(index(value, path, format)?).is_some() {
                return Err(twice());
            }
        } else {
            break;
        }
        lines.next();
    }
    Ok(h)
}

/// A `---` or `+++` name: `/dev/null`, or the prefixed path (git appends
/// a tab to an unquoted name that holds a space).
fn side(rest: &[u8], prefix: &[u8]) -> Result<Option<String>, Refuse> {
    if rest == b"/dev/null" {
        return Ok(None);
    }
    let name = if rest.starts_with(b"\"") {
        unquote_whole(rest).ok_or_else(|| grammar("", "a malformed quoted name"))?
    } else {
        rest.strip_suffix(b"\t").unwrap_or(rest).to_vec()
    };
    prefixed(name, prefix).map(Some)
}

fn content(lines: &mut Lines<'_>, path: &str) -> Result<(Option<Sides>, PatchContent), Refuse> {
    let Some(line) = lines.peek() else {
        return Ok((None, PatchContent::None));
    };
    if let Some(rest) = line.strip_prefix(b"--- ") {
        lines.next();
        let minus = side(rest, b"a/")?;
        let plus_line = lines
            .next()
            .ok_or_else(|| grammar(path, "a `---` line without its `+++` line"))?;
        let rest = plus_line
            .strip_prefix(b"+++ ")
            .ok_or_else(|| grammar(path, "a `---` line without its `+++` line"))?;
        let plus = side(rest, b"b/")?;
        let (added, removed) = hunks(lines, path)?;
        return Ok((
            Some(Sides { minus, plus }),
            PatchContent::Text { added, removed },
        ));
    }
    if line == b"GIT binary patch" {
        lines.next();
        let (forward, reverse) = binary::parse(lines, path)?;
        let size = |block: Option<Block>| match block {
            Some(Block::Literal(size) | Block::Delta(size)) => Some(size),
            None => None,
        };
        return Ok((
            None,
            PatchContent::Binary {
                old_size: size(reverse),
                new_size: size(Some(forward)),
            },
        ));
    }
    if line.starts_with(b"Binary files ") {
        return Err(grammar(path, "a binary change without data"));
    }
    Ok((None, PatchContent::None))
}

/// `-A[,B]` or `+A[,B]`: the line count (`B`, or 1 without a comma).
fn range(text: &[u8], sign: u8) -> Option<u64> {
    let text = text.strip_prefix(&[sign])?;
    match text.iter().position(|b| *b == b',') {
        Some(comma) => {
            binary::decimal(&text[..comma])?;
            binary::decimal(&text[comma + 1..])
        }
        None => binary::decimal(text).map(|_| 1),
    }
}

/// `@@ -A[,B] +C[,D] @@[ section]`: the old and new line counts.
fn hunk_header(line: &[u8]) -> Option<(u64, u64)> {
    let rest = line.strip_prefix(b"@@ ")?;
    let mut parts = rest.splitn(3, |b| *b == b' ');
    let old = range(parts.next()?, b'-')?;
    let new = range(parts.next()?, b'+')?;
    let tail = parts.next()?;
    (tail == b"@@" || tail.starts_with(b"@@ ")).then_some((old, new))
}

/// At least one hunk; each takes exactly the lines its header counts.
fn hunks(lines: &mut Lines<'_>, path: &str) -> Result<(u64, u64), Refuse> {
    let bad = |detail: &str| grammar(path, detail);
    let (mut added, mut removed, mut count) = (0u64, 0u64, 0usize);
    while let Some(line) = lines.peek().filter(|line| line.starts_with(b"@@ ")) {
        lines.next();
        let (mut old, mut new) = hunk_header(line).ok_or_else(|| bad("a malformed hunk header"))?;
        let mut after_line = false;
        while old > 0 || new > 0 {
            let line = lines.next().ok_or_else(|| bad("a hunk ends early"))?;
            match line.first() {
                None | Some(b' ') => {
                    old = old
                        .checked_sub(1)
                        .ok_or_else(|| bad("a hunk has extra lines"))?;
                    new = new
                        .checked_sub(1)
                        .ok_or_else(|| bad("a hunk has extra lines"))?;
                }
                Some(b'-') => {
                    old = old
                        .checked_sub(1)
                        .ok_or_else(|| bad("a hunk has extra lines"))?;
                    removed += 1;
                }
                Some(b'+') => {
                    new = new
                        .checked_sub(1)
                        .ok_or_else(|| bad("a hunk has extra lines"))?;
                    added += 1;
                }
                Some(b'\\') if after_line && line.starts_with(b"\\ ") => {
                    after_line = false;
                    continue;
                }
                Some(_) => return Err(bad("a hunk line has no `+`, `-` or space")),
            }
            after_line = true;
        }
        if after_line && lines.peek().is_some_and(|l| l.starts_with(b"\\ ")) {
            lines.next();
        }
        count += 1;
    }
    if count == 0 {
        return Err(bad("a text change without hunks"));
    }
    Ok((added, removed))
}

/// The section's change, modes and names, consistent with each other.
fn file(
    path: String,
    h: Headers,
    sides: Option<Sides>,
    content: PatchContent,
) -> Result<PatchFile, Refuse> {
    let bad = |detail: &str| grammar(&path, detail);
    let change = match (h.new_file, h.deleted) {
        (Some(_), None) => PatchChange::Added,
        (None, Some(_)) => PatchChange::Deleted,
        (None, None) => PatchChange::Modified,
        (Some(_), Some(_)) => return Err(bad("a file both added and deleted")),
    };
    if change != PatchChange::Modified && (h.old_mode.is_some() || h.new_mode.is_some()) {
        return Err(bad("a mode change on an added or deleted file"));
    }
    if h.old_mode.is_some() != h.new_mode.is_some() {
        return Err(bad("`old mode` and `new mode` come together"));
    }
    let mode_change = h.old_mode.is_some();
    let has_content = content != PatchContent::None;
    let index = match (&h.index, change) {
        (None, PatchChange::Modified) if mode_change && !has_content => None,
        (None, _) => return Err(bad("a content change without an `index` line")),
        (Some(index), _) => Some(index),
    };
    if let Some(index) = index {
        let zero_ok = match change {
            PatchChange::Added => index.old.is_zero() && !index.new.is_zero(),
            PatchChange::Deleted => !index.old.is_zero() && index.new.is_zero(),
            PatchChange::Modified => !index.old.is_zero() && !index.new.is_zero(),
        };
        if !zero_ok {
            return Err(bad("the `index` ids do not fit the change"));
        }
        let mode_ok = match change {
            PatchChange::Modified if !mode_change => index.mode.is_some(),
            _ => index.mode.is_none(),
        };
        if !mode_ok {
            return Err(bad("the `index` line's mode does not fit the change"));
        }
        if change == PatchChange::Modified && !has_content {
            return Err(bad("an `index` line without content"));
        }
    }
    if let Some(sides) = &sides {
        let (minus, plus) = match change {
            PatchChange::Added => (None, Some(&path)),
            PatchChange::Deleted => (Some(&path), None),
            PatchChange::Modified => (Some(&path), Some(&path)),
        };
        if sides.minus.as_ref() != minus || sides.plus.as_ref() != plus {
            return Err(bad("the `---` or `+++` name disagrees with the section"));
        }
    }
    let index_mode = index.and_then(|index| index.mode);
    let (old_mode, new_mode) = match change {
        PatchChange::Added => (None, h.new_file),
        PatchChange::Deleted => (h.deleted, None),
        PatchChange::Modified => (h.old_mode.or(index_mode), h.new_mode.or(index_mode)),
    };
    let flags = flags(&path, old_mode, new_mode, change);
    Ok(PatchFile {
        path,
        change,
        old_mode,
        new_mode,
        content,
        flags,
    })
}

fn flags(
    path: &str,
    old_mode: Option<TreeMode>,
    new_mode: Option<TreeMode>,
    change: PatchChange,
) -> Vec<PatchFlag> {
    let folded = path.to_ascii_lowercase();
    let parts: Vec<&str> = folded.split('/').collect();
    let leaf = parts.last().copied().unwrap_or("");
    let dirs = &parts[..parts.len().saturating_sub(1)];
    let mut flags = Vec::new();
    if matches!(leaf, ".gitmodules" | ".gitattributes") {
        flags.push(PatchFlag::GitMetadata);
    }
    if dirs.iter().any(|dir| {
        matches!(
            *dir,
            ".github" | ".husky" | ".claude" | ".gitlab" | ".vscode" | ".cargo" | ".devcontainer"
        )
    }) || matches!(
        leaf,
        "package.json"
            | "makefile"
            | "gnumakefile"
            | "build.rs"
            | ".gitlab-ci.yml"
            | "setup.py"
            | "pyproject.toml"
            | ".npmrc"
    ) {
        flags.push(PatchFlag::Automation);
    }
    if matches!(leaf, "claude.md" | "agents.md" | ".mcp.json" | ".envrc") {
        flags.push(PatchFlag::AgentInstructions);
    }
    if change != PatchChange::Deleted
        && new_mode == Some(TreeMode::Executable)
        && old_mode != Some(TreeMode::Executable)
    {
        flags.push(PatchFlag::BecomesExecutable);
    }
    flags
}
