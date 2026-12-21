//! The host ports of the pack: where a run's sandbox comes from, where an
//! approved export goes, and for a bound Coding session (ADR 0055 §4, §5)
//! where a clean clone's files come from and where a git export proposal
//! goes. OneMind implements them; tests use fakes or the reference git
//! implementations in [`crate::git`].

use agentkit_governance::{GovernanceResult, ToolContributionContext};
use agentkit_workspaces::{
    AgentId, Binding, ExportFile, ObjectFormat, ObjectId, PatchFile, Sha256, TreeEntry,
    WorkspaceKey,
};
use async_trait::async_trait;

use crate::git::{GitFlowError, SessionName};
use crate::mode::SandboxMode;

/// A run's sandbox attachment, pinned by the host at admission (D-24). The
/// model never chooses it: no tool takes a workspace argument (SBX-11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxBinding {
    /// Which workspace and which folder in it.
    pub binding: Binding,
    /// The agent the run acts as (attribution, membership, lease holder).
    pub agent_id: AgentId,
    /// The run's permission mode in the sandbox (a chat turn is
    /// [`SandboxMode::AskBeforeChanges`]). A `CodingPermissionAuthority`
    /// given to the pack overrides it with the session's live mode.
    pub mode: SandboxMode,
}

/// The host's answer to "which sandbox is this run attached to". Asked when
/// the tools are staged (no answer, no tools) and again by every tool body,
/// which refuses `sandbox_not_attached` when the answer is gone or changed.
/// An `Err` fails closed: the tools are not staged, a body refuses.
#[async_trait]
pub trait SandboxBindingResolver: Send + Sync {
    /// The pinned attachment of the run `context` stages, if any.
    async fn binding(
        &self,
        context: &ToolContributionContext,
    ) -> GovernanceResult<Option<SandboxBinding>>;
}

/// Where an approved export comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportContext {
    /// The durable `execution_id` of the export call; the same id means the
    /// same export, so a host can deduplicate.
    pub execution_id: String,
    /// The run that exported.
    pub run_id: String,
    /// The chat of the run, when it has one.
    pub chat_id: Option<String>,
    /// The model's tool call.
    pub tool_call_id: Option<String>,
    /// The agent that exported.
    pub agent_id: AgentId,
    /// The workspace it came from.
    pub workspace_key: WorkspaceKey,
    /// The file inside the guest, for example `/workspace/chats/c1/out.csv`.
    pub path: String,
}

/// What the host made of an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportKind {
    /// A file the user can download.
    File,
    /// An artifact shown in the product.
    Artifact,
}

impl ExportKind {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            ExportKind::File => "file",
            ExportKind::Artifact => "artifact",
        }
    }
}

/// The host's receipt of an export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReceipt {
    /// The host's id of the stored file or artifact.
    pub file_id: String,
    /// What it became.
    pub kind: ExportKind,
}

/// Why the host did not take an export.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExportSinkError {
    /// The host refuses this export (type, size, policy).
    #[error("export refused: {reason}")]
    Refused {
        /// Why, for the model.
        reason: String,
    },
    /// The host could not store it.
    #[error("export failed: {reason}")]
    Failed {
        /// Why, for the model.
        reason: String,
    },
}

impl ExportSinkError {
    /// The tool result code.
    pub fn code(&self) -> &'static str {
        match self {
            ExportSinkError::Refused { .. } => "export_refused",
            ExportSinkError::Failed { .. } => "export_failed",
        }
    }
}

/// The host side of `sandbox_export_file`: receives the exact bytes the
/// owner approved (or, in Full access, the bytes read), once per admitted
/// call.
#[async_trait]
pub trait SandboxExportSink: Send + Sync {
    /// Store `file` for the user under `title`.
    async fn export(
        &self,
        context: &ExportContext,
        file: ExportFile,
        title: &str,
    ) -> Result<ExportReceipt, ExportSinkError>;
}

/// Which commit a clean clone starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoBase {
    /// The repository's `HEAD` when the clone is made.
    Head,
    /// A commit the consumer pinned.
    Commit(ObjectId),
}

