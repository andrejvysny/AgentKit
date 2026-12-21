//! The transport port: sessions to remote hosts, commands and files on
//! them. Implemented by a scriptable fake in `agentkit-testkit` and by
//! `agentkit-ssh`; one conformance suite runs on both.
//!
//! A transport owns no durable truth the service relies on: the operation
//! identity comes from the caller and the journal is the service's. What a
//! transport must keep is evidence on the host itself, so that a command
//! dispatched before a link dropped can be observed after a reconnect.

use async_trait::async_trait;

use crate::command::{CommandRequest, DispatchAck, Observation};
use crate::credential::HostCredential;
use crate::error::HostError;
use crate::files::{
    FileChunk, FileStat, FindFiles, FoundFiles, ListEntries, Listing, ReadFile, SearchFiles,
    SearchOutput, WriteFile, WriteReceipt,
};
use crate::ids::{HostIdentityPin, OperationId};
use crate::path::{RelPath, RemoteRoot};
use crate::target::{HostDescriptor, HostSession, HostTarget, PresentedHostKey};

/// Sessions to remote hosts. Every method that takes a [`HostSession`]
/// refuses one this transport did not open, or has since closed or lost,
/// with [`HostError::NotConnected`].
///
/// Paths: a path is resolved below its root on the host. A path whose
/// resolution leaves the root (through a link, in any segment) is refused
/// with [`HostError::OutsideRoot`] before anything is read or written.
/// Listings, finds and searches never follow links.
#[async_trait]
pub trait HostTransport: Send + Sync {
    /// What this transport is. Read once at composition.
    fn describe(&self) -> HostDescriptor;

    /// Connect without trusting the host and report the key it presents.
    /// Sends no credential and opens no session. Used once, so the owner
    /// can compare the fingerprint before it is pinned.
    async fn probe(&self, target: &HostTarget) -> Result<PresentedHostKey, HostError>;

    /// Open a session. The host key is checked against `pin` before the
    /// credential is sent: a mismatch is [`HostError::IdentityChanged`] and
    /// sends nothing. Agent forwarding, port forwarding, X11, environment
    /// passing and terminals are never requested.
    async fn connect(
        &self,
        target: &HostTarget,
        pin: &HostIdentityPin,
        credential: HostCredential,
    ) -> Result<HostSession, HostError>;

    /// Close a session. Idempotent. Commands it started keep running and
    /// can be observed from a later session.
    async fn disconnect(&self, session: &HostSession);

    /// Start a command, or return the existing state. Idempotent on
    /// `operation_id`: the same id with the same `args_digest` starts
    /// nothing and answers `replayed: true`; another digest is
    /// [`HostError::OperationConflict`]. A link lost during the call is
    /// [`HostError::Disconnected`]: the command may or may not run.
    async fn dispatch(
        &self,
        session: &HostSession,
        request: &CommandRequest,
    ) -> Result<DispatchAck, HostError>;

    /// State and merged output after `after_seq`, at most `limit_bytes`.
    /// Never waits for completion. An id the host has no evidence of is
    /// [`crate::CommandState::Unknown`], not an error. Works from any
    /// session of the same host and account.
    async fn observe(
        &self,
        session: &HostSession,
        operation_id: &OperationId,
        after_seq: u64,
        limit_bytes: u64,
    ) -> Result<Observation, HostError>;

    /// End the command's whole process group: TERM, then KILL after a grace
    /// period. Returns once the request is delivered; the result is read
    /// with `observe`. Idempotent; an unknown or finished id is a no-op.
    async fn cancel(
        &self,
        session: &HostSession,
        operation_id: &OperationId,
    ) -> Result<(), HostError>;

    /// Kind, size and modification time of a path. Does not follow a final
    /// link.
    async fn stat(
        &self,
        session: &HostSession,
        root: &RemoteRoot,
        path: &RelPath,
    ) -> Result<FileStat, HostError>;

    /// Part of a file, bounded by the request.
    async fn read_file(
        &self,
        session: &HostSession,
        request: &ReadFile,
    ) -> Result<FileChunk, HostError>;

    /// One folder, sorted by name, bounded by the request.
    async fn list(
        &self,
        session: &HostSession,
        request: &ListEntries,
    ) -> Result<Listing, HostError>;

    /// Files matching a glob, sorted, bounded by the request.
    async fn find(
        &self,
        session: &HostSession,
        request: &FindFiles,
    ) -> Result<FoundFiles, HostError>;

    /// Lines containing a fixed string, bounded by the request.
    async fn search(
        &self,
        session: &HostSession,
        request: &SearchFiles,
    ) -> Result<SearchOutput, HostError>;

    /// Replace one file atomically (temporary file, then rename) after
    /// checking `expect` against the current content. A failed
    /// precondition is [`HostError::WriteConflict`] and writes nothing.
    async fn write_file(
        &self,
        session: &HostSession,
        request: &WriteFile,
    ) -> Result<WriteReceipt, HostError>;
}
