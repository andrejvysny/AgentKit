//! Host-to-guest requests.

use serde::{Deserialize, Serialize};

use super::{OutputLimit, PathRoot};

/// A request from the host. Tagged by `"type"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// First message on a channel. The host offers the versions
    /// `protocol..=max_protocol` (only `protocol` when `max_protocol` is
    /// absent); the guest answers [`super::Reply::Hello`] with the highest
    /// version it speaks inside that range, or refuses with
    /// `protocol_mismatch` and closes when it speaks none of them. It also
    /// checks `generation` against its own.
    ///
    /// A guest of protocol 1 checks `protocol == 1` and ignores
    /// `max_protocol` (the field is unknown to it and serde skips unknown
    /// fields), so a host that offers `1..=2` reaches old and new images
    /// alike, and learns from the answer which requests it may send: one
    /// connection per machine leaves no second try (ADR 0055 §2).
    Hello {
        /// The oldest version the host speaks.
        protocol: u32,
        /// The generation the host believes the machine serves.
        generation: u64,
        /// The newest version the host speaks; absent means `protocol`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_protocol: Option<u32>,
    },
    /// Install the minimum epoch for new effects. Answers `fenced` or
    /// `stale_epoch`. The epoch is nonzero and cannot decrease.
    Fence {
        /// The epoch acquired from the workspace lease.
        fence_epoch: u64,
    },
    /// Request one short-lived permit for a dispatch at the installed epoch.
    Permit {
        /// The exact installed epoch.
        fence_epoch: u64,
    },
    /// Start a command. Answers `accepted` or `conflict`.
    Exec(ExecRequest),
    /// Replace a file. `size` bytes follow as a data stream with this
    /// envelope's id; the guest answers `accepted` (or `conflict`, or an
    /// error) after the stream ends.
    Write(WriteRequest),
    /// The state of an operation. Answers `state` or `unknown`.
    Status {
        /// Operation id.
        op: String,
    },
    /// Output of an operation after a log offset. Answers `output_data`
    /// then its data stream, or `unknown`.
    Output {
        /// Operation id.
        op: String,
        /// Log byte offset to read from (the previous `next_seq`).
        after_seq: u64,
        /// Most bytes to return.
        max_bytes: u64,
    },
    /// Cancel a running operation. Answers `state` or `unknown`.
    Cancel {
        /// Operation id.
        op: String,
    },
    /// Read part of a file. Answers `file_data` then its data stream.
    Read(ReadRequest),
    /// List a directory. Answers `entries`.
    List(ListRequest),
    /// Bytes used under both roots. Answers `usage`.
    Usage,
    /// Paths below a directory that match a glob, newest first (protocol
    /// 2). Answers `found`.
    Find(FindRequest),
    /// A ripgrep search below a directory. Answers `searched`
    /// then its data stream.
    Search(SearchRequest),
    /// Unpack a tar stream into a new directory. `size` bytes
    /// follow as a data stream with this envelope's id, as for `write`;
    /// the guest answers after the stream ends.
    Unpack(UnpackRequest),
    /// End every process, sync, answer `bye` and exit.
    Shutdown,
}

/// Run shell text through the image's non-login shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    /// The installed epoch under which the permit was issued.
    pub fence_epoch: u64,
    /// A single-use permit issued by the guest.
    pub permit: u64,
    /// Operation id (the ledger's `execution_id`).
    pub op: String,
    /// The ledger's argument hash, 64 lowercase hex characters; the same
    /// `op` with another hash is a conflict.
    pub args_sha256: String,
    /// Shell text.
    pub command: String,
    /// Working directory below `/workspace`; created when missing.
    pub cwd: String,
    /// Time the command may run, in milliseconds from its start; a
    /// duration, not a clock time, so host and guest clocks may differ.
    pub timeout_ms: u64,
    /// Output kept in the log before the command ends as `output_limit`.
    pub output_limit: OutputLimit,
    /// `TZ` for the command, when set.
    pub tz: Option<String>,
}

/// Atomically replace one file, creating parent directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteRequest {
    /// The installed epoch under which the permit was issued.
    pub fence_epoch: u64,
    /// A single-use permit issued by the guest.
    pub permit: u64,
    /// Operation id.
    pub op: String,
    /// The ledger's argument hash.
    pub args_sha256: String,
    /// The tree `path` is below.
    pub root: PathRoot,
    /// Target below `root`.
    pub path: String,
    /// SHA-256 of the content, 64 lowercase hex characters; checked before
    /// the rename.
    pub sha256: String,
    /// Content length; the data stream carries exactly this many bytes.
    pub size: u64,
    /// Permission bits, at most `0o777`.
    pub mode: u32,
    /// Compare and swap: replace the file only while its
    /// current content hashes to this SHA-256. A missing file or another
    /// digest refuses the write with `stale`, records the receipt
    /// `failed { exit: EXIT_STALE }` and leaves the file alone. Absent for
    /// an unconditional write, so peers that omit this field retain
    /// unconditional-write behavior. A host never sends it to a guest that
    /// does not support this protocol, which would
    /// ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
}