/// One tracked entry at the base commit with its blob size (`None` for a
/// gitlink, which has no blob).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoEntry {
    /// Mode, path and object id, as `git ls-tree -r` lists them.
    pub entry: TreeEntry,
    /// The blob's size in bytes.
    pub size: Option<u64>,
}

/// The tracked files of a repository at one commit: nothing untracked,
/// ignored or from `.git` (ADR 0055 §4, "How the host reads the
/// repository").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoListing {
    /// The repository's object format.
    pub format: ObjectFormat,
    /// The base commit.
    pub commit: ObjectId,
    /// Its tree, gitlinks included.
    pub tree: ObjectId,
    /// Every entry, in `ls-tree` order.
    pub entries: Vec<RepoEntry>,
}

/// Where a clean clone's tracked files come from. Reads objects only: a
/// listing of the base commit's tree and the bytes of its blobs. The
/// workspace service never sees git; the reference implementation is
/// [`crate::git::GitRepoSource`].
#[async_trait]
pub trait SandboxRepoSource: Send + Sync {
    /// The tracked entries at `base`. A base that does not resolve to a
    /// commit is `clone_base_missing`.
    async fn list(&self, base: &RepoBase) -> Result<RepoListing, GitFlowError>;

    /// The bytes of the blobs `ids`, in order. Each must be a blob whose id
    /// is the hash of the bytes returned; the caller bounds the total.
    async fn blobs(
        &self,
        format: ObjectFormat,
        ids: &[ObjectId],
    ) -> Result<Vec<Vec<u8>>, GitFlowError>;
}

/// A validated git export, handed to the host as a proposal (ADR 0055 §5,
/// "The proposal card"). Accepting it is the owner's decision, in every
/// mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchProposal {
    /// The export's operation id; the same id is the same proposal.
    pub operation_id: String,
    /// The session the clone belongs to.
    pub session: SessionName,
    /// The agent whose turn produced it.
    pub agent_id: AgentId,
    /// The workspace it came from.
    pub workspace_key: WorkspaceKey,
    /// The patch, exactly as validated.
    pub patch: Vec<u8>,
    /// SHA-256 of `patch`; an accept binds to it.
    pub sha256: Sha256,
    /// The host commit the export base corresponds to.
    pub host_base_commit: ObjectId,
    /// The tree the patch is against; an accept binds to it.
    pub export_base_tree: ObjectId,
    /// The guest's tree after the turn (gitlinks left out).
    pub new_tree: ObjectId,
    /// The parsed file list, for the card.
    pub files: Vec<PatchFile>,
}

/// The host's receipt of a proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchReceipt {
    /// The host's id of the proposal.
    pub proposal_id: String,
}

/// Why the host did not take a proposal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PatchSinkError {
    /// The host refuses this proposal (policy, session gone).
    #[error("proposal refused: {reason}")]
    Refused {
        /// Why.
        reason: String,
    },
    /// The host could not store it.
    #[error("proposal failed: {reason}")]
    Failed {
        /// Why.
        reason: String,
    },
}

impl PatchSinkError {
    /// The result code: the export codes, which a proposal shares.
    pub fn code(&self) -> &'static str {
        match self {
            PatchSinkError::Refused { .. } => "export_refused",
            PatchSinkError::Failed { .. } => "export_failed",
        }
    }
}

/// The host side of a git export, the sibling of [`SandboxExportSink`]:
/// receives each valid patch once per operation id.
#[async_trait]
pub trait SandboxPatchSink: Send + Sync {
    /// Record `proposal` for the owner's decision.
    async fn propose(&self, proposal: PatchProposal) -> Result<PatchReceipt, PatchSinkError>;
}

/// Exact scope an owner approved for accepting a guest patch. Approval
/// implementations must consume a matching grant atomically and once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchAcceptanceScope {
    pub session: String,
    pub agent_id: AgentId,
    pub host_base_commit: String,
    pub sha256: Sha256,
    pub files: Vec<String>,
}

/// Owner approval gate for accepting a patch into the host repository.
#[async_trait]
pub trait SandboxPatchAcceptance: Send + Sync {
    /// Atomically consume the single-use grant for this exact scope.
    /// Implementations return false when no fresh matching grant exists.
    async fn consume(&self, scope: &PatchAcceptanceScope) -> bool;
}
