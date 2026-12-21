//! File requests and answers. Reads, listings, finds and searches change
//! nothing; a write is an operation and is journaled by the service.

use crate::error::{HostError, InputError, LimitKind};
use crate::ids::{OperationId, Sha256};
use crate::limits::{
    FIND_MAX_RESULTS, LIST_MAX_ENTRIES, PATTERN_MAX_BYTES, READ_FILE_MAX_BYTES, SEARCH_MAX_MATCHES,
    WRITE_FILE_MAX_BYTES,
};
use crate::path::{RelPath, RemoteRoot};

fn limit(kind: LimitKind, context: String) -> HostError {
    HostError::LimitExceeded { kind, context }
}

fn check_pattern(field: &'static str, pattern: &str) -> Result<(), HostError> {
    if pattern.is_empty() || pattern.len() > PATTERN_MAX_BYTES {
        return Err(InputError::new(field, "must be 1 to 1024 bytes").into());
    }
    if pattern.chars().any(char::is_control) {
        return Err(InputError::new(field, "must not contain control characters").into());
    }
    Ok(())
}

/// The kind of a directory entry. Links are reported, never followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A folder.
    Dir,
    /// A symbolic link.
    Link,
    /// Anything else (socket, device, fifo).
    Other,
}

/// A bounded read of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadFile {
    /// The root.
    pub root: RemoteRoot,
    /// The file below it.
    pub path: RelPath,
    /// Byte offset to start at.
    pub offset: u64,
    /// Most bytes to return.
    pub limit_bytes: u64,
}

impl ReadFile {
    /// Checks the bounds.
    pub fn validate(&self) -> Result<(), HostError> {
        if self.limit_bytes == 0 || self.limit_bytes > READ_FILE_MAX_BYTES {
            return Err(limit(
                LimitKind::Read,
                format!("{} bytes", self.limit_bytes),
            ));
        }
        Ok(())
    }
}

/// Part of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChunk {
    /// The bytes from the requested offset.
    pub bytes: Vec<u8>,
    /// The file's size.
    pub size: u64,
    /// Modification time, epoch milliseconds.
    pub modified_ms: i64,
    /// True when the chunk reaches the end of the file.
    pub eof: bool,
}

/// What a path is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    /// Its kind (a link is not followed).
    pub kind: EntryKind,
    /// Size in bytes.
    pub size: u64,
    /// Modification time, epoch milliseconds.
    pub modified_ms: i64,
}

/// A bounded listing of one folder, one level deep, sorted by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListEntries {
    /// The root.
    pub root: RemoteRoot,
    /// The folder below it.
    pub path: RelPath,
    /// Most entries to return.
    pub max_entries: u32,
}

impl ListEntries {
    /// Checks the bounds.
    pub fn validate(&self) -> Result<(), HostError> {
        if self.max_entries == 0 || self.max_entries > LIST_MAX_ENTRIES {
            return Err(limit(
                LimitKind::List,
                format!("{} entries", self.max_entries),
            ));
        }
        Ok(())
    }
}

/// One entry of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListEntry {
    /// The name in the folder.
    pub name: String,
    /// Its kind.
    pub kind: EntryKind,
    /// Size in bytes (0 for folders).
    pub size: u64,
}

/// A listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// Entries sorted by name.
    pub entries: Vec<ListEntry>,
    /// True when more entries exist than were returned.
    pub truncated: bool,
}

/// Paths below `path` whose path relative to the root matches `glob`
/// (`*` within a segment, `?` one character, `**` any number of segments).
/// Links are not followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindFiles {
    /// The root.
    pub root: RemoteRoot,
    /// The folder to search below.
    pub path: RelPath,
    /// The glob.
    pub glob: String,
    /// Most paths to return.
    pub max_results: u32,
}

impl FindFiles {
    /// Checks the bounds.
    pub fn validate(&self) -> Result<(), HostError> {
        check_pattern("glob", &self.glob)?;
        if self.max_results == 0 || self.max_results > FIND_MAX_RESULTS {
            return Err(limit(
                LimitKind::Search,
                format!("{} results", self.max_results),
            ));
        }
        Ok(())
    }
}

/// The result of a find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundFiles {
    /// Matching files below the root, sorted.
    pub paths: Vec<RelPath>,
    /// True when more matched than were returned.
    pub truncated: bool,
}

/// Lines below `path` that contain `needle` as a fixed string (never a
/// pattern a host tool could read as options or a regex).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFiles {
    /// The root.
    pub root: RemoteRoot,
    /// The folder to search below.
    pub path: RelPath,
    /// The fixed string.
    pub needle: String,
    /// Match case exactly.
    pub case_sensitive: bool,
    /// Most matches to return.
    pub max_matches: u32,
}

impl SearchFiles {
    /// Checks the bounds.
    pub fn validate(&self) -> Result<(), HostError> {
        check_pattern("needle", &self.needle)?;
        if self.max_matches == 0 || self.max_matches > SEARCH_MAX_MATCHES {
            return Err(limit(
                LimitKind::Search,
                format!("{} matches", self.max_matches),
            ));
        }
        Ok(())
    }
}

/// One matching line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    /// The file below the root.
    pub path: RelPath,
    /// 1-based line number.
    pub line: u32,
    /// The line, cut to [`crate::SEARCH_LINE_MAX_BYTES`].
    pub text: String,
}

/// The result of a search, sorted by path then line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutput {
    /// Matches.
    pub matches: Vec<SearchMatch>,
    /// True when more matched than were returned.
    pub truncated: bool,
}

/// What a write expects to find before it replaces the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteExpectation {
    /// The path must not exist.
    Absent,
    /// The file's current content must have this digest.
    Sha256(Sha256),
    /// Replace whatever is there.
    Any,
}

/// One whole-file write, staged to a temporary file and renamed into place,
/// so a reader sees the old or the new content and nothing between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteFile {
    /// Identity of the write; the service journals it.
    pub operation_id: OperationId,
    /// Digest of the canonical arguments.
    pub args_digest: Sha256,
    /// The root.
    pub root: RemoteRoot,
    /// The file below it. Its folder must exist.
    pub path: RelPath,
    /// The new content.
    pub bytes: Vec<u8>,
    /// The precondition.
    pub expect: WriteExpectation,
}

impl WriteFile {
    /// Checks the bounds.
    pub fn validate(&self) -> Result<(), HostError> {
        if self.path.is_root() {
            return Err(InputError::new("path", "a write needs a file below the root").into());
        }
        if self.bytes.len() as u64 > WRITE_FILE_MAX_BYTES {
            return Err(limit(
                LimitKind::Write,
                format!("{} bytes", self.bytes.len()),
            ));
        }
        Ok(())
    }
}

/// What a write left on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteReceipt {
    /// Size written.
    pub size: u64,
    /// Digest of the content now in place.
    pub sha256: Sha256,
}
