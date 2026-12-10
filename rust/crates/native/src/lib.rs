//! Versioned native-execution contracts for optional vendor agent backends.
//!
//! This crate is the shared vocabulary between `agentkit-native-exec`'s generic
//! `NativeAgentExecutor`, injected backend drivers (the optional Claude Code
//! driver lives in `agentkit-claude`), and consumers. It contains NO process
//! logic, NO vendor protocol, NO store access and NO dependency on the host:
//! the durable authority (tasks, attempts, leases, events, receipts) stays in
//! `agentkit-engine` / `agentkit-store` (AGENTKIT-107 §3.1).
//!
//! Contract invariants (AGENTKIT-108):
//! * An [`ExecutionTarget`] distinguishes the existing model-provider loop
//!   from a native runtime, survives serialization with a schema version, and
//!   is frozen per admitted turn. `ChatProvider` semantics are untouched.
//! * No contract type carries vendor secrets or raw credential material.
//! * Unsupported/unknown features are explicit ([`CapabilityState`]); nothing
//!   is advertised as supported without qualification evidence.
//! * Vendor tool observations are data
//!   ([`NativeEvent::ToolObservation`]) and are never dispatchable host tool
//!   requests; only the governed MCP bridge may execute application tools.
//! * Terminal outcome, process exit and pipe EOF are three distinct signals
//!   ([`NativeTerminalOutcome`] vs [`ProcessExit`] vs EOF on the line stream).

mod admission;
mod broker;
mod canonical;
mod capability;
mod error;
mod events;
mod frozen;
mod images;
mod interaction;
mod ports;
mod repository;
mod target;

pub use admission::{
    ADMISSION_CONNECTION_MAX_BYTES, ADMISSION_PAYLOAD_KEY, AcquireAdmission, AdmissionClass,
    AdmissionDecision, AdmissionDeferral, AdmissionLease, AdmissionPolicy, AdmissionRefusal,
    AdmissionScope, AdmissionSnapshot, AdmissionVerdict, NativeAdmissionRepository, decide,
    pause_until, validate_acquire,
};
pub use broker::{
    AttemptBrokerHandle, BROKER_AUTHORIZE_BUDGET_MS, BrokerLimits, BrokerToolDefinition,
};
pub use canonical::canonical_digest;
pub use capability::{
    CapabilityMatrix, CapabilitySnapshot, CapabilityState, CapabilityViolation,
    validate_execution_target, well_known_flags,
};
pub use error::{NativeError, NativeRefusal, NativeResult};
pub use events::{
    AdvisorOutcome, AdvisorUsage, BillingInclusion, FailureClass, McpServerStatus, NativeEvent,
    NativeNormalizedUsage, NativeTerminalOutcome, NativeUsage, ProcessTerminalEvidence, TokenSet,
    UsageProvenance, VendorToolPhase,
};
pub use frozen::{
    BROKER_PAYLOAD_KEY, BrokerLimitsSpec, BrokerSpec, BrokerToolSpec,
    CONTINUATION_SCOPE_PAYLOAD_KEY, ContinuationScope, EXECUTION_TARGET_PAYLOAD_KEY,
    TURN_INPUT_PAYLOAD_KEY, parse_target, validate_frozen_semantics, validate_frozen_stanza,
};
pub use images::{
    ALLOWED_IMAGE_MEDIA_TYPES, ImageInput, MAX_IMAGE_BYTES, MAX_TURN_IMAGES, NativeImageResolver,
    ResolvedImage, base64_encoded_len, sha256_hex, validate_turn_images, verify_resolved_image,
};
pub use interaction::{
    AnswerDisposition, AnswerSubmission, Decision, InteractionKind, InteractionRejection,
    PendingInteraction,
};
pub use ports::{
    AuthEvidence, AuthMode, ContextBlock, ExecutableEvidence, ExecutableLocator, FinishDisposition,
    FrameLine, InterruptPolicy, InterruptReceipt, LaunchPlan, McpEndpointSpec, NativeBackend,
    OwnedChildHandle, PermissionPromptPolicy, PolicyState, PreflightReport, ProcessExit,
    ProcessSupervisor, ProtocolViolation, ResourceLimits, STDERR_TAIL_MAX_BYTES,
    StreamFrameAdapter, TransportFault, TurnInput, TurnResume, bounded_stderr_tail, collect_frames,
    fingerprint, with_stderr_suffix,
};
pub use repository::{
    BindNativeSession, CommitContinuation, NativeContinuationBinding, NativeRunRepository,
    NativeSessionBinding,
};
pub use target::{
    AuthExpectation, CONTENT_POLICY_VERSION, CONTENT_SCHEMA_VERSION, CodingPermissionMode,
    CodingPolicy, CodingSandbox, ContentPolicy, EXECUTION_TARGET_SCHEMA_VERSION, ExecutionTarget,
    FeatureClass, GUEST_WORKSPACE_ROOT, MAX_ADVISOR_MODEL_LEN, ModelLoopTarget,
    NativeExecutionTarget, NativeProfile, is_valid_advisor_model, is_valid_binding_identity,
    is_valid_guest_workspace,
};
