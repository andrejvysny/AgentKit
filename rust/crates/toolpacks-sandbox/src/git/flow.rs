//! The reference driver of a bound Coding session's repository (ADR 0055
//! §4, §5): copy a clean clone in, export the guest's changes as a
//! validated proposal, and accept a proposal as a branch. The host drives
//! every step; no model tool reaches it. Operation ids come from the
//! consumer, one per ledgered step (INV-2).

use std::path::PathBuf;
use std::sync::Arc;

use agentkit_workspaces::{
    AgentId, ArchiveSource, Binding, CloneRecord, CloneState, ExecRequest, FileRef, ObjectFormat,
    ObjectId, OpContext, OperationOutcome, OperationState, PatchBase, RelPath, RepoPathRefusal,
    SandboxError, Settlement, Sha256, TreeEntry, TreeMode, UnpackRequest, WorkspaceService,
    check_repo_path, escape_path, expected_tree_id, validate_patch,
};

use super::apply::{ApplyRequest, GitPatchApplier};
use super::error::{GitFlowError, cut};
use super::session::{SessionName, operation_segment};
use super::spool::SpoolWriter;
use crate::ports::{
    PatchAcceptanceScope, PatchProposal, PatchReceipt, RepoBase, RepoEntry, SandboxPatchAcceptance,
    SandboxPatchSink, SandboxRepoSource,
};

/// Most paths a clone may hold, listed entries and the directories they
/// imply together (the guest's tar limit).
pub const CLONE_ENTRIES_MAX: usize = 50_000;
/// Most bytes of file content a clone may hold.
pub const CLONE_CONTENT_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Largest file a clone may hold.
pub const CLONE_FILE_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Most blob bytes read from the repository in one batch.
const BLOB_BATCH_BYTES: u64 = 64 * 1024 * 1024;
/// The guest's deadline for the export's production step.
const EXPORT_TIMEOUT_MS: u64 = 120_000;
/// The exit the production step uses when the export base is gone.
const EXIT_BASE_MISSING: i32 = 97;
/// Where the guest leaves the export's patch and tree id, below
/// `/workspace` (outside every clone folder).
const EXPORT_DIR: &str = ".sandbox/export";
/// Where the guest leaves a copy-in's base commit and tree ids. Read from a
/// file, not the command's output, so a redelivered (replayed) step still
/// has them.
const CLONE_DIR: &str = ".sandbox/clone";
/// The guest's git with the options of ADR 0055 §5.
const GUEST_GIT: &str = "git -c core.hooksPath=/dev/null -c core.quotePath=true \
     -c diff.noprefix=false -c diff.mnemonicPrefix=false -c diff.relative=false";

/// A copy-in: the binding's folder becomes a clean clone of the host
/// repository at `base`.
#[derive(Debug, Clone, Copy)]
pub struct CloneIn<'a> {
    /// The workspace and the clone's folder (not the root; it must not
    /// exist yet).
    pub binding: &'a Binding,
    /// The session; names the host base pin.
    pub session: &'a SessionName,
    /// The commit to start from.
    pub base: &'a RepoBase,
    /// The ledgered unpack (`clone:<sha256(session, base)>`).
    pub unpack: &'a OpContext,
    /// The ledgered guest commit of the base.
    pub commit: &'a OpContext,
}

/// What a copy-in made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneReport {
    /// The stored record.
    pub record: CloneRecord,
    /// Gitlinks (submodules) left out of the guest, escaped.
    pub left_out: Vec<String>,
    /// Tracked files copied in that match the coding pack's credential
    /// patterns, escaped (ADR 0055 §4, "Tracked secrets"). They are part
    /// of the tree, so they are copied; the report names them.
    pub tracked_secrets: Vec<String>,
    /// False when the same clone was already recorded (a redelivery).
    pub recorded: bool,
}

/// An export of the guest's changes since the export base.
#[derive(Debug, Clone, Copy)]
pub struct ExportIn<'a> {
    /// The workspace and the clone's folder.
    pub binding: &'a Binding,
    /// The session.
    pub session: &'a SessionName,
    /// The ledgered production step (`export:<sha256(session, turn,
    /// sequence)>`).
    pub produce: &'a OpContext,
    /// The ledgered guest pin of the new tree.
    pub pin: &'a OpContext,
}

