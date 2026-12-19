//! Commands: what is sent, how it runs, what comes back.

use crate::error::{HostError, InputError, LimitKind};
use crate::ids::{OperationId, Sha256};
use crate::limits::{COMMAND_MAX_BYTES, EXEC_TIMEOUT_MAX_MS};
use crate::path::{RelPath, RemoteRoot};

/// Whether an operation may change the host. The caller classifies it (the
/// toolpack with the ADR 0044 analysis); doubt is `Changing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Effect {
    /// Reads only. Never coordinated, never blocked by a writer.
    ReadOnly,
    /// May change files or processes. One per overlapping root at a time.
    Changing,
}

/// One command for the host. It runs under `/bin/sh -c` in its own process
/// group, in `cwd` below `root`, with no terminal and no forwarded
/// environment (ADR 0058 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    /// Identity of the run; dispatch is idempotent on it.
    pub operation_id: OperationId,
    /// Digest of the canonical arguments; the same id with another digest
    /// is a conflict.
    pub args_digest: Sha256,
    /// The working root.
    pub root: RemoteRoot,
    /// The folder to start in, below `root`.
    pub cwd: RelPath,
    /// Shell text.
    pub command: String,
    /// Wall-clock limit; the process group is killed when it passes.
    pub timeout_ms: u64,
}

impl CommandRequest {
    /// Checks the bounds every transport relies on.
    pub fn validate(&self) -> Result<(), HostError> {
        if self.command.trim().is_empty() {
            return Err(InputError::new("command", "must not be empty").into());
        }
        if self.command.contains('\0') {
            return Err(InputError::new("command", "must not contain NUL").into());
        }
        if self.command.len() > COMMAND_MAX_BYTES {
            return Err(HostError::LimitExceeded {
                kind: LimitKind::Command,
                context: format!("{} bytes", self.command.len()),
            });
        }
        if self.timeout_ms == 0 || self.timeout_ms > EXEC_TIMEOUT_MAX_MS {
            return Err(HostError::LimitExceeded {
                kind: LimitKind::Timeout,
                context: format!("{} ms", self.timeout_ms),
            });
        }
        Ok(())
    }
}

/// The state of a command as the host's evidence shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandState {
    /// The host has no record of this operation id.
    Unknown,
    /// Started and not finished.
    Running,
    /// Ended with an exit code.
    Exited(i32),
    /// Ended by a signal it did not get from a cancel or the timeout.
    Signalled(i32),
    /// Killed at its timeout.
    TimedOut,
    /// Killed by a cancel.
    Cancelled,
}

impl CommandState {
    /// True once the command can produce no more effects.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Unknown | Self::Running)
    }
}

/// The answer to a dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchAck {
    /// The state right after the dispatch.
    pub state: CommandState,
    /// True when the host already had this operation and started nothing.
    pub replayed: bool,
}

/// Output and state after a sequence number. Stdout and stderr are merged
/// in the order the host recorded them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// The state.
    pub state: CommandState,
    /// Output bytes after the requested sequence, at most `limit_bytes`.
    pub output: Vec<u8>,
    /// Sequence to pass to the next observe.
    pub next_seq: u64,
    /// True when no more output will follow.
    pub eof: bool,
}
