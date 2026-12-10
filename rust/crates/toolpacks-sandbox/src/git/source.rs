//! The reference [`SandboxRepoSource`]: tracked files of the owner's
//! repository at a base commit, read from the object database with
//! hardened git (ADR 0050 §4).

use std::path::PathBuf;

use agentkit_workspaces::{ObjectFormat, ObjectId};
use async_trait::async_trait;

use super::error::GitFlowError;
use super::objects::{blobs, list_tree, object_format, resolve};
use super::run::HardenedGit;
use crate::ports::{RepoBase, RepoListing, SandboxRepoSource};

/// Reads one host repository. Every git call runs in `repo`, the top of
/// the owner's repository, never in a guest-controlled tree.
#[derive(Debug, Clone)]
pub struct GitRepoSource {
    git: HardenedGit,
    repo: PathBuf,
}

impl GitRepoSource {
    /// The repository whose top is `repo` (absolute).
    pub fn new(git: HardenedGit, repo: impl Into<PathBuf>) -> Result<Self, GitFlowError> {
        let repo = repo.into();
        if !repo.is_absolute() {
            return Err(GitFlowError::GitConfig {
                detail: format!("repository path {} is not absolute", repo.display()),
            });
        }
        Ok(Self { git, repo })
    }
}

#[async_trait]
impl SandboxRepoSource for GitRepoSource {
    async fn list(&self, base: &RepoBase) -> Result<RepoListing, GitFlowError> {
        let filters = self.git.filter_overrides(&self.repo).await?;
        let format = object_format(&self.git, &self.repo, &filters).await?;
        let rev = match base {
            RepoBase::Head => "HEAD".to_owned(),
            RepoBase::Commit(id) if id.format() == format => id.as_str().to_owned(),
            RepoBase::Commit(id) => {
                return Err(GitFlowError::CloneBaseMissing {
                    detail: format!("{id} is not a {} id", format.as_str()),
                });
            }
        };
        let missing = || GitFlowError::CloneBaseMissing {
            detail: format!("{rev} is not a commit of the repository"),
        };
        let commit = resolve(&self.git, &self.repo, &filters, format, &rev, "commit")
            .await?
            .ok_or_else(missing)?;
        let tree = resolve(
            &self.git,
            &self.repo,
            &filters,
            format,
            commit.as_str(),
            "tree",
        )
        .await?
        .ok_or_else(missing)?;
        let entries = list_tree(&self.git, &self.repo, &filters, format, &commit).await?;
        Ok(RepoListing {
            format,
            commit,
            tree,
            entries,
        })
    }

    async fn blobs(
        &self,
        format: ObjectFormat,
        ids: &[ObjectId],
    ) -> Result<Vec<Vec<u8>>, GitFlowError> {
        let filters = self.git.filter_overrides(&self.repo).await?;
        blobs(&self.git, &self.repo, &filters, format, ids).await
    }
}
