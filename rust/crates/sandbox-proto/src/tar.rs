//! The tar subset an `unpack` carries (ADR 0050 §4, "Transport"): POSIX
//! ustar headers, regular files, directories and symbolic links, with pax
//! extended headers only for long `path` and `linkpath` values. Both ends
//! use this module: the guest unpacks through [`TarReader`] and a fake
//! backend applies the same rules, so a stream one accepts the other
//! accepts. No I/O: the reader is pushed bytes and calls a
//! [`TarVisitor`].
//!
//! Every entry is checked before the visitor sees it:
//!
//! - its path is relative and normalised (no `..`, `.`, empty or absolute
//!   parts, no NUL, at most [`crate::validate::PATH_MAX_BYTES`] bytes and
//!   255 bytes per part); a directory's one trailing `/` is dropped;
//! - no path appears twice, and no entry lies below a file or a link;
//! - only regular files, directories and symbolic links: hard links,
//!   devices, FIFOs, GNU and global pax headers are refused;
//! - a link's target is relative and stays inside the archive's root when
//!   read from the link's own directory: an absolute target, or one whose
//!   `..` climb above the root, is refused;
//! - at most [`ENTRIES_MAX`] paths, listed entries and the parent
//!   directories they imply together, [`FILE_MAX_BYTES`] per file and
//!   [`CONTENT_MAX_BYTES`] of file content in all.
//!
//! Modes are not carried over: a file is executable when its header sets
//! any execute bit; the consumer masks to `0644` or `0755`.

use std::collections::{HashMap, HashSet};

use crate::validate::PATH_MAX_BYTES;

mod build;

pub use build::TarBuilder;

/// Bytes of one tar block.
pub const BLOCK_BYTES: usize = 512;
/// Most paths in one archive: listed entries plus the parent directories
/// they imply but do not list. Bounds what the reader remembers (at most
/// this many paths of at most [`PATH_MAX_BYTES`] each) and what the
/// consumer creates.
pub const ENTRIES_MAX: usize = 50_000;
/// Most bytes of file content in one archive: 1 GiB.
pub const CONTENT_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Largest file in one archive: 256 MiB (the host's copy-in limit).
pub const FILE_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Largest pax extended header.
pub const PAX_MAX_BYTES: u64 = 16 * 1024;
/// Longest path part in bytes (Linux `NAME_MAX`).
const NAME_MAX_BYTES: usize = 255;

/// What one entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TarEntryKind {
    /// A regular file of `size` bytes; its bytes follow through
    /// [`TarVisitor::data`], then [`TarVisitor::end_file`].
    File {
        /// Content length.
        size: u64,
        /// True when the header set any execute bit.
        executable: bool,
    },
    /// A directory.
    Directory,
    /// A symbolic link; `target` is kept verbatim.
    Symlink {
        /// The link's target, relative and inside the root.
        target: String,
    },
}

/// One checked entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarEntry {
    /// Normalised relative path below the archive's root.
    pub path: String,
    /// What it is.
    pub kind: TarEntryKind,
}

