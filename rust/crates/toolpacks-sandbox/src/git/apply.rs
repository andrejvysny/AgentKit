//! The reference patch applier (ADR 0050 §5, "Applying the patch, in the
//! host's own repository"): a private index, `apply --cached`, a tree check
//! in Rust and `commit-tree`, all with hardened git in the owner's
//! repository. No checkout is touched and no ref moves until every check
//! passed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use agentkit_workspaces::{
    ObjectFormat, ObjectId, PatchBase, PatchChange, TreeEntry, TreeMode, ValidatedPatch,
    check_repo_path, escape_path, expected_tree_id, validate_patch,
};

use super::error::GitFlowError;
use super::objects::{list_tree, object_format, resolve};
use super::run::{GitCall, HardenedGit};
use super::session::{SessionName, operation_segment};
use crate::ports::RepoEntry;

/// The author and committer of every export commit.
pub const EXPORT_AUTHOR_NAME: &str = "agentkit";
/// Their e-mail address.
pub const EXPORT_AUTHOR_EMAIL: &str = "sandbox@agentkit.invalid";
/// Largest blob an applied patch may leave in the result tree (the copy-in
/// limit for one file). A backstop only: the validator already bounds
/// every binary result, a delta's through its header, before git runs.
pub const APPLIED_BLOB_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// One patch to apply.
#[derive(Debug, Clone, Copy)]
pub struct ApplyRequest<'a> {
    /// The export's operation id (names the scratch files).
    pub operation_id: &'a str,
    /// The host commit the export base corresponds to; the parent.
    pub host_base_commit: &'a ObjectId,
    /// The patch bytes, as the guest produced them.
    pub patch: &'a [u8],
    /// The guest's tree after the turn; compared in Rust only.
    pub new_tree: &'a ObjectId,
    /// Author and committer time, epoch seconds.
    pub time_secs: i64,
}

/// A patch applied into a commit with no ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedPatch {
    /// The new commit, parent `host_base_commit`.
    pub commit: ObjectId,
    /// Its tree.
    pub tree: ObjectId,
    /// The patch as the applier validated it.
    pub validated: ValidatedPatch,
}

/// Applies proposals in one host repository and keeps its session refs.
#[derive(Debug, Clone)]
pub struct GitPatchApplier {
    git: HardenedGit,
    repo: PathBuf,
    scratch: PathBuf,
}

impl GitPatchApplier {
    /// The repository whose top is `repo`; private index and patch files
    /// go below `scratch`, a host directory outside any guest tree. Both
    /// paths must be absolute.
    pub fn new(
        git: HardenedGit,
        repo: impl Into<PathBuf>,
        scratch: impl Into<PathBuf>,
    ) -> Result<Self, GitFlowError> {
        let (repo, scratch) = (repo.into(), scratch.into());
        if !repo.is_absolute() || !scratch.is_absolute() {
            return Err(GitFlowError::GitConfig {
                detail: "the repository and scratch paths must be absolute".to_owned(),
            });
        }
        Ok(Self { git, repo, scratch })
    }

    /// Pin `commit` as the session's host base
    /// (`refs/agentkit/sessions/<session>/base`, created only if absent). A
    /// pin that already names `commit` is a replay.
    pub async fn pin_base(
        &self,
        session: &SessionName,
        commit: &ObjectId,
    ) -> Result<(), GitFlowError> {
        self.create_ref(&session.base_ref(), commit).await
    }

    /// The session's pinned host base, if any.
    pub async fn pinned_base(
        &self,
        session: &SessionName,
    ) -> Result<Option<ObjectId>, GitFlowError> {
        let filters = self.git.filter_overrides(&self.repo).await?;
        let format = object_format(&self.git, &self.repo, &filters).await?;
        self.read_ref(&filters, format, &session.base_ref()).await
    }