/// The result of an export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportOutcome {
    /// The guest's tree is the export base: nothing to propose.
    NoChanges,
    /// A valid patch went to the host's sink.
    Proposed {
        /// What the sink received.
        proposal: Box<PatchProposal>,
        /// Its receipt.
        receipt: PatchReceipt,
    },
}

/// An accepted proposal on a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedBranch {
    /// `refs/heads/agentkit/<session>/<n>`.
    pub branch: String,
    /// The new commit.
    pub commit: ObjectId,
    /// The clone record after the export base moved.
    pub record: CloneRecord,
}

/// The driver: the workspace service, the host repository's source and
/// the reference applier, all of one repository.
pub struct GitFlow {
    service: Arc<WorkspaceService>,
    source: Arc<dyn SandboxRepoSource>,
    applier: GitPatchApplier,
    scratch: PathBuf,
    /// Serializes accepts: an accept can be used once, and two concurrent
    /// ones of one proposal must not both make a branch.
    accepts: tokio::sync::Mutex<()>,
    acceptance: Option<Arc<dyn SandboxPatchAcceptance>>,
}

impl GitFlow {
    /// A driver whose copy-in spool goes below `scratch` (absolute, a host
    /// directory outside any guest tree).
    pub fn new(
        service: Arc<WorkspaceService>,
        source: Arc<dyn SandboxRepoSource>,
        applier: GitPatchApplier,
        scratch: impl Into<PathBuf>,
    ) -> Result<Self, GitFlowError> {
        let scratch = scratch.into();
        if !scratch.is_absolute() {
            return Err(GitFlowError::GitConfig {
                detail: "the scratch path must be absolute".to_owned(),
            });
        }
        Self::new_inner(service, source, applier, scratch, None)
    }

    /// A driver with an owner approval gate for patch acceptance. The gate
    /// must atomically consume an exact one-use scope; without it accepts
    /// fail closed.
    pub fn new_with_acceptance(
        service: Arc<WorkspaceService>,
        source: Arc<dyn SandboxRepoSource>,
        applier: GitPatchApplier,
        scratch: impl Into<PathBuf>,
        acceptance: Arc<dyn SandboxPatchAcceptance>,
    ) -> Result<Self, GitFlowError> {
        Self::new_inner(service, source, applier, scratch, Some(acceptance))
    }

    fn new_inner(
        service: Arc<WorkspaceService>,
        source: Arc<dyn SandboxRepoSource>,
        applier: GitPatchApplier,
        scratch: impl Into<PathBuf>,
        acceptance: Option<Arc<dyn SandboxPatchAcceptance>>,
    ) -> Result<Self, GitFlowError> {
        let scratch = scratch.into();
        if !scratch.is_absolute() {
            return Err(GitFlowError::GitConfig {
                detail: "the scratch path must be absolute".to_owned(),
            });
        }
        Ok(Self {
            service,
            source,
            applier,
            scratch,
            accepts: tokio::sync::Mutex::new(()),
            acceptance,
        })
    }

