//! The git export validator (ADR 0050 §5, "Validation on the host"): a
//! pure parser of the patch a guest produced. It runs no git, no process
//! and no file system call, and accepts a closed grammar: `diff --git`
//! sections with `index`, `new file mode`, `deleted file mode`,
//! `old mode` / `new mode`, text hunks and `GIT binary patch` literal or
//! delta blocks. Everything else is refused with a closed
//! [`PatchRefusalReason`].
//!
//! The guest's git, config and hooks are the guest's: the patch is
//! untrusted data. Paths are C-unquoted before any rule runs, names in one
//! section must agree, modes are limited to `100644` and `100755`, no path
//! may name `.git` in any spelling, lie below a symlink or at or below a
//! gitlink of the export base, or collide with another path on a case- or
//! normalization-insensitive checkout.

mod binary;
mod check;
mod lines;
mod parse;
mod quote;

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::git::{ObjectFormat, TreeEntry, TreeMode, fold_path};

pub use quote::escape_path;

/// Largest patch: 64 MiB (`EXPORT_FILE_MAX_BYTES`).
pub const PATCH_MAX_BYTES: u64 = crate::limits::EXPORT_FILE_MAX_BYTES;
/// Most files in one patch.
pub const PATCH_MAX_FILES: usize = 10_000;
/// Largest size a binary block may state: 64 MiB.
pub const PATCH_BINARY_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Why a patch is refused (`patch_refused`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchRefusalReason {
    /// A path names `.git` in some spelling.
    GitDir,
    /// A symlink mode, or a path below a symlink of the base.
    Symlink,
    /// A gitlink mode, or a path at or below a gitlink of the base.
    Gitlink,
    /// An absolute, empty, `.`/`..`, NUL, backslash, non-UTF-8 or too long
    /// path.
    PathEscape,
    /// Two paths that are one file on some checkout, or one path a
    /// directory prefix of another.
    PathCollision,
    /// A mode other than `100644` and `100755`.
    Mode,
    /// Over 64 MiB, over 10,000 files, or a binary block whose stated or
    /// delta-header result is over 64 MiB.
    TooLarge,
    /// Anything outside the closed grammar.
    Grammar,
}

impl PatchRefusalReason {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            PatchRefusalReason::GitDir => "git_dir",
            PatchRefusalReason::Symlink => "symlink",
            PatchRefusalReason::Gitlink => "gitlink",
            PatchRefusalReason::PathEscape => "path_escape",
            PatchRefusalReason::PathCollision => "path_collision",
            PatchRefusalReason::Mode => "mode",
            PatchRefusalReason::TooLarge => "too_large",
            PatchRefusalReason::Grammar => "grammar",
        }
    }
}

/// A refused patch: the reason, the offending path (escaped for display)
/// when one is known, and a fixed description.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("patch refused ({}): {detail}{}", reason.as_str(), path.as_ref().map(|p| format!(" at {p}")).unwrap_or_default())]
pub struct PatchRefusal {
    /// The closed reason.
    pub reason: PatchRefusalReason,
    /// The offending path, escaped.
    pub path: Option<String>,
    /// What is wrong, for people.
    pub detail: String,
}

impl PatchRefusal {
    /// The tool result code.
    pub fn code(&self) -> &'static str {
        "patch_refused"
    }
}

type Refuse = PatchRefusal;

fn refusal(reason: PatchRefusalReason, path: &str, detail: &str) -> Refuse {
    PatchRefusal {
        reason,
        path: (!path.is_empty()).then(|| escape_path(path)),
        detail: detail.to_owned(),
    }
}

fn grammar(path: &str, detail: &str) -> Refuse {
    refusal(PatchRefusalReason::Grammar, path, detail)
}

fn too_large(path: &str, detail: &str) -> Refuse {
    refusal(PatchRefusalReason::TooLarge, path, detail)
}

/// What the validator knows of the export base, from the host's own
/// listing of the session's host base (never from the guest).
#[derive(Debug, Clone)]
pub struct PatchBase {
    format: ObjectFormat,
    symlinks: BTreeSet<String>,
    gitlinks: BTreeSet<String>,
    folded: HashMap<String, BTreeSet<String>>,
}

impl PatchBase {
    /// The base of `entries` (the host's `ls-tree -r` of the session base).
    pub fn new(format: ObjectFormat, entries: &[TreeEntry]) -> Self {
        let mut base = Self {
            format,
            symlinks: BTreeSet::new(),
            gitlinks: BTreeSet::new(),
            folded: HashMap::new(),
        };
        for entry in entries {
            match entry.mode {
                TreeMode::Symlink => {
                    base.symlinks.insert(entry.path.clone());
                }
                TreeMode::Gitlink => {
                    base.gitlinks.insert(entry.path.clone());
                }
                TreeMode::Regular | TreeMode::Executable => {}
            }
            base.folded
                .entry(fold_path(&entry.path))
                .or_default()
                .insert(entry.path.clone());
        }
        base
    }

    /// The object format ids in the patch must have.
    pub fn format(&self) -> ObjectFormat {
        self.format
    }
}

/// What a section does to its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchChange {
    /// A new file.
    Added,
    /// A removed file.
    Deleted,
    /// Content or mode changed.
    Modified,
}

/// The content change of one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PatchContent {
    /// No content change (a mode change, or an empty file added or
    /// removed).
    None,
    /// Text hunks.
    Text {
        /// Lines added.
        added: u64,
        /// Lines removed.
        removed: u64,
    },
    /// A binary block. A literal block states its size; a delta block's
    /// size is the result size of its delta header.
    Binary {
        /// Size before, from the reverse block.
        old_size: Option<u64>,
        /// Size after, from the forward block.
        new_size: Option<u64>,
    },
}

/// Allowed but shown on the card: these can change what later runs on the
/// host when the owner uses the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchFlag {
    /// `.gitmodules` or `.gitattributes`.
    GitMetadata,
    /// Below `.github/`, `.husky/` or `.claude/`.
    Automation,
    /// `CLAUDE.md` or `.envrc`.
    AgentInstructions,
    /// The file becomes executable.
    BecomesExecutable,
}

/// One validated file of a patch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchFile {
    /// The path, unquoted.
    pub path: String,
    /// What happens to it.
    pub change: PatchChange,
    /// Mode before (`None` for an added file).
    pub old_mode: Option<TreeMode>,
    /// Mode after (`None` for a deleted file).
    pub new_mode: Option<TreeMode>,
    /// The content change.
    pub content: PatchContent,
    /// Card flags.
    pub flags: Vec<PatchFlag>,
}

/// A patch that passed every rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedPatch {
    /// Its files, in patch order.
    pub files: Vec<PatchFile>,
}

/// Validate `bytes` against `base`. Pure; the first failing rule answers.
pub fn validate_patch(bytes: &[u8], base: &PatchBase) -> Result<ValidatedPatch, PatchRefusal> {
    if bytes.len() as u64 > PATCH_MAX_BYTES {
        return Err(too_large("", "the patch is larger than 64 MiB"));
    }
    let files = parse::sections(bytes, base.format)?;
    check::across(&files, base)?;
    Ok(ValidatedPatch { files })
}

#[cfg(test)]
mod tests;