/// A bounded read of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRequest {
    /// The tree `path` is below.
    pub root: PathRoot,
    /// File below `root`.
    pub path: String,
    /// Byte offset to start at.
    pub offset: u64,
    /// Most bytes to return.
    pub limit_bytes: u64,
    /// Refuse with `file_too_large` when the file is larger.
    pub max_file_bytes: u64,
    /// Return the bytes even when the content is not text.
    pub raw: bool,
}

/// A bounded directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRequest {
    /// The tree `path` is below.
    pub root: PathRoot,
    /// Directory below `root`.
    pub path: String,
    /// Depth, at least 1.
    pub depth: u8,
    /// Most entries to return.
    pub max_entries: u32,
}

/// Paths that match a glob, below one directory, found by the image's
/// ripgrep (`--files`). Gitignored files are included; links are never
/// followed; a directory that is, or passes through, a link is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindRequest {
    /// The tree `path` is below.
    pub root: PathRoot,
    /// Directory below `root` to search; `""` is the root itself.
    pub path: String,
    /// A ripgrep glob, matched against paths relative to `path`.
    pub pattern: String,
    /// Most paths to return, at most [`super::FIND_MAX_RESULTS`].
    pub max_results: u32,
}

/// What a search prints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// One line per matching file: its path.
    #[default]
    FilesWithMatches,
    /// Matching lines (and context): `path:line:text` for a match,
    /// `path:line-text` for a context line, `--` between groups; without
    /// line numbers `path:text` for both.
    Content,
    /// One line per matching file: `path:count`.
    Count,
}

/// A ripgrep search below one directory. Every field is typed: none
/// becomes a flag of its own choosing (ADR 0055 §2, "No argument
/// injection"). Gitignored files are skipped; links are never followed.
/// Paths in the output are below `root` (not below `path`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchRequest {
    /// The tree `path` is below.
    pub root: PathRoot,
    /// Directory below `root` to search; `""` is the root itself.
    pub path: String,
    /// The regular expression, in ripgrep syntax; passed after `-e`.
    pub pattern: String,
    /// Only files matching this ripgrep glob.
    pub glob: Option<String>,
    /// Only files of this ripgrep type name (`^[a-z0-9_+-]{1,32}$`).
    pub file_type: Option<String>,
    /// What to print.
    pub mode: SearchMode,
    /// Match case-insensitively.
    pub case_insensitive: bool,
    /// Context lines before each match (content mode).
    pub before_context: u32,
    /// Context lines after each match (content mode).
    pub after_context: u32,
    /// Let a match span lines.
    pub multiline: bool,
    /// Print line numbers (content mode).
    pub line_numbers: bool,
    /// Output lines to skip before the first one returned.
    pub offset: u64,
    /// Most output lines to return after `offset`.
    pub head_limit: Option<u64>,
    /// Most output bytes in the answer, at most
    /// [`super::SEARCH_MAX_BYTES`].
    pub max_bytes: u64,
}

/// Unpack one tar stream (the ustar subset of [`crate::tar`]) into a new
/// directory: entries land in a staging directory beside `path` and the
/// staging directory is renamed to `path` only after the stream carried
/// exactly `size` bytes whose SHA-256 is `sha256` and every entry passed.
/// `path` must not exist. The receipt is `succeeded`, or `failed` with
/// [`super::EXIT_UNPACK_REFUSED`], [`super::EXIT_UNPACK_TOO_LARGE`],
/// [`super::EXIT_NO_SPACE`] or exit 1 (digest, stream or file failure);
/// nothing is left at `path` unless it succeeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpackRequest {
    /// The installed epoch under which the permit was issued.
    pub fence_epoch: u64,
    /// A single-use permit issued by the guest.
    pub permit: u64,
    /// Operation id.
    pub op: String,
    /// The ledger's argument hash.
    pub args_sha256: String,
    /// The tree `path` is below.
    pub root: PathRoot,
    /// The directory to create below `root`.
    pub path: String,
    /// SHA-256 of the whole tar stream.
    pub sha256: String,
    /// Length of the tar stream, at most [`super::UNPACK_STREAM_MAX_BYTES`].
    pub size: u64,
}
