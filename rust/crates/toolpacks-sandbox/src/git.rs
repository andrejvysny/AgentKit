//! Clean-clone copy-in and git export for a bound Coding session (ADR 0050
//! §4, §5): the reference [`GitRepoSource`] and [`GitPatchApplier`] over
//! [`HardenedGit`], and the driver that moves a repository into a guest
//! and a guest's changes back out as a validated proposal. Every host git
//! call runs in the owner's repository, never in a guest-controlled tree.

mod apply;
mod error;
mod flow;
mod objects;
mod run;
mod session;
mod source;
mod spool;

pub use apply::{
    APPLIED_BLOB_MAX_BYTES, AppliedPatch, ApplyRequest, EXPORT_AUTHOR_EMAIL, EXPORT_AUTHOR_NAME,
    GitPatchApplier,
};
pub use error::GitFlowError;
pub use flow::{
    AcceptedBranch, CLONE_CONTENT_MAX_BYTES, CLONE_ENTRIES_MAX, CLONE_FILE_MAX_BYTES, CloneIn,
    CloneReport, ExportIn, ExportOutcome, GitFlow,
};
pub use run::{GIT_CALL_TIMEOUT, GIT_HARDENING_ARGS, GIT_HARDENING_ENV, HardenedGit};
pub use session::{SessionName, operation_segment};
pub use source::GitRepoSource;
