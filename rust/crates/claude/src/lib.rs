//! Optional driver implementing the AgentKit native contracts for the
//! official Claude Code executable (AGENTKIT-107 scope).
//!
//! This crate owns vendor protocol knowledge only:
//! * [`discovery`] — canonical executable resolution, official auth-status
//!   reading (never credential material), version/profile capability matrix
//!   (AGENTKIT-109).
//! * [`transport`] — owned streaming process transport: typed argv,
//!   immediate readers, bounded shutdown, generation fencing
//!   (AGENTKIT-110).
//! * [`protocol`] — public structured-stream (`--output-format stream-json`)
//!   adapter and event normalization (AGENTKIT-111).
//! * [`launch`] — the two isolated launch profiles (plain Chat; owned-MCP
//!   Chat) and the frozen `configIdentity`.
//! * [`backend`] — the [`NativeBackend`] implementation composing the above.
//!
//! The crate never touches the durable store, leases or approvals; those
//! remain in `agentkit-engine` / `agentkit-store`. Nothing here imports the
//! coding toolpack or the private stdio control protocol.

pub mod backend;
pub mod discovery;
pub mod launch;
pub mod protocol;
pub mod transport;

pub use backend::ClaudeCodeBackend;
pub use discovery::{
    ClaudeLocator, ClaudeSupportMatrix, QualificationEvidence, QualificationMatch, QualifiedBy,
    SANDBOXED_CODING_PROFILE,
    recheck_replaced,
};
pub use launch::{
    BOUND_DENIED_BUILTINS, CLAUDE_MD_MAX_BYTES, CODING_MAX_TURNS, ChatLaunchProfiles,
    PRIVATE_RUN_DIR_PREFIX, bound_mcp_request_budget_ms, build_launch_plan,
    build_launch_plan_with_limits, coding_settings_json, pinned_settings_json,
    read_workspace_claude_md, write_per_run_files, write_per_run_files_with_settings,
};
pub use protocol::{
    ClaudeStreamAdapter, QUALIFIED_MIN_VERSION, claude_input_frame, claude_terminal_outcome,
};
pub use transport::OwnedProcessSupervisor;
