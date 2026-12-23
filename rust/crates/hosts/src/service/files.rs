//! File calls of the host service. Reads change nothing and are not
//! journaled; a write is an operation like a command.

use crate::error::HostError;
use crate::files::{
    FileChunk, FileStat, FindFiles, FoundFiles, ListEntries, Listing, ReadFile, SearchFiles,
    SearchOutput, WriteExpectation, WriteFile,
};
use crate::ids::{OperationId, Sha256};
use crate::operation::{NewOperation, OperationKind, OperationOutcome, OperationUpdate};
use crate::path::RelPath;

use super::sessions::CallFailure;
use super::{Dispatched, HostBinding, HostService};
use crate::command::Effect;

/// One whole-file write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteRequest {
    /// The governance `execution_id`.
    pub operation_id: OperationId,
    /// Digest of the canonical arguments.
    pub args_digest: Sha256,
    /// The file below the root.
    pub path: RelPath,
    /// The new content.
    pub bytes: Vec<u8>,
    /// The precondition on the current content.
    pub expect: WriteExpectation,
}

impl HostService {
    /// Kind, size and modification time of a path below the root.
    pub async fn stat(&self, binding: &HostBinding, path: &RelPath) -> Result<FileStat, HostError> {
        self.sessions
            .call(binding, |session| {
                let transport = self.transport.clone();
                let root = binding.root.clone();
                let path = path.clone();
                async move { transport.stat(&session, &root, &path).await }
            })
            .await
            .map_err(CallFailure::into_error)
    }

    /// Part of a file below the root.
    pub async fn read_file(
        &self,
        binding: &HostBinding,
        path: RelPath,
        offset: u64,
        limit_bytes: u64,
    ) -> Result<FileChunk, HostError> {
        let request = ReadFile {
            root: binding.root.clone(),
            path,
            offset,
            limit_bytes,
        };
        request.validate()?;
        self.sessions
            .call(binding, |session| {
                let transport = self.transport.clone();
                let request = request.clone();
                async move { transport.read_file(&session, &request).await }
            })
            .await
            .map_err(CallFailure::into_error)
    }

    /// One folder below the root.
    pub async fn list(
        &self,
        binding: &HostBinding,
        path: RelPath,
        max_entries: u32,
    ) -> Result<Listing, HostError> {
        let request = ListEntries {
            root: binding.root.clone(),
            path,
            max_entries,
        };
        request.validate()?;
        self.sessions
            .call(binding, |session| {
                let transport = self.transport.clone();
                let request = request.clone();
                async move { transport.list(&session, &request).await }
            })
            .await
            .map_err(CallFailure::into_error)
    }

    /// Files matching a glob below `path`.
    pub async fn find(
        &self,
        binding: &HostBinding,
        path: RelPath,
        glob: String,
        max_results: u32,
    ) -> Result<FoundFiles, HostError> {
        let request = FindFiles {
            root: binding.root.clone(),
            path,
            glob,
            max_results,
        };
        request.validate()?;
        self.sessions
            .call(binding, |session| {
                let transport = self.transport.clone();
                let request = request.clone();
                async move { transport.find(&session, &request).await }
            })
            .await
            .map_err(CallFailure::into_error)
    }

    /// Lines containing a fixed string below `path`.
    pub async fn search(
        &self,
        binding: &HostBinding,
        path: RelPath,
        needle: String,
        case_sensitive: bool,
        max_matches: u32,
    ) -> Result<SearchOutput, HostError> {
        let request = SearchFiles {
            root: binding.root.clone(),
            path,
            needle,
            case_sensitive,
            max_matches,
        };
        request.validate()?;
        self.sessions
            .call(binding, |session| {
                let transport = self.transport.clone();
                let request = request.clone();
                async move { transport.search(&session, &request).await }
            })
            .await
            .map_err(CallFailure::into_error)
    }

    /// Record and perform a write. A replay sends nothing and returns the
    /// row (or refuses, as [`HostService::run`] does). A refusal before anything was sent (a failed precondition
    /// included) settles the row as not started; a lost link leaves it
    /// uncertain until the owner abandons it.
    pub async fn write(
        &self,
        binding: &HostBinding,
        write: WriteRequest,
    ) -> Result<Dispatched, HostError> {
        let request = WriteFile {
            operation_id: write.operation_id,
            args_digest: write.args_digest,
            root: binding.root.clone(),
            path: write.path,
            bytes: write.bytes,
            expect: write.expect,
        };
        request.validate()?;
        let new = NewOperation {
            id: request.operation_id.clone(),
            host_id: binding.target.host_id.clone(),
            root: binding.root.clone(),
            kind: OperationKind::Write,
            effect: Effect::Changing,
            args_digest: request.args_digest.clone(),
        };
        if let Some(existing) = self.record(&new).await? {
            return Ok(existing);
        }
        let id = request.operation_id.clone();
        let pending = self.pending(&id);
        let answer = self
            .sessions
            .call(binding, |session| {
                let transport = self.transport.clone();
                let request = request.clone();
                async move { transport.write_file(&session, &request).await }
            })
            .await;
        let settled = match answer {
            Ok(receipt) => self
                .advance(
                    &id,
                    OperationUpdate::finished(OperationOutcome::Written {
                        size: receipt.size,
                        sha256: receipt.sha256,
                    }),
                )
                .await
                .map(|operation| Dispatched {
                    operation,
                    replayed: false,
                }),
            Err(failure) => Err(self.settle_failed_send(&id, failure).await),
        };
        pending.disarm();
        settled
    }
}
