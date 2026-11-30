//! Chat execution, tool governance, and proposal application.

mod budget;
mod chat;
mod continuation;
mod core_memory;
mod emulated_tool_call;
mod error;
mod ports;
mod project_instructions;
mod provider_registry;
mod turn_context;

pub use budget::{
    RoleTaskOverrides, parse_budget_limits, restore_execution_budget, task_overrides,
};
pub use chat::consult::{
    AdvisorPolicy, AdvisorProfile, ChatConsultant,
    DEFAULT_MAX_OUTPUT_TOKENS as ADVISOR_DEFAULT_MAX_OUTPUT_TOKENS,
    DEFAULT_MAX_USES_PER_TURN as ADVISOR_DEFAULT_MAX_USES_PER_TURN,
    PolicyError as AdvisorPolicyError, executor_prompt_block,
};
pub use chat::{
    AgentExecutor, AgentExecutorOptions, AttachmentBudgets, ChatHookTimeouts, ChatHostExt,
    CorrectionConfig, SubmitChat,
};

/// Kept for one release so hosts can migrate (spec 10, U17).
#[deprecated(note = "renamed to AgentExecutor (spec 10, U17)")]
pub type ChatExecutor = AgentExecutor;
/// Kept for one release so hosts can migrate (spec 10, U17).
#[deprecated(note = "renamed to AgentExecutorOptions (spec 10, U17)")]
pub type ChatExecutorOptions = AgentExecutorOptions;

pub use core_memory::{
    CORE_MEMORY_METADATA_KEY, CoreMemoryBlock, CoreMemoryEntry, CoreMemorySource,
    refreeze_core_memory,
};
pub use emulated_tool_call::{EMULATED_TOOL_CALL_MESSAGE, looks_like_emulated_tool_call};
pub use error::{ChatError, ChatResult};
pub use ports::{
    AttachmentResolveContext, AttachmentResolver, Authorization, ContextProvider,
    CoreMemoryRefreeze, DelegationGuidance, MutationIdentity, ProposalApplier, ResolvedAttachment,
    TurnContextHook, TurnContextInput, UsageAuthorizer, is_mutating_subagent_tool,
};
pub use project_instructions::{
    FileProjectInstructions, MAX_INSTRUCTION_BYTES, PROJECT_INSTRUCTION_FILES,
    PROJECT_RULES_METADATA_KEY, ProjectInstructionsBlock, ProjectInstructionsSource,
    ProjectInstructionsStat, ProjectInstructionsText, REFREEZE_DIFF_BYTES, append_to_system_prompt,
    load_project_instructions, refreeze_project_rules,
};
pub use provider_registry::ProviderRegistry;
pub use turn_context::{
    OversizedItemSink, TURN_CONTEXT_BUDGET_TOKENS, TURN_CONTEXT_METADATA_KEY,
    ToolsetRecommendation, TurnItem, TurnItemKind, TurnNote, TurnNoteKind, append_turn_note,
    with_turn_note,
};

use agentkit_governance::{ToolContributionContext, ToolContributor, ToolGuard};
use agentkit_store::StoreError;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use agentkit_engine::{ExecutionFailure, TaskExecutor, VerificationHook, VerificationReport};

use agentkit_sessions::{
    CHAT_TURN_TASK_KIND, ChatProviderFactory, ContentAuthority, read_session_descriptor,
};

/// The engine's generic types at the one repository the product ships: the
/// SQLite adapter (ADR 0024 §2). The adapter arrives from the composition
/// root; these names exist so the context's signatures say the repository
/// once, in this file, rather than at every call site.
pub type AgentHost = agentkit_engine::AgentHost<agentkit_store::SqliteStore>;
pub type ExecutionContext = agentkit_engine::ExecutionContext<agentkit_store::SqliteStore>;
pub type HostOptions = agentkit_engine::HostOptions<agentkit_store::SqliteStore>;
pub type RunHandle = agentkit_engine::RunHandle<agentkit_store::SqliteStore>;
pub type VerificationInput = agentkit_engine::VerificationInput<agentkit_store::SqliteStore>;
pub type WorkerHandle = agentkit_engine::WorkerHandle<agentkit_store::SqliteStore>;

#[cfg(test)]
use agentkit_engine::{Runtime, SystemRuntime};
