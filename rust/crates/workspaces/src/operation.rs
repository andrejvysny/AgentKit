//! Mutating operations: what the host asks a backend to do, the guest's
//! view of its state, and the attribution projection the service keeps.
//! The durable execution ledger stays the authority for replay; the
//! projection is for attribution, the activity list and recovery.

use serde::{Deserialize, Serialize};

use crate::error::RepositoryError;
use crate::ids::{AgentId, Generation, OperationId, Sha256, WorkspaceId};
use crate::limits::OutputLimit;
use crate::path::{PathRoot, RelPath};

/// The state of one operation, including a definitive pre-dispatch refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OperationState {
    /// The original dispatch was definitively refused before any effect.
    /// This host receipt cannot be inferred from a missing guest record.
    NotDispatched,
    /// The guest recorded the operation; it has not started.
    Accepted,
    /// The process tree is alive.
    Running,
    /// Exited with status 0.
    Succeeded {
        /// Exit status.
        exit: i32,
    },
    /// Exited non-zero or was killed by a signal.
    Failed {
        /// Exit status, when it exited.
        exit: Option<i32>,
        /// Signal number, when one ended it.
        signal: Option<i32>,
    },
    /// The guest ended it at its deadline.
    TimedOut,
    /// Ended by a cancel request.
    Cancelled,
    /// Ended because its output passed the log limit.
    OutputLimit,
    /// The guest has no record of this id in this generation.
    Unknown,
}

impl OperationState {
    /// True for a receipt: the operation ended and will not change again.
    /// `Unknown` is not terminal: it is the absence of a receipt.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            OperationState::NotDispatched
                | OperationState::Succeeded { .. }
                | OperationState::Failed { .. }
                | OperationState::TimedOut
                | OperationState::Cancelled
                | OperationState::OutputLimit
        )
    }

    /// The exit status, when the operation exited.
    pub fn exit(&self) -> Option<i32> {
        match self {
            OperationState::Succeeded { exit } => Some(*exit),
            OperationState::Failed { exit, .. } => *exit,
            _ => None,
        }
    }
}

/// The service's lifecycle phase of an operation, stored in the projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum OperationPhase {
    /// Written before the backend is asked to dispatch: it may have started.
    Dispatching,
    /// The backend acknowledged it; output is read by sequence.
    Running,
    /// A receipt was read. The inner state is always terminal
    /// ([`OperationPhase::is_valid`]).
    Terminal(OperationState),
    /// No receipt could be read and the operation may have run. Never
    /// re-run; a late receipt may still settle it.
    Uncertain,
    /// Ended by a desktop quit (F-13): the quit cancelled it and its
    /// receipt was read within the grace. The inner state is that receipt
    /// and is always terminal.
    Interrupted(OperationState),
}

impl OperationPhase {
    /// `Terminal` of a terminal state; `None` for a non-terminal one.
    pub fn terminal(state: OperationState) -> Option<OperationPhase> {
        state
            .is_terminal()
            .then_some(OperationPhase::Terminal(state))
    }

    /// Only terminal receipts settle a row. A refusal cannot be interrupted.
    pub fn is_valid(&self) -> bool {
        match self {
            OperationPhase::Interrupted(OperationState::NotDispatched) => false,
            OperationPhase::Terminal(state) | OperationPhase::Interrupted(state) => {
                state.is_terminal()
            }
            _ => true,
        }
    }

    /// True once a receipt settled the operation; it never changes again.
    pub fn is_settled(&self) -> bool {
        matches!(
            self,
            OperationPhase::Terminal(_) | OperationPhase::Interrupted(_)
        )
    }

    /// True while the operation may still be running in the guest under the
    /// service's watch (`Dispatching` or `Running`).
    pub fn is_open(&self) -> bool {
        matches!(self, OperationPhase::Dispatching | OperationPhase::Running)
    }

    /// The transition rule every repository enforces: a settled phase never
    /// changes, `Uncertain` may only be settled by a late receipt, and no
    /// phase returns to `Dispatching`.
    pub fn can_transition_to(&self, next: &OperationPhase) -> bool {
        if !next.is_valid() {
            return false;
        }
        match self {
            OperationPhase::Dispatching => !matches!(next, OperationPhase::Dispatching),
            OperationPhase::Running => !matches!(
                next,
                OperationPhase::Dispatching
                    | OperationPhase::Terminal(OperationState::NotDispatched)
            ),
            OperationPhase::Uncertain => next.is_settled(),
            OperationPhase::Terminal(_) | OperationPhase::Interrupted(_) => false,
        }
    }

    /// The exit status of a settled operation, when it exited.
    pub fn exit(&self) -> Option<i32> {
        match self {
            OperationPhase::Terminal(state) | OperationPhase::Interrupted(state) => state.exit(),
            _ => None,
        }
    }
}

