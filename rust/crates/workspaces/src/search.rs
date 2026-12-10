//! Non-mutating searches of the backend port (ADR 0050 §2): `find` lists
//! files by glob, `search` runs a regular expression over file contents.
//! Both run in the guest with the image's ripgrep and a fixed argv; no
//! field becomes a flag of the caller's choosing. Like `read_file` and
//! `list` they take no lease and may run beside a command.

use serde::{Deserialize, Serialize};

use crate::path::{PathRoot, RelPath};

const MIB: u64 = 1024 * 1024;

/// Most paths one `find` returns.
pub const FIND_MAX_RESULTS: u32 = 100;
/// Most output bytes one `search` returns.
pub const SEARCH_MAX_BYTES: u64 = 4 * MIB;
/// Longest pattern or glob in bytes.
pub const SEARCH_PATTERN_MAX_BYTES: usize = 4096;
/// Most context lines before or after a match.
pub const SEARCH_CONTEXT_MAX: u32 = 100;

/// List files below one directory whose path matches a glob, newest first.
/// Hidden and gitignored files are listed, `.git` is not; links are never
/// followed and a directory that is, or passes through, a link is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindFiles {
    /// The tree `path` is below.
    pub root: PathRoot,
    /// Directory below `root`; the root itself when empty.
    pub path: RelPath,
    /// A ripgrep glob, matched against paths below `path`.
    pub pattern: String,
    /// Most paths to return, at most [`FIND_MAX_RESULTS`].
    pub max_results: u32,
}

/// How a `find` or `search` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchStatus {
    /// Something matched.
    Matched,
    /// Nothing matched.
    NoMatch,
    /// ripgrep refused the pattern, glob or type; the output is its
    /// message.
    InvalidPattern,
    /// The guest ended the search at its deadline; the output is partial.
    TimedOut,
}

/// The answer of a `find`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundFiles {
    /// How it ended.
    pub status: SearchStatus,
    /// Paths below the root (not below the searched directory), newest
    /// first, at most the requested count.
    pub paths: Vec<RelPath>,
    /// True when paths were left out.
    pub truncated: bool,
}

/// What a `search` prints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// One line per matching file: its path.
    #[default]
    FilesWithMatches,
    /// Matching lines: `path:line:text`, `path:line-text` for context,
    /// `--` between groups; `path:text` without line numbers.
    Content,
    /// One line per matching file: `path:count`.
    Count,
}

/// A regular-expression search below one directory, sorted by path.
/// Gitignored files are skipped unless the glob names them; links are
/// never followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFiles {
    /// The tree `path` is below.
    pub root: PathRoot,
    /// Directory below `root`; the root itself when empty.
    pub path: RelPath,
    /// The regular expression, ripgrep syntax.
    pub pattern: String,
    /// Only files matching this ripgrep glob.
    pub glob: Option<String>,
    /// Only files of this ripgrep type (`rust`, `py`, ...).
    pub file_type: Option<String>,
    /// What to print.
    pub mode: SearchMode,
    /// Match case-insensitively.
    pub case_insensitive: bool,
    /// Context lines before each match, at most [`SEARCH_CONTEXT_MAX`].
    pub before_context: u32,
    /// Context lines after each match, at most [`SEARCH_CONTEXT_MAX`].
    pub after_context: u32,
    /// Let a match span lines.
    pub multiline: bool,
    /// Print line numbers (content mode).
    pub line_numbers: bool,
    /// Output lines to skip.
    pub offset: u64,
    /// Most output lines to return after `offset`.
    pub head_limit: Option<u64>,
    /// Most output bytes, at most [`SEARCH_MAX_BYTES`].
    pub max_bytes: u64,
}

/// The answer of a `search`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutput {
    /// How it ended.
    pub status: SearchStatus,
    /// The printed lines with paths below the root, or ripgrep's message
    /// for [`SearchStatus::InvalidPattern`].
    pub output: Vec<u8>,
    /// True when output was left out by a limit.
    pub truncated: bool,
}