/// Why an archive is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TarError {
    /// A header is malformed: checksum, magic, a number field or a size
    /// that does not fit its type.
    #[error("malformed tar header: {0}")]
    Header(&'static str),
    /// An entry type outside the subset (hard link, device, FIFO, GNU or
    /// global header).
    #[error("unsupported tar entry type {0:#04x}")]
    UnsupportedType(u8),
    /// A pax extended header is malformed or names an unsupported key.
    #[error("unsupported pax header: {0}")]
    Pax(&'static str),
    /// A path is absolute, not normalised, not UTF-8 or too long.
    #[error("tar entry path is not a normalised relative path")]
    InvalidPath,
    /// A path appears twice, or an entry lies below a file.
    #[error("tar entry path appears twice or lies below a file")]
    Duplicate,
    /// An entry lies below a symbolic link.
    #[error("tar entry lies below a symbolic link")]
    BelowLink,
    /// A link target is empty, absolute or climbs out of the root.
    #[error("symbolic link target is absolute or points outside the root")]
    LinkTarget,
    /// More than [`ENTRIES_MAX`] paths, implied parent directories
    /// included.
    #[error("archive has more than {ENTRIES_MAX} entries")]
    TooManyEntries,
    /// A file over [`FILE_MAX_BYTES`].
    #[error("tar entry of {size} bytes is over the per-file limit")]
    FileTooLarge {
        /// The file's size.
        size: u64,
    },
    /// File content over [`CONTENT_MAX_BYTES`] in all.
    #[error("archive content is over the total limit")]
    ContentTooLarge,
    /// The stream ended before the end-of-archive marker.
    #[error("tar stream ended inside the archive")]
    Truncated,
    /// Bytes other than zero padding after the end-of-archive marker.
    #[error("data after the end of the archive")]
    TrailingData,
}

impl TarError {
    /// True for the limits (entries, file size, total size): the archive
    /// is too large rather than malformed.
    pub fn is_too_large(&self) -> bool {
        matches!(
            self,
            TarError::TooManyEntries | TarError::FileTooLarge { .. } | TarError::ContentTooLarge
        )
    }
}

/// A failure while reading: the archive's, or the visitor's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TarFailure<E> {
    /// The archive broke a rule.
    Archive(TarError),
    /// The visitor refused or failed.
    Visitor(E),
}

impl<E> From<TarError> for TarFailure<E> {
    fn from(error: TarError) -> Self {
        TarFailure::Archive(error)
    }
}

/// Receives the checked entries of an archive in order.
pub trait TarVisitor {
    /// The visitor's own failure.
    type Error;
    /// A new entry. A file's bytes follow.
    fn entry(&mut self, entry: &TarEntry) -> Result<(), Self::Error>;
    /// Next bytes of the current file.
    fn data(&mut self, bytes: &[u8]) -> Result<(), Self::Error>;
    /// The current file is complete.
    fn end_file(&mut self) -> Result<(), Self::Error>;
}

/// What a complete archive held.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TarSummary {
    /// Entries.
    pub entries: usize,
    /// Bytes of file content.
    pub content_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Collecting a 512-byte header.
    Header,
    /// Collecting a pax header's records.
    Pax { left: u64, pad: usize },
    /// A file's bytes.
    Data { left: u64, pad: usize },
    /// Padding after a file or pax header.
    Pad { left: usize },
    /// One zero block seen.
    OneZero,
    /// The end-of-archive marker seen; only zero bytes may follow.
    Ended,
}

/// What is known at a path so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// A directory below which entries lie (not listed itself yet).
    Implied,
    /// A listed directory.
    Directory,
    /// A file.
    File,
    /// A symbolic link.
    Link,
}

/// Incremental reader of one archive. Feed it with [`TarReader::push`],
/// then call [`TarReader::finish`].
#[derive(Debug)]
pub struct TarReader {
    state: State,
    block: Vec<u8>,
    pax: Vec<u8>,
    pax_path: Option<String>,
    pax_link: Option<String>,
    seen: HashMap<String, Seen>,
    summary: TarSummary,
    failed: Option<TarError>,
}

impl Default for TarReader {
    fn default() -> Self {
        Self::new()
    }
}

impl TarReader {
    /// A reader at the start of an archive.
    pub fn new() -> Self {
        Self {
            state: State::Header,
            block: Vec::with_capacity(BLOCK_BYTES),
            pax: Vec::new(),
            pax_path: None,
            pax_link: None,
            seen: HashMap::new(),
            summary: TarSummary::default(),
            failed: None,
        }
    }

    /// Feed the next bytes. After the first failure every call answers
    /// the same archive error.
    pub fn push<V: TarVisitor>(
        &mut self,
        mut bytes: &[u8],
        visitor: &mut V,
    ) -> Result<(), TarFailure<V::Error>> {
        if let Some(error) = self.failed {
            return Err(TarFailure::Archive(error));
        }
        while !bytes.is_empty() {
            let used = match self.step(bytes, visitor) {
                Ok(used) => used,
                Err(TarFailure::Archive(error)) => {
                    self.failed = Some(error);
                    return Err(TarFailure::Archive(error));
                }
                Err(other) => return Err(other),
            };
            bytes = &bytes[used..];
        }
        Ok(())
    }

