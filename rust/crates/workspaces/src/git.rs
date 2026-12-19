//! Pure git knowledge the clean-clone copy-in and the git export need (ADR
//! 0050 §4 and §5): object ids and formats, tree listings, the expected
//! tree id and the repository path rules. No process and no file system:
//! the host's git runs behind `agentkit-toolpacks-sandbox`'s ports.

mod path;
mod sha1;
mod tree;

pub(crate) use path::fold_path;
pub use path::{REPO_PATH_MAX_BYTES, REPO_PATH_PART_MAX_BYTES, RepoPathRefusal, check_repo_path};
pub use tree::{
    ObjectFormat, ObjectId, ObjectIdError, TreeEntry, TreeError, TreeMode, blob_id,
    expected_tree_id,
};
