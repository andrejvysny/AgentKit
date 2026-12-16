//! Clone records (ADR 0050 §4, "Clone record"): one per (workspace,
//! folder) holding a clean clone of a host repository. Written under the
//! workspace lease; the export base moves only when the owner accepts a
//! proposal.

use serde::{Deserialize, Serialize};

use crate::git::{ObjectFormat, ObjectId};
use crate::ids::{OperationId, Sha256, WorkspaceId};
use crate::path::RelPath;

/// Where a clone stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloneState {
    /// The guest's base tree matched the host's: exports run against it.
    Ready,
    /// The session ended; no more exports or accepts.
    Ended,
}

impl CloneState {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            CloneState::Ready => "ready",
            CloneState::Ended => "ended",
        }
    }

    /// Parse the stored name.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "ready" => Some(CloneState::Ready),
            "ended" => Some(CloneState::Ended),
            _ => None,
        }
    }
}

/// One clean clone in a workspace folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneRecord {
    /// The workspace.
    pub workspace_id: WorkspaceId,
    /// The folder below `/workspace` the clone was unpacked into.
    pub folder: RelPath,
    /// The host repository's object format.
    pub object_format: ObjectFormat,
    /// The host commit pinned at copy-in.
    pub base_commit: ObjectId,
    /// The host's tree of `base_commit` with gitlinks left out: the tree
    /// the guest's base commit must have.
    pub base_tree: ObjectId,
    /// The commit the guest made of the unpacked files.
    pub guest_base_commit: ObjectId,
    /// The host commit exports apply to: `base_commit` until an accept,
    /// then the commit of the last accepted proposal.
    pub host_base_commit: ObjectId,
    /// The tree exports are computed against: `base_tree` until an accept,
    /// then the accepted tree.
    pub export_base_tree: ObjectId,
    /// Digest of the tar stream the copy-in sent.
    pub copy_in_sha256: Sha256,
    /// The copy-in's unpack operation.
    pub copy_in_operation: OperationId,
    /// Ready or ended.
    pub state: CloneState,
    /// When the record was written.
    pub created_at: i64,
    /// When it last changed.
    pub updated_at: i64,
}

impl CloneRecord {
    /// True when `other` records the same clone: every field but the
    /// times. A redelivered copy-in writes the same record again.
    pub fn same_clone(&self, other: &CloneRecord) -> bool {
        CloneRecord {
            created_at: 0,
            updated_at: 0,
            ..self.clone()
        } == CloneRecord {
            created_at: 0,
            updated_at: 0,
            ..other.clone()
        }
    }
}