    /// The end of the stream: the archive must have ended.
    pub fn finish(&self) -> Result<TarSummary, TarError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        match self.state {
            State::Ended => Ok(self.summary),
            _ => Err(TarError::Truncated),
        }
    }

    /// Consume a prefix of `bytes`; answers how much.
    fn step<V: TarVisitor>(
        &mut self,
        bytes: &[u8],
        visitor: &mut V,
    ) -> Result<usize, TarFailure<V::Error>> {
        match self.state {
            State::Header | State::OneZero => {
                let want = BLOCK_BYTES - self.block.len();
                let used = want.min(bytes.len());
                self.block.extend_from_slice(&bytes[..used]);
                if self.block.len() == BLOCK_BYTES {
                    let block = std::mem::take(&mut self.block);
                    self.header(&block, visitor)?;
                }
                Ok(used)
            }
            State::Pax { left, pad } => {
                let used = usize::try_from(left).unwrap_or(usize::MAX).min(bytes.len());
                self.pax.extend_from_slice(&bytes[..used]);
                let left = left - used as u64;
                if left == 0 {
                    self.pax_records()?;
                    self.state = State::Pad { left: pad };
                    self.settle_pad();
                } else {
                    self.state = State::Pax { left, pad };
                }
                Ok(used)
            }
            State::Data { left, pad } => {
                let used = usize::try_from(left).unwrap_or(usize::MAX).min(bytes.len());
                visitor.data(&bytes[..used]).map_err(TarFailure::Visitor)?;
                let left = left - used as u64;
                if left == 0 {
                    visitor.end_file().map_err(TarFailure::Visitor)?;
                    self.state = State::Pad { left: pad };
                    self.settle_pad();
                } else {
                    self.state = State::Data { left, pad };
                }
                Ok(used)
            }
            State::Pad { left } => {
                let used = left.min(bytes.len());
                self.state = State::Pad { left: left - used };
                self.settle_pad();
                Ok(used)
            }
            State::Ended => {
                if bytes.iter().any(|byte| *byte != 0) {
                    return Err(TarError::TrailingData.into());
                }
                Ok(bytes.len())
            }
        }
    }

    fn settle_pad(&mut self) {
        if self.state == (State::Pad { left: 0 }) {
            self.state = State::Header;
        }
    }

    fn header<V: TarVisitor>(
        &mut self,
        block: &[u8],
        visitor: &mut V,
    ) -> Result<(), TarFailure<V::Error>> {
        if block.iter().all(|byte| *byte == 0) {
            if self.pax_path.is_some() || self.pax_link.is_some() {
                return Err(TarError::Pax("an extended header before the end").into());
            }
            self.state = match self.state {
                State::OneZero => State::Ended,
                _ => State::OneZero,
            };
            return Ok(());
        }
        if self.state == State::OneZero {
            return Err(TarError::Header("a lone zero block inside the archive").into());
        }
        check_header(block)?;
        let size = octal(&block[124..136]).ok_or(TarError::Header("size field"))?;
        let typeflag = block[156];
        if typeflag == b'x' {
            if size > PAX_MAX_BYTES {
                return Err(TarError::Pax("extended header over the limit").into());
            }
            if self.pax_path.is_some() || self.pax_link.is_some() {
                return Err(TarError::Pax("two extended headers for one entry").into());
            }
            self.pax.clear();
            let pad = padding(size);
            self.state = if size == 0 {
                State::Pad { left: pad }
            } else {
                State::Pax { left: size, pad }
            };
            self.settle_pad();
            return Ok(());
        }
        let entry = self.entry(block, typeflag, size)?;
        visitor.entry(&entry).map_err(TarFailure::Visitor)?;
        if let TarEntryKind::File { size, .. } = entry.kind {
            if size == 0 {
                visitor.end_file().map_err(TarFailure::Visitor)?;
                self.state = State::Header;
            } else {
                self.state = State::Data {
                    left: size,
                    pad: padding(size),
                };
            }
        } else {
            self.state = State::Header;
        }
        Ok(())
    }

    /// Build and check the entry of a non-pax header.
    fn entry(&mut self, block: &[u8], typeflag: u8, size: u64) -> Result<TarEntry, TarError> {
        let header_path = self.pax_path.take();
        let header_link = self.pax_link.take();
        let mode = octal(&block[100..108]).ok_or(TarError::Header("mode field"))?;
        let raw_path = match header_path {
            Some(path) => path,
            None => ustar_path(block)?,
        };
        let kind = match typeflag {
            b'0' | 0 => TarEntryKind::File {
                size,
                executable: mode & 0o111 != 0,
            },
            b'5' => TarEntryKind::Directory,
            b'2' => {
                let target = match header_link {
                    Some(target) => target,
                    None => field_text(&block[157..257])?,
                };
                TarEntryKind::Symlink { target }
            }
            other => return Err(TarError::UnsupportedType(other)),
        };
        if !matches!(kind, TarEntryKind::File { .. }) && size != 0 {
            return Err(TarError::Header("a directory or link with content"));
        }
        let path = match kind {
            TarEntryKind::Directory => raw_path.strip_suffix('/').unwrap_or(&raw_path),
            _ => raw_path.as_str(),
        };
        let parts = normalised_parts(path).ok_or(TarError::InvalidPath)?;
        let path = path.to_owned();
        self.admit(&path, &parts, &kind)?;
        Ok(TarEntry { path, kind })
    }

    /// The counting, collision and link rules for one entry.
    fn admit(&mut self, path: &str, parts: &[&str], kind: &TarEntryKind) -> Result<(), TarError> {
        if self.summary.entries >= ENTRIES_MAX {
            return Err(TarError::TooManyEntries);
        }
        if let TarEntryKind::File { size, .. } = kind {
            if *size > FILE_MAX_BYTES {
                return Err(TarError::FileTooLarge { size: *size });
            }
            let total = self.summary.content_bytes.saturating_add(*size);
            if total > CONTENT_MAX_BYTES {
                return Err(TarError::ContentTooLarge);
            }
        }
        if let TarEntryKind::Symlink { target } = kind {
            check_link_target(parts.len() - 1, target)?;
        }
        // Every path this entry adds to `seen`, its implied parents
        // included, counts against ENTRIES_MAX: the consumer creates each
        // one, and the map stays bounded however deep the paths are.
        let mut new_keys = 0usize;
        let mut prefix = String::new();
        for part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            match self.seen.get(&prefix) {
                Some(Seen::Link) => return Err(TarError::BelowLink),
                Some(Seen::File) => return Err(TarError::Duplicate),
                Some(Seen::Implied | Seen::Directory) => {}
                None => new_keys += 1,
            }
        }
        let now = match kind {
            TarEntryKind::File { .. } => Seen::File,
            TarEntryKind::Directory => Seen::Directory,
            TarEntryKind::Symlink { .. } => Seen::Link,
        };
        match (self.seen.get(path), now) {
            (None, _) => new_keys += 1,
            (Some(Seen::Implied), Seen::Directory) => {}
            _ => return Err(TarError::Duplicate),
        }
        if self.seen.len().saturating_add(new_keys) > ENTRIES_MAX {
            return Err(TarError::TooManyEntries);
        }
        let mut prefix = String::new();
        for part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if !self.seen.contains_key(&prefix) {
                self.seen.insert(prefix.clone(), Seen::Implied);
            }
        }
        self.seen.insert(path.to_owned(), now);
        self.summary.entries += 1;
        if let TarEntryKind::File { size, .. } = kind {
            self.summary.content_bytes += size;
        }
        Ok(())
    }

    /// Parse the collected pax records: `<len> <key>=<value>\n` each.
    fn pax_records(&mut self) -> Result<(), TarError> {
        let records = std::mem::take(&mut self.pax);
        let mut rest = records.as_slice();
        let mut keys = HashSet::new();
        while !rest.is_empty() {
            let space = rest
                .iter()
                .position(|byte| *byte == b' ')
                .ok_or(TarError::Pax("record without a length"))?;
            let len: usize = std::str::from_utf8(&rest[..space])
                .ok()
                .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|digits| digits.parse().ok())
                .ok_or(TarError::Pax("record length"))?;
            if len <= space + 1 || len > rest.len() || rest[len - 1] != b'\n' {
                return Err(TarError::Pax("record length"));
            }
            let record = std::str::from_utf8(&rest[space + 1..len - 1])
                .map_err(|_| TarError::Pax("record is not UTF-8"))?;
            let (key, value) = record
                .split_once('=')
                .ok_or(TarError::Pax("record without a value"))?;
            if !keys.insert(key.to_owned()) {
                return Err(TarError::Pax("a key appears twice"));
            }
            match key {
                "path" => self.pax_path = Some(value.to_owned()),
                "linkpath" => self.pax_link = Some(value.to_owned()),
                // Times carry nothing the guest keeps.
                "mtime" | "atime" | "ctime" => {}
                _ => return Err(TarError::Pax("a key other than path, linkpath or a time")),
            }
            rest = &rest[len..];
        }
        Ok(())
    }
}