    /// Move the session's base pin from `from` to `to` (after an accept);
    /// refused when the pin is not at `from`.
    pub async fn advance_base(
        &self,
        session: &SessionName,
        from: &ObjectId,
        to: &ObjectId,
    ) -> Result<(), GitFlowError> {
        let name = session.base_ref();
        let filters = self.git.filter_overrides(&self.repo).await?;
        let call = GitCall::new("update-ref", &["update-ref", "--end-of-options"])
            .arg(&name)
            .arg(to.as_str())
            .arg(from.as_str());
        let output = self.git.run(&self.repo, &filters, call).await?;
        if output.success() {
            return Ok(());
        }
        let format = from.format();
        if self.read_ref(&filters, format, &name).await?.as_ref() == Some(to) {
            return Ok(());
        }
        Err(GitFlowError::RefConflict { name })
    }

    /// Delete the session's base pin (the session ended). A pin already
    /// gone is fine.
    pub async fn end_session(&self, session: &SessionName) -> Result<(), GitFlowError> {
        let filters = self.git.filter_overrides(&self.repo).await?;
        let call = GitCall::new("update-ref", &["update-ref", "-d", "--end-of-options"])
            .arg(session.base_ref());
        let output = self.git.run(&self.repo, &filters, call).await?;
        if output.success() {
            return Ok(());
        }
        let format = object_format(&self.git, &self.repo, &filters).await?;
        if self
            .read_ref(&filters, format, &session.base_ref())
            .await?
            .is_none()
        {
            return Ok(());
        }
        Err(output.failed("update-ref"))
    }

    /// Create `refs/heads/agentkit/<session>/<n>` at `commit`, only if the
    /// branch does not exist (a branch already at `commit` is a replay).
    pub async fn create_branch(
        &self,
        session: &SessionName,
        n: u32,
        commit: &ObjectId,
    ) -> Result<String, GitFlowError> {
        let name = session.branch_ref(n);
        self.create_ref(&name, commit).await?;
        Ok(name)
    }