/// Which kind of mutating operation a projection row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKindTag {
    /// A shell command.
    Exec,
    /// A file write (including a copy-in and an unpack).
    WriteFile,
}

/// The attribution projection of one operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    /// The ledger's `execution_id`.
    pub id: OperationId,
    /// The workspace it ran in.
    pub workspace_id: WorkspaceId,
    /// The machine generation it was dispatched to.
    pub generation: Generation,
    /// Command or write.
    pub kind: OperationKindTag,
    /// The agent that ran it.
    pub actor_agent_id: AgentId,
    /// The run that ran it.
    pub run_id: String,
    /// Service lifecycle phase; `phase.exit()` is the exit status.
    pub phase: OperationPhase,
    /// Epoch milliseconds the row was written (before dispatch).
    pub started_at: i64,
    /// Epoch milliseconds it settled or became uncertain.
    pub ended_at: Option<i64>,
    /// Full command log inside the workspace, under `.sandbox/logs/`.
    pub log_path: Option<RelPath>,
    /// True when output passed a limit.
    pub truncated: bool,
    /// Image digest of the generation it ran on.
    pub image_digest: String,
    /// Command text for an exec, target path for a write.
    pub summary: String,
    /// The ledger's argument hash of the call; the same id with another
    /// hash is a conflict.
    pub args_sha256: Sha256,
}

impl Operation {
    /// Apply a projection update after the repository validates the lease.
    /// A definitive refusal clears the provisional command log location.
    pub fn apply_update(&mut self, update: &OperationUpdate) -> Result<(), RepositoryError> {
        if !self.phase.can_transition_to(&update.phase) {
            return Err(RepositoryError::OperationTransition {
                operation_id: self.id.clone(),
                from: self.phase,
                to: update.phase,
            });
        }
        self.phase = update.phase;
        self.ended_at = update.ended_at.or(self.ended_at);
        if self.phase == OperationPhase::Terminal(OperationState::NotDispatched) {
            self.log_path = None;
            self.truncated = false;
        } else {
            if let Some(path) = &update.log_path {
                self.log_path = Some(path.clone());
            }
            self.truncated |= update.truncated;
        }
        Ok(())
    }

    /// True when `other` describes the same operation: every identity field
    /// matches (times, phase and output fields may differ).
    pub fn same_identity(&self, other: &Operation) -> bool {
        self.id == other.id
            && self.workspace_id == other.workspace_id
            && self.generation == other.generation
            && self.kind == other.kind
            && self.actor_agent_id == other.actor_agent_id
            && self.run_id == other.run_id
            && self.summary == other.summary
            && self.args_sha256 == other.args_sha256
    }
}

/// A change to an operation's projection row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationUpdate {
    /// New phase; must pass [`OperationPhase::can_transition_to`].
    pub phase: OperationPhase,
    /// Set when the phase settles or becomes uncertain; `None` keeps the
    /// stored value.
    pub ended_at: Option<i64>,
    /// Log location, once known. A refusal clears the provisional path.
    pub log_path: Option<RelPath>,
    /// Output passed a limit. A refusal clears this flag.
    pub truncated: bool,
}

/// Permission bits of a written file, at most `0o777` (no set-id bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct FileMode(u32);

/// A mode with bits outside `0o777`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("file mode {0:#o} has bits outside 0o777")]
pub struct FileModeError(pub u32);

impl FileMode {
    /// `rw-r--r--`.
    pub const REGULAR: FileMode = FileMode(0o644);
    /// `rwxr-xr-x`.
    pub const EXECUTABLE: FileMode = FileMode(0o755);

    /// Validate mode bits.
    pub fn new(bits: u32) -> Result<Self, FileModeError> {
        if bits & !0o777 == 0 {
            Ok(Self(bits))
        } else {
            Err(FileModeError(bits))
        }
    }