/// Bytes of zero padding after `size` bytes of content.
fn padding(size: u64) -> usize {
    let rem = (size % BLOCK_BYTES as u64) as usize;
    if rem == 0 { 0 } else { BLOCK_BYTES - rem }
}

/// Checksum and POSIX ustar magic.
fn check_header(block: &[u8]) -> Result<(), TarError> {
    if &block[257..263] != b"ustar\0" || &block[263..265] != b"00" {
        return Err(TarError::Header("not a POSIX ustar header"));
    }
    let stored = octal(&block[148..156]).ok_or(TarError::Header("checksum field"))?;
    if stored != header_checksum(block) {
        return Err(TarError::Header("checksum"));
    }
    Ok(())
}

/// The ustar checksum: the header's bytes summed with the checksum field
/// read as spaces.
pub(crate) fn header_checksum(block: &[u8]) -> u64 {
    block
        .iter()
        .enumerate()
        .map(|(at, byte)| {
            if (148..156).contains(&at) {
                u64::from(b' ')
            } else {
                u64::from(*byte)
            }
        })
        .sum()
}

/// An octal number field: digits, then NUL or space padding.
fn octal(field: &[u8]) -> Option<u64> {
    let text = field.split(|byte| *byte == 0).next()?;
    let text = std::str::from_utf8(text).ok()?.trim_matches(' ');
    if text.is_empty() || !text.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    u64::from_str_radix(text, 8).ok()
}

