//! Path rules for repository paths (ADR 0050 §5, "Refused paths"), shared
//! by the copy-in check of host tree entries (§4) and the patch validator.
//! Pure: no file system call.

use unicode_normalization::UnicodeNormalization;

/// Longest repository path in bytes.
pub const REPO_PATH_MAX_BYTES: usize = 4096;
/// Longest part of a repository path in bytes.
pub const REPO_PATH_PART_MAX_BYTES: usize = 255;

/// Why a repository path is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum RepoPathRefusal {
    /// The path is empty.
    #[error("the path is empty")]
    Empty,
    /// The path starts with `/`.
    #[error("the path is absolute")]
    Absolute,
    /// The path contains a NUL.
    #[error("the path contains a NUL")]
    Nul,
    /// The path contains a backslash.
    #[error("the path contains a backslash")]
    Backslash,
    /// A part is empty, `.` or `..`.
    #[error("the path has an empty, `.` or `..` part")]
    DotPart,
    /// Longer than [`REPO_PATH_MAX_BYTES`], or a part longer than
    /// [`REPO_PATH_PART_MAX_BYTES`].
    #[error("the path or one of its parts is too long")]
    TooLong,
    /// A part names `.git` in a spelling some file system resolves to it.
    #[error("a part of the path names the git directory")]
    GitDir,
}

impl RepoPathRefusal {
    /// True for [`RepoPathRefusal::GitDir`]; every other refusal is an
    /// escape.
    pub fn is_git_dir(self) -> bool {
        self == RepoPathRefusal::GitDir
    }
}

/// Check one `/`-separated repository path (already C-unquoted, so an
/// escape cannot hide a refused name).
pub fn check_repo_path(path: &str) -> Result<(), RepoPathRefusal> {
    if path.is_empty() {
        return Err(RepoPathRefusal::Empty);
    }
    if path.starts_with('/') {
        return Err(RepoPathRefusal::Absolute);
    }
    if path.contains('\0') {
        return Err(RepoPathRefusal::Nul);
    }
    if path.contains('\\') {
        return Err(RepoPathRefusal::Backslash);
    }
    if path.len() > REPO_PATH_MAX_BYTES {
        return Err(RepoPathRefusal::TooLong);
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(RepoPathRefusal::DotPart);
        }
        if part.len() > REPO_PATH_PART_MAX_BYTES {
            return Err(RepoPathRefusal::TooLong);
        }
        if names_git_dir(part) {
            return Err(RepoPathRefusal::GitDir);
        }
    }
    Ok(())
}

/// Code points HFS+ ignores when it compares names (git's own `.git`
/// check skips the same ones): zero-width joiners, directional marks and
/// the byte-order mark.
fn hfs_ignored(c: char) -> bool {
    matches!(c,
        '\u{200C}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{206A}'..='\u{206F}'
            | '\u{FEFF}')
}

/// Combining diacritical marks. Stripped only by the `.git` check, beyond
/// the ADR's rule: refusing `.gi\u{0307}t` costs nothing.
fn combining(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}')
}

/// The comparison form of one part: NFD, without HFS+-ignored code points,
/// lower-cased, recomposed (NFC), without trailing dots and spaces (which
/// Windows drops).
pub(crate) fn fold_part(part: &str) -> String {
    let lowered: String = part
        .nfd()
        .filter(|c| !hfs_ignored(*c))
        .flat_map(char::to_lowercase)
        .collect();
    let composed: String = lowered.nfc().collect();
    composed.trim_end_matches(['.', ' ']).to_owned()
}

/// The comparison form of a whole path, for collisions on case- or
/// normalization-insensitive checkouts.
pub(crate) fn fold_path(path: &str) -> String {
    path.split('/').map(fold_part).collect::<Vec<_>>().join("/")
}

/// True when `part` names `.git` after case folding, NFC/NFD, removal of
/// HFS+-ignored code points and combining marks, and removal of trailing
/// dots and spaces; also the NTFS short name `git~1`, and either followed
/// by an NTFS stream suffix (`.git::$INDEX_ALLOCATION`).
pub(crate) fn names_git_dir(part: &str) -> bool {
    let stripped: String = part
        .nfd()
        .filter(|c| !hfs_ignored(*c) && !combining(*c))
        .collect();
    let folded = fold_part(&stripped);
    let stem = folded.split(':').next().unwrap_or("");
    let stem = stem.trim_end_matches(['.', ' ']);
    matches!(stem, ".git" | "git~1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_dir_spellings_are_refused() {
        for path in [
            ".git/config",
            "sub/.git/hooks/post-checkout",
            ".GIT/config",
            ".git./x",
            ".Git /x",
            "git~1/config",
            "GIT~1/config",
            ".g\u{200C}it/config",
            "\u{FEFF}.git/x",
            ".gi\u{0307}t/x",
            ".git::$INDEX_ALLOCATION/x",
            "a/.git",
        ] {
            assert_eq!(
                check_repo_path(path),
                Err(RepoPathRefusal::GitDir),
                "{path:?}"
            );
        }
    }

    #[test]
    fn escapes_are_refused() {
        assert_eq!(check_repo_path(""), Err(RepoPathRefusal::Empty));
        assert_eq!(
            check_repo_path("/etc/passwd"),
            Err(RepoPathRefusal::Absolute)
        );
        assert_eq!(check_repo_path("../x"), Err(RepoPathRefusal::DotPart));
        assert_eq!(check_repo_path("a/../../x"), Err(RepoPathRefusal::DotPart));
        assert_eq!(check_repo_path("a//b"), Err(RepoPathRefusal::DotPart));
        assert_eq!(check_repo_path("a/./b"), Err(RepoPathRefusal::DotPart));
        assert_eq!(check_repo_path("a\\b"), Err(RepoPathRefusal::Backslash));
        assert_eq!(check_repo_path("a\0b"), Err(RepoPathRefusal::Nul));
        assert_eq!(
            check_repo_path(&"a".repeat(256)),
            Err(RepoPathRefusal::TooLong)
        );
        let long = vec!["a".repeat(200); 21].join("/");
        assert_eq!(check_repo_path(&long), Err(RepoPathRefusal::TooLong));
    }

    #[test]
    fn ordinary_names_pass() {
        for path in [
            "README.md",
            ".github/workflows/ci.yml",
            ".gitignore",
            ".gitattributes",
            "src/git/mod.rs",
            "caf\u{e9}.txt",
            "gitx/.gitkeep",
        ] {
            assert_eq!(check_repo_path(path), Ok(()), "{path:?}");
        }
    }

    #[test]
    fn folding_matches_case_and_normal_forms() {
        assert_eq!(fold_path("README.md"), fold_path("readme.md"));
        assert_eq!(fold_path("caf\u{e9}"), fold_path("cafe\u{301}"));
        assert_eq!(fold_path("a.txt."), fold_path("a.txt"));
        assert_ne!(fold_path("a"), fold_path("b"));
    }
}
