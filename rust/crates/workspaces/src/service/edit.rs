//! Staging of `edit_file` (ADR 0050 §2): under the workspace lease, before
//! any row, read the file whole, find the text, compute the new content
//! and stage one compare-and-swap write of it. Nothing is written when the
//! text is missing or not unique, the file is not UTF-8 text, or the result
//! is over the write limit. The guest refuses the write as stale
//! (`EXIT_STALE`) when the file changed after this read; a command's
//! background process can still race the rename (the ADR accepts that).

use crate::error::SandboxError;
use crate::ids::Sha256;
use crate::limits::WRITE_FILE_MAX_BYTES;
use crate::machine::{MachineHandle, ReadFile};
use crate::operation::{ByteSource, FileMode, OperationKind};
use crate::path::RelPath;

use super::WorkspaceService;
use super::paths;
use super::run::Staged;
use super::types::{EditApplied, EditRequest, FileRef};

/// Bytes one read of an edit asks for: more than the write limit, so a
/// file is normally read in one call.
const EDIT_CHUNK_BYTES: u64 = 8 * 1024 * 1024;

/// The file an edit read.
struct ReadBack {
    bytes: Vec<u8>,
    mode: Option<u32>,
}

/// `text` with `request.old_string` replaced, and how often it was.
fn replace(text: &str, request: &EditRequest, shown: &str) -> Result<(String, u64), SandboxError> {
    let old = request.old_string.as_str();
    let count = if old.is_empty() {
        0
    } else {
        text.matches(old).count() as u64
    };
    if count == 0 {
        return Err(SandboxError::EditNotFound {
            path: shown.to_owned(),
        });
    }
    if count > 1 && !request.replace_all {
        return Err(SandboxError::EditNotUnique {
            path: shown.to_owned(),
            count,
        });
    }
    Ok((text.replace(old, &request.new_string), count))
}

impl WorkspaceService {
    /// Stage the write of an edit.
    pub(super) async fn stage_edit(
        &self,
        folder: Option<&RelPath>,
        request: EditRequest,
        handle: &MachineHandle,
    ) -> Result<Staged, SandboxError> {
        let file = paths::resolve(folder, &request.file)?;
        let shown = paths::display(&file);
        let read = self.read_for_edit(handle, &file).await?;
        let text = std::str::from_utf8(&read.bytes).map_err(|_| SandboxError::NotText {
            path: shown.clone(),
        })?;
        let (new, replacements) = replace(text, &request, &shown)?;
        let size = new.len() as u64;
        if size > WRITE_FILE_MAX_BYTES {
            return Err(SandboxError::FileTooLarge {
                size,
                limit: WRITE_FILE_MAX_BYTES,
            });
        }
        let read_sha256 = Sha256::of(&read.bytes);
        let sha256 = Sha256::of(new.as_bytes());
        let mode = self.edit_mode(handle, read.mode, &shown).await?;
        let growth = size.saturating_sub(read.bytes.len() as u64);
        Ok(Staged {
            kind: OperationKind::WriteFile {
                root: file.root,
                path: file.path.clone(),
                sha256: sha256.clone(),
                bytes: ByteSource::Inline(new.into_bytes()),
                mode,
                expected_sha256: Some(read_sha256.clone()),
            },
            summary: shown,
            log_path: None,
            written: Some(file),
            applied: Some(EditApplied {
                replacements,
                size,
                sha256,
                read_sha256,
            }),
            growth,
        })
    }

    /// The permission bits the edit writes back: the ones the read
    /// reported, without the special bits. A protocol 1 guest reports none
    /// and refuses the compare-and-swap write later anyway
    /// (`ImageOutdated`, before any row). A newer guest that reports none is
    /// refused here instead of the file silently becoming `0644`.
    async fn edit_mode(
        &self,
        handle: &MachineHandle,
        reported: Option<u32>,
        shown: &str,
    ) -> Result<FileMode, SandboxError> {
        if let Some(bits) = reported {
            return FileMode::new(bits & 0o777).map_err(|_| SandboxError::Backend {
                reason: format!("{shown}: the guest reported invalid permission bits {bits:o}"),
            });
        }
        let protocol = self
            .bounded("guest_protocol", self.backend.guest_protocol(handle))
            .await?;
        if protocol >= 2 {
            return Err(SandboxError::Backend {
                reason: format!("{shown}: the guest reported no permission bits"),
            });
        }
        Ok(FileMode::REGULAR)
    }

    /// The whole file, raw, at most `WRITE_FILE_MAX_BYTES` (the guest
    /// answers `FileTooLarge` beyond it and `NotARegularFile` for a link or
    /// a directory). Every chunk must describe the same file; a file that
    /// changes between chunks is refused rather than edited.
    async fn read_for_edit(
        &self,
        handle: &MachineHandle,
        target: &FileRef,
    ) -> Result<ReadBack, SandboxError> {
        let mut bytes = Vec::new();
        let mut first: Option<(u64, i64)> = None;
        let mut mode = None;
        loop {
            let request = ReadFile {
                root: target.root,
                path: target.path.clone(),
                offset: bytes.len() as u64,
                limit_bytes: EDIT_CHUNK_BYTES,
                max_file_bytes: WRITE_FILE_MAX_BYTES,
                raw: true,
            };
            let chunk = self.read_call(handle, &request).await?;
            let seen = (chunk.size, chunk.mtime_ms);
            if first.is_some_and(|first| first != seen) || bytes.len() as u64 > chunk.size {
                return Err(changed(target));
            }
            first = Some(seen);
            mode = mode.or(chunk.mode);
            bytes.extend_from_slice(&chunk.bytes);
            if chunk.eof || chunk.bytes.is_empty() {
                break;
            }
        }
        if bytes.len() as u64 != first.map_or(0, |(size, _)| size) {
            return Err(changed(target));
        }
        Ok(ReadBack { bytes, mode })
    }
}

fn changed(target: &FileRef) -> SandboxError {
    SandboxError::Backend {
        reason: format!("{} changed while it was read", paths::display(target)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::RelPath;

    fn edit(old: &str, new: &str, all: bool) -> EditRequest {
        EditRequest {
            file: FileRef::workspace(RelPath::parse("a.txt").unwrap()),
            old_string: old.into(),
            new_string: new.into(),
            replace_all: all,
        }
    }

    #[test]
    fn a_replacement_needs_one_match_unless_all_are_asked_for() {
        let text = "one two two";
        assert_eq!(
            replace(text, &edit("one", "1", false), "/a").unwrap(),
            ("1 two two".to_owned(), 1)
        );
        assert_eq!(
            replace(text, &edit("two", "2", false), "/a").unwrap_err(),
            SandboxError::EditNotUnique {
                path: "/a".into(),
                count: 2
            }
        );
        assert_eq!(
            replace(text, &edit("two", "2", true), "/a").unwrap(),
            ("one 2 2".to_owned(), 2)
        );
        for missing in ["three", ""] {
            assert_eq!(
                replace(text, &edit(missing, "x", true), "/a").unwrap_err(),
                SandboxError::EditNotFound { path: "/a".into() },
                "{missing:?}"
            );
        }
    }
}
