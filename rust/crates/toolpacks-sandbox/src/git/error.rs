//! Why a clean-clone copy-in or a git export did not happen (ADR 0055 §4,
//! §5). Every variant has a fixed code with a row in the failure table.

use agentkit_workspaces::{PatchRefusal, SandboxError};

use crate::ports::PatchSinkError;

/// A refused or failed clone, export or apply. Each detail is context for
/// the owner; the variant is the discriminant.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitFlowError {
    /// The repository at the base is over a copy-in limit (entries, total
    /// bytes, one file, a path).
    #[error("clone too large: {detail}")]
    CloneTooLarge {
        /// Which limit, and by how much.
        detail: String,
    },
    /// A tree entry the guest must never see: a `.git` path, an escaping
    /// or non-normal path, a link target leaving the clone, an entry type
    /// git should not list.
    #[error("clone refused at {path}: {detail}")]
    CloneRefused {
        /// The entry, escaped.
        path: String,
        /// Why.
        detail: String,
    },
    /// The guest's base commit does not hold the tree the host listed.
    #[error("clone tree mismatch: expected {expected}, guest has {found}")]
    CloneTreeMismatch {
        /// The tree id the host computed.
        expected: String,
        /// What the guest reported.
        found: String,
    },
    /// The base commit is gone: from the host repository (pruned) or from
    /// the guest clone.
    #[error("clone base missing: {detail}")]
    CloneBaseMissing {
        /// Which base, where.
        detail: String,
    },
    /// The export patch broke a validator rule.
    #[error(transparent)]
    PatchRefused(#[from] PatchRefusal),
    /// Applying the patch on the host base did not give the guest's tree,
    /// or changed something the validated file list does not name.
    #[error("patch tree mismatch: {detail}")]
    PatchTreeMismatch {
        /// What differed.
        detail: String,
    },
    /// A patch has no fresh one-use owner approval for its exact scope.
    #[error("patch acceptance approval required: {detail}")]
    PatchApprovalRequired {
        /// Why the approval is absent or does not match.
        detail: String,
    },
    /// The repository's git configuration cannot be used safely (a filter
    /// driver name that cannot be neutralized, an unreadable config).
    #[error("git config unusable: {detail}")]
    GitConfig {
        /// Why.
        detail: String,
    },
    /// A host git call did not end within its deadline; it was killed.
    #[error("git {command} timed out")]
    GitTimeout {
        /// The git subcommand.
        command: &'static str,
    },
    /// A host or guest git call failed or answered outside its grammar.
    #[error("git {command} failed: {detail}")]
    GitFailed {
        /// The git subcommand or flow step.
        command: &'static str,
        /// Its error, cut.
        detail: String,
    },
    /// A ref the host meant to create exists already, or moved under it.
    #[error("git ref {name} conflict")]
    RefConflict {
        /// The ref.
        name: String,
    },
    /// A guest operation ended with an unknown outcome; neither success
    /// nor failure, never retried under a new id.
    #[error("sandbox operation {operation} has an unknown outcome")]
    Uncertain {
        /// The operation id.
        operation: String,
    },
    /// The workspace service refused or failed.
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    /// The host's patch sink refused or failed.
    #[error(transparent)]
    Sink(#[from] PatchSinkError),
}

impl GitFlowError {
    /// The result code.
    pub fn code(&self) -> &'static str {
        match self {
            GitFlowError::CloneTooLarge { .. } => "clone_too_large",
            GitFlowError::CloneRefused { .. } => "clone_refused",
            GitFlowError::CloneTreeMismatch { .. } => "clone_tree_mismatch",
            GitFlowError::CloneBaseMissing { .. } => "clone_base_missing",
            GitFlowError::PatchRefused(refusal) => refusal.code(),
            GitFlowError::PatchTreeMismatch { .. } => "patch_tree_mismatch",
            GitFlowError::PatchApprovalRequired { .. } => "patch_approval_required",
            GitFlowError::GitConfig { .. } => "git_config_unreadable",
            GitFlowError::GitTimeout { .. } => "git_timeout",
            GitFlowError::GitFailed { .. } | GitFlowError::RefConflict { .. } => "git_failed",
            GitFlowError::Uncertain { .. } => "tool_result_uncertain",
            GitFlowError::Sandbox(error) => error.code(),
            GitFlowError::Sink(error) => error.code(),
        }
    }
}

/// At most 2,000 characters of `text`, for an error detail.
pub(crate) fn cut(text: &str) -> String {
    const MAX: usize = 2_000;
    let text = text.trim();
    match text.char_indices().nth(MAX) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}