    /// Copy the tracked files at `request.base` into the binding's folder,
    /// commit them in the guest, check the guest's tree against the host's
    /// listing, pin the host base and record the clone. An existing record
    /// of the same clone answers it again.
    pub async fn clone_in(&self, request: CloneIn<'_>) -> Result<CloneReport, GitFlowError> {
        let agent = &request.unpack.agent_id;
        let (parent, name) = split_folder(request.binding)?;
        let listing = self.source.list(request.base).await?;
        let format = listing.format;
        let left_out = check_listing(&listing.entries)?;
        let tracked_secrets = tracked_secrets(&listing.entries);
        let guest_entries: Vec<TreeEntry> = listing
            .entries
            .iter()
            .filter(|e| e.entry.mode != TreeMode::Gitlink)
            .map(|e| e.entry.clone())
            .collect();
        let expected_tree = expected_tree_id(format, &guest_entries).map_err(|error| {
            GitFlowError::CloneRefused {
                path: String::new(),
                detail: error.to_string(),
            }
        })?;
        let workspace = self.service.resolve(request.binding).await?;
        // A redelivered copy-in of a recorded clone answers the record; any
        // other existing clone makes the unpack below fail (the folder
        // exists).
        if let Some(existing) = self.service.clone_record(request.binding, agent).await?
            && existing.state == CloneState::Ready
            && existing.base_commit == listing.commit
        {
            return Ok(CloneReport {
                record: existing,
                left_out,
                tracked_secrets,
                recorded: false,
            });
        }

        let (source, sha256, size) = self.spool(&listing.entries, format, request.unpack).await?;
        let unpack = UnpackRequest {
            directory: name,
            sha256: sha256.clone(),
            size,
            source,
        };
        let outcome = self.service.unpack(request.unpack, &parent, unpack).await?;
        settled_ok(&outcome, "unpack")?;

        let ids_path = format!(
            "{CLONE_DIR}/{}.ids",
            operation_segment(request.commit.operation_id.as_str())
        );
        let command = format!(
            "git init -q --object-format={fmt} && \
             git -c core.autocrlf=false -c core.hooksPath=/dev/null add -A -f && \
             git -c user.name=agentkit -c user.email=sandbox@agentkit.invalid \
             -c core.hooksPath=/dev/null -c commit.gpgSign=false \
             commit -q --no-verify --allow-empty -m base && \
             mkdir -p /workspace/{CLONE_DIR} && \
             git rev-parse HEAD 'HEAD^{{tree}}' > /workspace/{ids_path}",
            fmt = format.as_str(),
        );
        let outcome = self
            .service
            .exec(request.commit, request.binding, ExecRequest::new(command))
            .await?;
        settled_ok(&outcome, "guest base commit")?;
        let root = Binding {
            folder: None,
            ..request.binding.clone()
        };
        let ids = self.guest_text(&root, agent, &ids_path, 512).await?;
        let [guest_commit, guest_tree] = parse_ids(format, &ids, "guest base commit")?;
        if guest_tree != expected_tree {
            return Err(GitFlowError::CloneTreeMismatch {
                expected: expected_tree.to_string(),
                found: guest_tree.to_string(),
            });
        }

        self.applier
            .pin_base(request.session, &listing.commit)
            .await?;
        let record = CloneRecord {
            workspace_id: workspace.id.clone(),
            folder: request
                .binding
                .folder
                .clone()
                .expect("split_folder checked the folder"),
            object_format: format,
            base_commit: listing.commit.clone(),
            base_tree: listing.tree.clone(),
            guest_base_commit: guest_commit,
            host_base_commit: listing.commit.clone(),
            export_base_tree: expected_tree,
            copy_in_sha256: sha256,
            copy_in_operation: request.unpack.operation_id.clone(),
            state: CloneState::Ready,
            created_at: 0,
            updated_at: 0,
        };
        let recorded = self
            .service
            .record_clone(request.binding, agent, &request.unpack.run_id, &record)
            .await?;
        let record = self
            .service
            .clone_record(request.binding, agent)
            .await?
            .unwrap_or(record);
        Ok(CloneReport {
            record,
            left_out,
            tracked_secrets,
            recorded,
        })
    }

