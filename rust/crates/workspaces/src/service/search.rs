//! Reads the tool pack composes Coding tools from (ADR 0050 §2): `find`
//! (glob), `search` (ripgrep) and `read_text` (larger text chunks for a
//! read by lines). Like the other reads they take no lease and write no
//! row; a never-used binding finds nothing and creates nothing (F-16).
//! `find` and `search` need guest protocol 2: an older guest answers
//! `ImageOutdated` before anything reaches it.

use std::future::Future;

use crate::error::SandboxError;
use crate::ids::AgentId;
use crate::limits::READ_FILE_MAX_BYTES;
use crate::machine::{FileChunk, ReadFile};
use crate::search::{
    FIND_MAX_RESULTS, FindFiles, FoundFiles, SEARCH_CONTEXT_MAX, SEARCH_MAX_BYTES,
    SEARCH_PATTERN_MAX_BYTES, SearchFiles, SearchOutput, SearchStatus,
};

use super::WorkspaceService;
use super::paths;
use super::types::{Binding, FileRef};

/// Most bytes one [`WorkspaceService::read_text`] returns.
pub const READ_TEXT_CHUNK_MAX_BYTES: u64 = 1024 * 1024;
/// How long the service waits for a `find` or `search`: above the guest's
/// own 30 s deadline, so the guest, not the service, ends a long search
/// and its partial answer arrives.
const SEARCH_CALL_MS: u64 = 40_000;

fn check_text(what: &str, text: &str) -> Result<(), SandboxError> {
    if text.len() > SEARCH_PATTERN_MAX_BYTES {
        return Err(SandboxError::SearchLimit {
            reason: format!(
                "the {what} is {} bytes, more than {SEARCH_PATTERN_MAX_BYTES}",
                text.len()
            ),
        });
    }
    Ok(())
}

/// A ripgrep type name the guest may be asked for: `^[a-z0-9_+-]{1,32}$`.
/// The guest checks it against the image's type list as well.
pub(super) fn valid_type(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_+-".contains(&b))
}

fn invalid(message: &str) -> SearchOutput {
    SearchOutput {
        status: SearchStatus::InvalidPattern,
        output: message.as_bytes().to_vec(),
        truncated: false,
    }
}

impl WorkspaceService {
    /// A backend search bounded by [`SEARCH_CALL_MS`] (or the call timeout
    /// when that is longer).
    async fn bounded_search<T>(
        &self,
        what: &str,
        call: impl Future<Output = Result<T, SandboxError>>,
    ) -> Result<T, SandboxError> {
        let limit = self.config.call_timeout_ms.max(SEARCH_CALL_MS);
        tokio::select! {
            biased;
            outcome = call => outcome,
            () = self.pause.pause(limit) => Err(SandboxError::Backend {
                reason: format!("{what} did not answer within {limit} ms"),
            }),
        }
    }

    /// Files below a directory whose path matches `request.pattern`, newest
    /// first, at most [`FIND_MAX_RESULTS`]. `request.root` and
    /// `request.path` name the directory as a tool names a file: below
    /// `/workspace` relative to the binding's folder. Hidden and ignored
    /// files are listed, `.git` is not, and links are never followed.
    pub async fn find(
        &self,
        binding: &Binding,
        agent: &AgentId,
        request: FindFiles,
    ) -> Result<FoundFiles, SandboxError> {
        check_text("glob", &request.pattern)?;
        let dir = FileRef {
            root: request.root,
            path: request.path,
        };
        let dir = paths::resolve(binding.folder.as_ref(), &dir)?;
        let Some((workspace, handle)) = self.read_machine(binding, agent).await? else {
            return Ok(FoundFiles {
                status: SearchStatus::NoMatch,
                paths: Vec::new(),
                truncated: false,
            });
        };
        let request = FindFiles {
            root: dir.root,
            path: dir.path,
            pattern: request.pattern,
            max_results: request.max_results.clamp(1, FIND_MAX_RESULTS),
        };
        let call = self.backend.find(&handle, &request);
        let mut found = self.bounded_search("find", call).await?;
        let max = request.max_results as usize;
        if found.paths.len() > max {
            found.paths.truncate(max);
            found.truncated = true;
        }
        self.touched(&workspace).await;
        Ok(found)
    }