/// A NUL-terminated text field.
fn field_text(field: &[u8]) -> Result<String, TarError> {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8(field[..end].to_vec()).map_err(|_| TarError::InvalidPath)
}

/// `prefix/name` of a ustar header.
fn ustar_path(block: &[u8]) -> Result<String, TarError> {
    let name = field_text(&block[0..100])?;
    let prefix = field_text(&block[345..500])?;
    Ok(if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    })
}

/// The parts of a normalised relative path, or `None`.
fn normalised_parts(path: &str) -> Option<Vec<&str>> {
    if path.is_empty() || path.len() > PATH_MAX_BYTES || path.contains('\0') {
        return None;
    }
    let parts: Vec<&str> = path.split('/').collect();
    let bad = |part: &&str| {
        part.is_empty() || *part == "." || *part == ".." || part.len() > NAME_MAX_BYTES
    };
    (!parts.iter().any(bad)).then_some(parts)
}

/// A link at depth `depth` (parts above it) may point only to a relative
/// target that stays inside the root: after dropping `.` and empty parts,
/// every `..` comes before every name and there are at most `depth` of
/// them. The `..` then climb real directories (no entry lies below a
/// link), and the names only descend, so a chain of such links stays
/// inside the root too; `a/../../x`, which a lexical count would also
/// catch, and `l/../..` through another link `l`, which it would not, are
/// both refused.
fn check_link_target(depth: usize, target: &str) -> Result<(), TarError> {
    if target.is_empty()
        || target.len() > PATH_MAX_BYTES
        || target.contains('\0')
        || target.starts_with('/')
    {
        return Err(TarError::LinkTarget);
    }
    let mut ups = 0usize;
    let mut named = false;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if named => return Err(TarError::LinkTarget),
            ".." => ups += 1,
            _ if part.len() > NAME_MAX_BYTES => return Err(TarError::LinkTarget),
            _ => named = true,
        }
    }
    if ups > depth {
        return Err(TarError::LinkTarget);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