    /// Produce the guest's changes since the export base as a patch,
    /// validate it against the host base, pin the new tree in the guest
    /// and hand the proposal to `sink`.
    pub async fn export(
        &self,
        request: ExportIn<'_>,
        sink: &dyn SandboxPatchSink,
    ) -> Result<ExportOutcome, GitFlowError> {
        let agent = &request.produce.agent_id;
        let record = self.ready_record(request.binding, agent).await?;
        let format = record.object_format;
        let segment = operation_segment(request.produce.operation_id.as_str());
        let patch_path = format!("{EXPORT_DIR}/{segment}.patch");
        let tree_path = format!("{EXPORT_DIR}/{segment}.tree");
        let base = record.export_base_tree.as_str();
        let command = format!(
            "G=\"{GUEST_GIT}\"; \
             $G cat-file -e {base}^{{tree}} 2>/dev/null || exit {EXIT_BASE_MISSING}; \
             mkdir -p /workspace/{EXPORT_DIR} && $G add -A && t=$($G write-tree) && \
             printf '%s\\n' \"$t\" > /workspace/{tree_path} && \
             $G diff --binary --full-index --no-renames --no-ext-diff --no-textconv \
             --no-color --src-prefix=a/ --dst-prefix=b/ {base} \"$t\" > /workspace/{patch_path}"
        );
        let mut produce = ExecRequest::new(command);
        produce.timeout_ms = Some(EXPORT_TIMEOUT_MS);
        let outcome = self
            .service
            .exec(request.produce, request.binding, produce)
            .await?;
        if let Settlement::Settled(OperationState::Failed {
            exit: Some(EXIT_BASE_MISSING),
            ..
        }) = outcome.settlement
        {
            return Err(GitFlowError::CloneBaseMissing {
                detail: format!("the guest clone has no tree {base}"),
            });
        }
        settled_ok(&outcome, "export")?;
        let root = Binding {
            folder: None,
            ..request.binding.clone()
        };
        let tree_text = self.guest_text(&root, agent, &tree_path, 512).await?;
        let [new_tree] = parse_ids(format, &tree_text, "export")?;
        if new_tree == record.export_base_tree {
            return Ok(ExportOutcome::NoChanges);
        }
        let patch = self
            .service
            .read_for_export(&root, agent, &FileRef::workspace(rel(&patch_path)?))
            .await?;

        let listing = self
            .source
            .list(&RepoBase::Commit(record.host_base_commit.clone()))
            .await?;
        let entries: Vec<TreeEntry> = listing.entries.iter().map(|e| e.entry.clone()).collect();
        let validated = validate_patch(&patch.bytes, &PatchBase::new(format, &entries))?;

        let command = format!(
            "c=$({GUEST_GIT} -c user.name=agentkit -c user.email=sandbox@agentkit.invalid \
             commit-tree {new_tree} -p {parent} -m export) && \
             {GUEST_GIT} update-ref refs/agentkit/exports/{segment} \"$c\"",
            parent = record.guest_base_commit,
        );
        let outcome = self
            .service
            .exec(request.pin, request.binding, ExecRequest::new(command))
            .await?;
        settled_ok(&outcome, "export pin")?;

        let proposal = PatchProposal {
            operation_id: request.produce.operation_id.as_str().to_owned(),
            session: request.session.clone(),
            agent_id: agent.clone(),
            workspace_key: request.binding.key.clone(),
            sha256: patch.sha256.clone(),
            patch: patch.bytes,
            host_base_commit: record.host_base_commit.clone(),
            export_base_tree: record.export_base_tree.clone(),
            new_tree,
            files: validated.files,
        };
        let receipt = sink.propose(proposal.clone()).await?;
        Ok(ExportOutcome::Proposed {
            proposal: Box::new(proposal),
            receipt,
        })
    }