    /// The bits.
    pub fn bits(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for FileMode {
    type Error = FileModeError;

    fn try_from(bits: u32) -> Result<Self, Self::Error> {
        Self::new(bits)
    }
}

impl From<FileMode> for u32 {
    fn from(mode: FileMode) -> Self {
        mode.0
    }
}

/// Where the bytes of a write come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ByteSource {
    /// The bytes themselves, bounded by the write limit of the caller.
    Inline(Vec<u8>),
}

/// Receipt exit of a write whose target was not the file the caller read
/// (`expected_sha256`, protocol 2): the target is left as it was. Equal
/// to the guest protocol's `EXIT_STALE`.
pub const EXIT_STALE: i32 = 116;
/// Receipt exit of a write or unpack that found the volume full. Equal to
/// the guest protocol's `EXIT_NO_SPACE`.
pub const EXIT_NO_SPACE: i32 = 28;
/// Receipt exit of an unpack whose archive broke a rule (a path leaving
/// the tree, a device, a hard link, a link pointing out, a duplicate).
/// Equal to the guest protocol's `EXIT_UNPACK_REFUSED`.
pub const EXIT_UNPACK_REFUSED: i32 = 22;
/// Receipt exit of an unpack over a limit (entries, one file, total).
/// Equal to the guest protocol's `EXIT_UNPACK_TOO_LARGE`.
pub const EXIT_UNPACK_TOO_LARGE: i32 = 27;
/// Largest tar stream one unpack takes: 1.5 GiB, room for 1 GiB of
/// content and the headers of 50,000 entries.
pub const UNPACK_STREAM_MAX_BYTES: u64 = 1536 * 1024 * 1024;

/// A source of an unpack's tar stream that can be read from the start
/// more than once: once to hash and once to send, or again after a
/// redelivery. The stream is never held in memory whole.
pub trait ArchiveBytes: Send + Sync {
    /// A reader positioned at the first byte of the stream.
    fn open(&self) -> std::io::Result<Box<dyn std::io::Read + Send>>;
}

/// The tar stream of an unpack. Two sources are equal only when they are
/// the same source.
#[derive(Clone)]
pub struct ArchiveSource(std::sync::Arc<dyn ArchiveBytes>);

impl ArchiveSource {
    /// Wrap a source.
    pub fn new(bytes: std::sync::Arc<dyn ArchiveBytes>) -> Self {
        Self(bytes)
    }

    /// A reader at the start of the stream.
    pub fn open(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        self.0.open()
    }
}

impl std::fmt::Debug for ArchiveSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ArchiveSource(..)")
    }
}

impl PartialEq for ArchiveSource {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ArchiveSource {}

/// What one mutating operation does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationKind {
    /// Run shell text through the image's non-login shell.
    Exec {
        /// Shell text.
        command: String,
        /// Working directory below `/workspace`. The guest creates it when
        /// missing (a chat's folder at that chat's first use, D-35).
        cwd: RelPath,
        /// Deadline the guest enforces itself.
        timeout_ms: u64,
        /// What the guest keeps of the output before it ends the command.
        output_limit: OutputLimit,
    },
    /// Atomically replace one file, creating parent directories.
    WriteFile {
        /// The tree `path` is below (`/workspace` or `/home/agent`).
        root: PathRoot,
        /// Target below `root`.
        path: RelPath,
        /// Digest of `bytes`; the guest verifies it before the rename.
        sha256: Sha256,
        /// Content.
        bytes: ByteSource,
        /// Mode of the written file.
        mode: FileMode,
        /// Compare-and-swap (guest protocol 2): the digest the target
        /// must still have just before the rename. A target that is
        /// missing, not a regular file or changed is left alone and the
        /// receipt is `failed` with [`EXIT_STALE`].
        expected_sha256: Option<Sha256>,
    },
    /// Create one directory from a tar stream (guest protocol 2). The
    /// directory must not exist; it appears whole or not at all.
    Unpack {
        /// The tree `path` is below.
        root: PathRoot,
        /// The directory to create.
        path: RelPath,
        /// Digest of the whole stream; the guest verifies it before the
        /// rename.
        sha256: Sha256,
        /// Length of the stream, at most [`UNPACK_STREAM_MAX_BYTES`].
        size: u64,
        /// The stream.
        source: ArchiveSource,
    },
}

impl OperationKind {
    /// The projection tag. An unpack writes files and records as
    /// [`OperationKindTag::WriteFile`], as a copy-in does.
    pub fn tag(&self) -> OperationKindTag {
        match self {
            OperationKind::Exec { .. } => OperationKindTag::Exec,
            OperationKind::WriteFile { .. } | OperationKind::Unpack { .. } => {
                OperationKindTag::WriteFile
            }
        }
    }

    /// The lowest guest protocol that carries this operation: 2 for an
    /// unpack and a compare-and-swap write, else 1.
    pub fn guest_protocol(&self) -> u32 {
        match self {
            OperationKind::Unpack { .. }
            | OperationKind::WriteFile {
                expected_sha256: Some(_),
                ..
            } => 2,
            OperationKind::Exec { .. } | OperationKind::WriteFile { .. } => 1,
        }
    }
}

/// One mutating operation handed to a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRequest {
    /// The ledger's `execution_id` (INV-2).
    pub id: OperationId,
    /// Target workspace.
    pub workspace_id: WorkspaceId,
    /// Generation the caller believes current; a stale one is refused.
    pub generation: Generation,
    /// Writer epoch from the last successful lease renewal.
    pub fence_epoch: u64,
    /// Exclusive host deadline in epoch milliseconds. Never compare this
    /// with a guest wall clock.
    pub lease_expires_at: i64,
    /// The ledger's argument hash; the same id with another hash is a
    /// conflict.
    pub args_sha256: Sha256,
    /// What to do.
    pub kind: OperationKind,
}

#[cfg(test)]
mod tests;