    /// A ripgrep search below a directory, sorted by path. `request.root`
    /// and `request.path` name the directory as in
    /// [`WorkspaceService::find`]; the context, offset and byte bounds are
    /// cut to the service's limits. A pattern or glob over
    /// [`SEARCH_PATTERN_MAX_BYTES`] is `SearchLimit`; a type name outside
    /// `^[a-z0-9_+-]{1,32}$` answers `InvalidPattern` without reaching the
    /// guest.
    pub async fn search(
        &self,
        binding: &Binding,
        agent: &AgentId,
        request: SearchFiles,
    ) -> Result<SearchOutput, SandboxError> {
        check_text("pattern", &request.pattern)?;
        if let Some(glob) = &request.glob {
            check_text("glob", glob)?;
        }
        if request
            .file_type
            .as_deref()
            .is_some_and(|name| !valid_type(name))
        {
            return Ok(invalid("unrecognized file type"));
        }
        let dir = FileRef {
            root: request.root,
            path: request.path.clone(),
        };
        let dir = paths::resolve(binding.folder.as_ref(), &dir)?;
        let Some((workspace, handle)) = self.read_machine(binding, agent).await? else {
            return Ok(SearchOutput {
                status: SearchStatus::NoMatch,
                output: Vec::new(),
                truncated: false,
            });
        };
        let request = SearchFiles {
            root: dir.root,
            path: dir.path,
            before_context: request.before_context.min(SEARCH_CONTEXT_MAX),
            after_context: request.after_context.min(SEARCH_CONTEXT_MAX),
            max_bytes: request.max_bytes.clamp(1, SEARCH_MAX_BYTES),
            ..request
        };
        let call = self.backend.search(&handle, &request);
        let mut output = self.bounded_search("search", call).await?;
        let max = usize::try_from(request.max_bytes).unwrap_or(usize::MAX);
        if output.output.len() > max {
            output.output.truncate(max);
            output.truncated = true;
        }
        self.touched(&workspace).await;
        Ok(output)
    }

    /// Up to `limit_bytes` (at most [`READ_TEXT_CHUNK_MAX_BYTES`]) of a
    /// file of at most `READ_FILE_MAX_BYTES` from `offset`, for a read by
    /// lines that the caller composes and bounds itself. A binary file
    /// answers its size and type, no bytes, as `read_file` does.
    pub async fn read_text(
        &self,
        binding: &Binding,
        agent: &AgentId,
        file: &FileRef,
        offset: u64,
        limit_bytes: u64,
    ) -> Result<FileChunk, SandboxError> {
        let target = paths::resolve(binding.folder.as_ref(), file)?;
        let Some((workspace, handle)) = self.read_machine(binding, agent).await? else {
            return Err(SandboxError::NotFound {
                what: paths::display(&target),
            });
        };
        let request = ReadFile {
            root: target.root,
            path: target.path,
            offset,
            limit_bytes: limit_bytes.clamp(1, READ_TEXT_CHUNK_MAX_BYTES),
            max_file_bytes: READ_FILE_MAX_BYTES,
            raw: false,
        };
        let chunk = self.read_call(&handle, &request).await?;
        self.touched(&workspace).await;
        Ok(chunk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_names_follow_the_adr_pattern() {
        for good in ["rust", "py", "c++", "objective-c", "x_1"] {
            assert!(valid_type(good), "{good}");
        }
        for bad in [
            "",
            "Rust",
            "x --type-add",
            "--pre=x",
            "a/b",
            &"x".repeat(33),
        ] {
            assert!(!valid_type(bad), "{bad}");
        }
    }
}