    /// Accept `proposal` as branch `refs/heads/agentkit/<session>/<n>`:
    /// apply it on its host base (validated again), create the branch, move
    /// the host base pin and the clone's export base. The proposal must
    /// still be against the clone's current bases.
    ///
    /// Accepts through one driver run one at a time, so a second accept of
    /// the same proposal finds the clone's bases moved and is refused
    /// before any branch. Before the branch is made, the session's base pin
    /// must still be at the proposal's host base (or, on a retry, at the
    /// applied commit). Drive one repository through one `GitFlow`: two
    /// drivers of one repository are only kept apart by that pin check.
    ///
    /// A retry after a failure must pass the same `time_secs`: the commit
    /// id depends on it, and a branch or pin already made names the
    /// first commit.
    pub async fn accept_branch(
        &self,
        binding: &Binding,
        run_id: &str,
        proposal: &PatchProposal,
        n: u32,
        time_secs: i64,
    ) -> Result<AcceptedBranch, GitFlowError> {
        let _serial = self.accepts.lock().await;
        let agent = &proposal.agent_id;
        let record = self.ready_record(binding, agent).await?;
        if record.export_base_tree != proposal.export_base_tree
            || record.host_base_commit != proposal.host_base_commit
        {
            return Err(GitFlowError::PatchTreeMismatch {
                detail: "the proposal is not against the clone's current export base".to_owned(),
            });
        }
        if Sha256::of(&proposal.patch) != proposal.sha256 {
            return Err(GitFlowError::PatchTreeMismatch {
                detail: "the patch does not hash to the proposal's SHA-256".to_owned(),
            });
        }
        // Never trust the file list carried beside the patch. Re-read the
        // exact host base and derive the approval scope from validated bytes.
        let listing = self
            .source
            .list(&RepoBase::Commit(proposal.host_base_commit.clone()))
            .await?;
        let entries: Vec<TreeEntry> = listing.entries.iter().map(|e| e.entry.clone()).collect();
        let validated = validate_patch(&proposal.patch, &PatchBase::new(listing.format, &entries))?;
        if validated.files != proposal.files {
            return Err(GitFlowError::PatchTreeMismatch {
                detail: "the proposal file list does not match the validated patch".to_owned(),
            });
        }
        let scope = PatchAcceptanceScope {
            session: proposal.session.as_str().to_owned(),
            agent_id: proposal.agent_id.clone(),
            host_base_commit: proposal.host_base_commit.as_str().to_owned(),
            sha256: proposal.sha256.clone(),
            files: validated
                .files
                .iter()
                .map(|file| file.path.clone())
                .collect(),
        };
        let Some(approval) = &self.acceptance else {
            return Err(GitFlowError::PatchApprovalRequired {
                detail: "owner approval is required to accept a patch".to_owned(),
            });
        };
        if !approval.consume(&scope).await {
            return Err(GitFlowError::PatchApprovalRequired {
                detail: "no fresh one-use owner approval matches this patch scope".to_owned(),
            });
        }
        let applied = self
            .applier
            .apply(ApplyRequest {
                operation_id: &proposal.operation_id,
                host_base_commit: &proposal.host_base_commit,
                patch: &proposal.patch,
                new_tree: &proposal.new_tree,
                time_secs,
            })
            .await?;
        let pinned = self.applier.pinned_base(&proposal.session).await?;
        if pinned.as_ref() != Some(&proposal.host_base_commit)
            && pinned.as_ref() != Some(&applied.commit)
        {
            return Err(GitFlowError::RefConflict {
                name: proposal.session.base_ref(),
            });
        }
        let branch = self
            .applier
            .create_branch(&proposal.session, n, &applied.commit)
            .await?;
        self.applier
            .advance_base(
                &proposal.session,
                &proposal.host_base_commit,
                &applied.commit,
            )
            .await?;
        let record = self
            .service
            .advance_clone(
                binding,
                agent,
                run_id,
                &proposal.export_base_tree,
                &applied.commit,
                &proposal.new_tree,
            )
            .await?;
        Ok(AcceptedBranch {
            branch,
            commit: applied.commit,
            record,
        })
    }

    async fn ready_record(
        &self,
        binding: &Binding,
        agent: &AgentId,
    ) -> Result<CloneRecord, GitFlowError> {
        match self.service.clone_record(binding, agent).await? {
            Some(record) if record.state == CloneState::Ready => Ok(record),
            Some(_) => Err(GitFlowError::CloneBaseMissing {
                detail: "the clone has ended".to_owned(),
            }),
            None => Err(GitFlowError::CloneBaseMissing {
                detail: "the folder holds no clone".to_owned(),
            }),
        }
    }

    /// A small text file the guest wrote, relative to the binding's folder.
    async fn guest_text(
        &self,
        binding: &Binding,
        agent: &AgentId,
        path: &str,
        max: usize,
    ) -> Result<String, GitFlowError> {
        let file = self
            .service
            .read_for_export(binding, agent, &FileRef::workspace(rel(path)?))
            .await?;
        if file.bytes.len() > max {
            return Err(GitFlowError::GitFailed {
                command: "guest output",
                detail: format!("{path} is larger than {max} bytes"),
            });
        }
        String::from_utf8(file.bytes).map_err(|_| GitFlowError::GitFailed {
            command: "guest output",
            detail: format!("{path} is not UTF-8"),
        })
    }