    /// Apply `request` on its host base into a new commit with no ref.
    ///
    /// The patch is validated again here against the host base's own
    /// listing, so the applier never runs `git apply` on bytes that broke
    /// a rule. After `apply --cached` the result tree must hash, in Rust,
    /// to the guest's tree, and differ from the base in exactly the
    /// validated files with their validated modes; else
    /// `patch_tree_mismatch` and nothing is committed (objects git already
    /// wrote stay unreachable).
    pub async fn apply(&self, request: ApplyRequest<'_>) -> Result<AppliedPatch, GitFlowError> {
        let filters = self.git.filter_overrides(&self.repo).await?;
        let format = object_format(&self.git, &self.repo, &filters).await?;
        let base = request.host_base_commit;
        if base.format() != format || request.new_tree.format() != format {
            return Err(GitFlowError::PatchTreeMismatch {
                detail: format!("ids are not {} ids", format.as_str()),
            });
        }
        if resolve(
            &self.git,
            &self.repo,
            &filters,
            format,
            base.as_str(),
            "commit",
        )
        .await?
        .is_none()
        {
            return Err(GitFlowError::CloneBaseMissing {
                detail: format!("host base {base} is not in the repository"),
            });
        }
        let before = list_tree(&self.git, &self.repo, &filters, format, base).await?;
        let base_entries: Vec<TreeEntry> = before.iter().map(|e| e.entry.clone()).collect();
        let validated = validate_patch(request.patch, &PatchBase::new(format, &base_entries))?;

        let scratch = Scratch::create(&self.scratch, request.operation_id)?;
        let patch_file = scratch.path.join("patch");
        let index = scratch.path.join("index");
        std::fs::write(&patch_file, request.patch).map_err(|error| GitFlowError::GitFailed {
            command: "apply",
            detail: format!("write the patch file: {error}"),
        })?;

        let read_tree = GitCall::new("read-tree", &["read-tree", "--end-of-options"])
            .arg(base.as_str())
            .env("GIT_INDEX_FILE", &index);
        let output = self.git.run(&self.repo, &filters, read_tree).await?;
        if !output.success() {
            return Err(output.failed("read-tree"));
        }
        let apply = GitCall::new("apply", &["apply", "--cached", "--whitespace=nowarn"])
            .arg(&patch_file)
            .env("GIT_INDEX_FILE", &index);
        let output = self.git.run(&self.repo, &filters, apply).await?;
        if !output.success() {
            return Err(output.failed("apply"));
        }
        let write_tree = GitCall::new("write-tree", &["write-tree"]).env("GIT_INDEX_FILE", &index);
        let output = self.git.run(&self.repo, &filters, write_tree).await?;
        if !output.success() {
            return Err(output.failed("write-tree"));
        }
        let tree = ObjectId::parse(format, String::from_utf8_lossy(&output.stdout).trim())
            .map_err(|error| GitFlowError::GitFailed {
                command: "write-tree",
                detail: format!("not a tree id: {error}"),
            })?;
        let after = list_tree(&self.git, &self.repo, &filters, format, &tree).await?;
        check_result(format, &before, &after, &validated, request.new_tree)?;

        let commit = GitCall::new("commit-tree", &["commit-tree", "-p"])
            .arg(base.as_str())
            .arg("-m")
            .arg(format!(
                "agentkit export {}",
                operation_segment(request.operation_id)
            ))
            .arg("--end-of-options")
            .arg(tree.as_str())
            .env("GIT_AUTHOR_NAME", EXPORT_AUTHOR_NAME)
            .env("GIT_AUTHOR_EMAIL", EXPORT_AUTHOR_EMAIL)
            .env("GIT_COMMITTER_NAME", EXPORT_AUTHOR_NAME)
            .env("GIT_COMMITTER_EMAIL", EXPORT_AUTHOR_EMAIL)
            .env("GIT_AUTHOR_DATE", format!("{} +0000", request.time_secs))
            .env("GIT_COMMITTER_DATE", format!("{} +0000", request.time_secs));
        let output = self.git.run(&self.repo, &filters, commit).await?;
        if !output.success() {
            return Err(output.failed("commit-tree"));
        }
        let commit = ObjectId::parse(format, String::from_utf8_lossy(&output.stdout).trim())
            .map_err(|error| GitFlowError::GitFailed {
                command: "commit-tree",
                detail: format!("not a commit id: {error}"),
            })?;
        Ok(AppliedPatch {
            commit,
            tree,
            validated,
        })
    }

    async fn create_ref(&self, name: &str, commit: &ObjectId) -> Result<(), GitFlowError> {
        let filters = self.git.filter_overrides(&self.repo).await?;
        let call = GitCall::new("update-ref", &["update-ref", "--end-of-options"])
            .arg(name)
            .arg(commit.as_str())
            .arg("");
        let output = self.git.run(&self.repo, &filters, call).await?;
        if output.success() {
            return Ok(());
        }
        if self
            .read_ref(&filters, commit.format(), name)
            .await?
            .as_ref()
            == Some(commit)
        {
            return Ok(());
        }
        Err(GitFlowError::RefConflict {
            name: name.to_owned(),
        })
    }

    async fn read_ref(
        &self,
        filters: &[String],
        format: ObjectFormat,
        name: &str,
    ) -> Result<Option<ObjectId>, GitFlowError> {
        let call = GitCall::new(
            "rev-parse",
            &["rev-parse", "--verify", "--quiet", "--end-of-options"],
        )
        .arg(name);
        let output = self.git.run(&self.repo, filters, call).await?;
        if !output.success() {
            return Ok(None);
        }
        ObjectId::parse(format, String::from_utf8_lossy(&output.stdout).trim())
            .map(Some)
            .map_err(|error| GitFlowError::GitFailed {
                command: "rev-parse",
                detail: format!("ref {name} is not an id: {error}"),
            })
    }
}