    /// Write the tar stream of `entries` to a spool file: blobs read in
    /// batches, link targets checked against the guest's rules.
    async fn spool(
        &self,
        entries: &[RepoEntry],
        format: ObjectFormat,
        ctx: &OpContext,
    ) -> Result<(ArchiveSource, Sha256, u64), GitFlowError> {
        let mut writer =
            SpoolWriter::create(&self.scratch, &operation_segment(ctx.operation_id.as_str()))?;
        {
            let files: Vec<&RepoEntry> = entries
                .iter()
                .filter(|e| e.entry.mode != TreeMode::Gitlink)
                .collect();
            let mut at = 0;
            while at < files.len() {
                let mut end = at;
                let mut bytes = 0u64;
                while end < files.len() {
                    let size = files[end].size.unwrap_or(0);
                    if end > at && bytes + size > BLOB_BATCH_BYTES {
                        break;
                    }
                    bytes += size;
                    end += 1;
                }
                let ids: Vec<ObjectId> =
                    files[at..end].iter().map(|e| e.entry.oid.clone()).collect();
                let blobs = self.source.blobs(format, &ids).await?;
                if blobs.len() != ids.len() {
                    return Err(GitFlowError::GitFailed {
                        command: "cat-file",
                        detail: "the source answered another number of blobs".to_owned(),
                    });
                }
                for (entry, blob) in files[at..end].iter().zip(blobs) {
                    let entry = &entry.entry;
                    if blob.len() as u64 > CLONE_FILE_MAX_BYTES {
                        return Err(GitFlowError::CloneTooLarge {
                            detail: format!("{} is larger than 256 MiB", escape_path(&entry.path)),
                        });
                    }
                    match entry.mode {
                        TreeMode::Symlink => {
                            let target = link_target(&entry.path, &blob)?;
                            writer.symlink(&entry.path, target)?;
                        }
                        mode => writer.file(&entry.path, mode == TreeMode::Executable, &blob)?,
                    }
                }
                at = end;
            }
        }
        writer.finish()
    }
}

/// The parent binding and the new directory's name of a clone folder.
fn split_folder(binding: &Binding) -> Result<(Binding, RelPath), GitFlowError> {
    let folder = binding
        .folder
        .as_ref()
        .filter(|folder| !folder.is_root())
        .ok_or(SandboxError::PathOutsideWorkspace {
            path: "/workspace".to_owned(),
        })?;
    let segments: Vec<&str> = folder.segments().collect();
    let (name, parents) = segments
        .split_last()
        .expect("a non-root folder has a segment");
    let parent = if parents.is_empty() {
        None
    } else {
        Some(rel(&parents.join("/"))?)
    };
    Ok((
        Binding {
            folder: parent,
            ..binding.clone()
        },
        rel(name)?,
    ))
}

fn rel(text: &str) -> Result<RelPath, GitFlowError> {
    RelPath::parse(text).map_err(|error| GitFlowError::GitFailed {
        command: "path",
        detail: error.to_string(),
    })
}

/// The copied entries whose path matches the coding pack's credential
/// patterns (`is_sensitive_path`), escaped, in listing order.
fn tracked_secrets(entries: &[RepoEntry]) -> Vec<String> {
    entries
        .iter()
        .filter(|e| e.entry.mode != TreeMode::Gitlink)
        .filter(|e| agentkit_toolpacks_coding::is_sensitive_path(&e.entry.path))
        .map(|e| escape_path(&e.entry.path))
        .collect()
}

/// Every entry passes the path rules; the clone fits the limits. Answers
/// the gitlinks, which stay out of the guest.
fn check_listing(entries: &[RepoEntry]) -> Result<Vec<String>, GitFlowError> {
    let mut left_out = Vec::new();
    let mut dirs = std::collections::BTreeSet::new();
    let mut total = 0u64;
    for repo_entry in entries {
        let entry = &repo_entry.entry;
        match check_repo_path(&entry.path) {
            Ok(()) => {}
            Err(RepoPathRefusal::TooLong) => {
                return Err(GitFlowError::CloneTooLarge {
                    detail: format!(
                        "a path is longer than 4,096 bytes: {}",
                        escape_path(&entry.path)
                    ),
                });
            }
            Err(refusal) => {
                return Err(GitFlowError::CloneRefused {
                    path: escape_path(&entry.path),
                    detail: refusal.to_string(),
                });
            }
        }
        if entry.mode == TreeMode::Gitlink {
            left_out.push(escape_path(&entry.path));
            continue;
        }
        let size = repo_entry.size.unwrap_or(0);
        if size > CLONE_FILE_MAX_BYTES {
            return Err(GitFlowError::CloneTooLarge {
                detail: format!("{} is larger than 256 MiB", escape_path(&entry.path)),
            });
        }
        total += size;
        let mut parent = entry.path.as_str();
        while let Some((up, _)) = parent.rsplit_once('/') {
            if !dirs.insert(up.to_owned()) {
                break;
            }
            parent = up;
        }
    }
    let paths = entries.len() - left_out.len() + dirs.len();
    if paths > CLONE_ENTRIES_MAX {
        return Err(GitFlowError::CloneTooLarge {
            detail: format!("{paths} paths, more than {CLONE_ENTRIES_MAX}"),
        });
    }
    if total > CLONE_CONTENT_MAX_BYTES {
        return Err(GitFlowError::CloneTooLarge {
            detail: format!("{total} bytes of files, more than 1 GiB"),
        });
    }
    Ok(left_out)
}

/// A link's target when the guest's tar reader takes it: relative, inside
/// the clone when read from the link's own directory (every `..` before
/// every name, no more `..` than the link's depth). Others are refused at
/// copy-in.
fn link_target<'b>(path: &str, blob: &'b [u8]) -> Result<&'b str, GitFlowError> {
    let refused = |detail: &str| GitFlowError::CloneRefused {
        path: escape_path(path),
        detail: detail.to_owned(),
    };
    let target = std::str::from_utf8(blob).map_err(|_| refused("the link target is not UTF-8"))?;
    if target.is_empty() || target.contains('\0') || target.len() > 4096 || target.starts_with('/')
    {
        return Err(refused("the link target is empty, absolute or not a path"));
    }
    let depth = path.matches('/').count();
    let mut ups = 0usize;
    let mut named = false;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if named => return Err(refused("the link target climbs after a name")),
            ".." => ups += 1,
            _ if part.len() > 255 => return Err(refused("a link target part is too long")),
            _ => named = true,
        }
    }
    if ups > depth {
        return Err(refused("the link target points outside the clone"));
    }
    Ok(target)
}

/// The outcome ended with exit 0; an unknown outcome is neither success
/// nor failure and is reported as such.
fn settled_ok(outcome: &OperationOutcome, step: &'static str) -> Result<(), GitFlowError> {
    match &outcome.settlement {
        Settlement::Settled(OperationState::Succeeded { .. }) => Ok(()),
        Settlement::Uncertain { .. } => Err(GitFlowError::Uncertain {
            operation: outcome.operation_id.as_str().to_owned(),
        }),
        Settlement::Settled(state) | Settlement::Interrupted(state) => {
            Err(GitFlowError::GitFailed {
                command: step,
                detail: format!(
                    "{state:?}: {}",
                    cut(&String::from_utf8_lossy(&outcome.output))
                ),
            })
        }
    }
}