/// The result tree against the base: its Rust tree id is the guest's, and
/// it changes exactly the validated files with their validated modes.
fn check_result(
    format: ObjectFormat,
    before: &[RepoEntry],
    after: &[RepoEntry],
    validated: &ValidatedPatch,
    new_tree: &ObjectId,
) -> Result<(), GitFlowError> {
    let mismatch = |detail: String| GitFlowError::PatchTreeMismatch { detail };
    let entries: Vec<TreeEntry> = after.iter().map(|e| e.entry.clone()).collect();
    let computed = expected_tree_id(format, &entries)
        .map_err(|error| mismatch(format!("the result tree cannot be hashed: {error}")))?;
    if computed != *new_tree {
        return Err(mismatch(format!(
            "the result tree is {computed}, the guest's is {new_tree}"
        )));
    }
    let map = |list: &[RepoEntry]| -> BTreeMap<String, (TreeMode, ObjectId, Option<u64>)> {
        list.iter()
            .map(|e| {
                (
                    e.entry.path.clone(),
                    (e.entry.mode, e.entry.oid.clone(), e.size),
                )
            })
            .collect()
    };
    let (before, after) = (map(before), map(after));
    let mut changed: BTreeMap<&str, (Option<TreeMode>, Option<TreeMode>)> = BTreeMap::new();
    for (path, old) in &before {
        match after.get(path) {
            Some(new) if (new.0, &new.1) == (old.0, &old.1) => {}
            new => {
                changed.insert(path, (Some(old.0), new.map(|n| n.0)));
            }
        }
    }
    for (path, new) in &after {
        if !before.contains_key(path) {
            changed.insert(path, (None, Some(new.0)));
        }
        if new.2.is_some_and(|size| size > APPLIED_BLOB_MAX_BYTES) {
            return Err(mismatch(format!(
                "{} is larger than 256 MiB after the apply",
                escape_path(path)
            )));
        }
    }
    let mut named: BTreeMap<&str, (Option<TreeMode>, Option<TreeMode>)> = BTreeMap::new();
    for file in &validated.files {
        let modes = match file.change {
            PatchChange::Added => (None, file.new_mode),
            PatchChange::Deleted => (file.old_mode, None),
            PatchChange::Modified => (file.old_mode, file.new_mode),
        };
        named.insert(&file.path, modes);
    }
    // A modified file whose content did not change (a pure mode change
    // keeps its id) is still in `changed` through its mode.
    if changed != named {
        let extra: Vec<String> = changed
            .keys()
            .filter(|path| !named.contains_key(*path))
            .chain(named.keys().filter(|path| !changed.contains_key(*path)))
            .map(|path| escape_path(path))
            .collect();
        return Err(mismatch(format!(
            "the applied change differs from the validated file list{}",
            if extra.is_empty() {
                " in a mode".to_owned()
            } else {
                format!(": {}", extra.join(", "))
            }
        )));
    }
    for (path, (_, new_mode)) in &changed {
        if check_repo_path(path).is_err() {
            return Err(mismatch(format!(
                "{} is not a repository path",
                escape_path(path)
            )));
        }
        if matches!(new_mode, Some(TreeMode::Symlink | TreeMode::Gitlink)) {
            return Err(mismatch(format!(
                "{} became a link or gitlink",
                escape_path(path)
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

/// A uniquely named directory below the scratch root, removed on drop.
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn create(root: &Path, operation_id: &str) -> Result<Self, GitFlowError> {
        let segment = operation_segment(operation_id);
        let mut last = None;
        for attempt in 0..64u32 {
            let path = root.join(format!("apply-{segment}-{attempt}"));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    last = Some(error);
                }
                Err(error) => {
                    last = Some(error);
                    break;
                }
            }
        }
        Err(GitFlowError::GitFailed {
            command: "apply",
            detail: format!(
                "no scratch directory below {}: {}",
                root.display(),
                last.map(|e| e.to_string()).unwrap_or_default()
            ),
        })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