/// Exactly `N` lines of full-length lowercase hex ids of `format`.
fn parse_ids<const N: usize>(
    format: ObjectFormat,
    text: &str,
    step: &'static str,
) -> Result<[ObjectId; N], GitFlowError> {
    let grammar = || GitFlowError::GitFailed {
        command: step,
        detail: format!("expected {N} object ids, got {:?}", cut(text)),
    };
    let body = text.strip_suffix('\n').ok_or_else(grammar)?;
    let ids: Vec<ObjectId> = body
        .split('\n')
        .map(|line| ObjectId::parse(format, line).map_err(|_| grammar()))
        .collect::<Result<_, _>>()?;
    ids.try_into().map_err(|_| grammar())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(mode: TreeMode, path: &str, size: Option<u64>) -> RepoEntry {
        RepoEntry {
            entry: TreeEntry {
                mode,
                path: path.to_owned(),
                oid: ObjectId::parse(ObjectFormat::Sha1, &"a".repeat(40)).unwrap(),
            },
            size,
        }
    }

    #[test]
    fn a_listing_with_a_git_path_is_refused_and_gitlinks_stay_out() {
        let ok = [
            entry(TreeMode::Regular, "a/b.txt", Some(1)),
            entry(TreeMode::Gitlink, "sub", None),
        ];
        assert_eq!(check_listing(&ok).unwrap(), ["sub"]);
        for path in [
            ".GIT/hooks/post-commit",
            "a/.git/config",
            "git~1/x",
            "../x",
            "a\\b",
        ] {
            let listing = [entry(TreeMode::Regular, path, Some(1))];
            assert!(
                matches!(
                    check_listing(&listing),
                    Err(GitFlowError::CloneRefused { .. })
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn tracked_files_matching_the_credential_patterns_are_named() {
        let listing = [
            entry(TreeMode::Regular, "src/main.rs", Some(1)),
            entry(TreeMode::Regular, ".env", Some(1)),
            entry(TreeMode::Regular, ".env.example", Some(1)),
            entry(TreeMode::Regular, "deploy/id_rsa", Some(1)),
            entry(TreeMode::Regular, "certs/server.pem", Some(1)),
            entry(TreeMode::Executable, "ci/.npmrc", Some(1)),
            entry(TreeMode::Regular, "caf\u{e9}/credentials.json", Some(1)),
            entry(TreeMode::Gitlink, "secrets", None),
        ];
        assert_eq!(
            tracked_secrets(&listing),
            [
                ".env",
                "deploy/id_rsa",
                "certs/server.pem",
                "ci/.npmrc",
                "caf\u{e9}/credentials.json",
            ]
        );
    }

    #[test]
    fn a_listing_over_a_limit_is_too_large() {
        let big = [entry(
            TreeMode::Regular,
            "x",
            Some(CLONE_FILE_MAX_BYTES + 1),
        )];
        assert_eq!(check_listing(&big).unwrap_err().code(), "clone_too_large");
        let long_path = format!("{}x", "a/".repeat(2100));
        let long = [entry(TreeMode::Regular, &long_path, Some(1))];
        assert_eq!(check_listing(&long).unwrap_err().code(), "clone_too_large");
        let many: Vec<RepoEntry> = (0..CLONE_ENTRIES_MAX)
            .map(|i| entry(TreeMode::Regular, &format!("d/{i}"), Some(1)))
            .collect();
        // 50,000 files and their directory `d` are 50,001 paths.
        assert_eq!(check_listing(&many).unwrap_err().code(), "clone_too_large");
        let total: Vec<RepoEntry> = (0..5)
            .map(|i| {
                entry(
                    TreeMode::Regular,
                    &format!("{i}"),
                    Some(CLONE_FILE_MAX_BYTES),
                )
            })
            .collect();
        assert_eq!(check_listing(&total).unwrap_err().code(), "clone_too_large");
    }

    #[test]
    fn a_link_target_must_stay_inside_the_clone() {
        assert_eq!(link_target("a/l", b"../b").unwrap(), "../b");
        assert_eq!(link_target("l", b"b/c").unwrap(), "b/c");
        for (path, target) in [
            ("l", "../x"),
            ("l", "/home/user/.ssh"),
            ("a/l", "../../x"),
            ("a/l", "b/../../x"),
            ("l", ""),
        ] {
            assert_eq!(
                link_target(path, target.as_bytes()).unwrap_err().code(),
                "clone_refused",
                "{path} -> {target}"
            );
        }
    }

    #[test]
    fn guest_ids_are_exact_lines_of_full_hex() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let [x, y] = parse_ids::<2>(ObjectFormat::Sha1, &format!("{a}\n{b}\n"), "t").unwrap();
        assert_eq!((x.as_str(), y.as_str()), (a.as_str(), b.as_str()));
        for bad in [
            format!("{a}\n{b}"),
            format!("{a}\n"),
            format!("{a}\n{b}\n{a}\n"),
            format!("{a} \n{b}\n"),
            format!("{}\n{b}\n", a.to_uppercase()),
        ] {
            assert!(
                parse_ids::<2>(ObjectFormat::Sha1, &bad, "t").is_err(),
                "{bad:?}"
            );
        }
    }
}
