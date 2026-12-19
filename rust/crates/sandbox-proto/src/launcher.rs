//! Messages between the backend adapter and the launcher service
//! (`agentkit-sandbox-launcher`). Control frames only, in the same
//! [`Envelope`] and wire style as [`crate::guest`]. The API is closed: no
//! request names an image, mount, device, flag or network. The launcher
//! validates every workspace id with [`crate::valid_workspace_id`] before
//! it builds a path or volume name.

use serde::{Deserialize, Serialize};

use crate::envelope::Envelope;

/// A launcher request with its id.
pub type RequestEnvelope = Envelope<Request>;
/// A launcher reply with its request's id.
pub type ReplyEnvelope = Envelope<Reply>;

/// Most workspaces one `inventory` answer lists; a launcher holding more
/// lists these and the adapter treats the answer as incomplete.
pub const INVENTORY_MAX: usize = 10_000;

/// A request to the launcher. Tagged by `"type"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Start the workspace's container for `generation`, or confirm it
    /// runs. Refused for a generation at or below one proven stopped, and
    /// while a container of another generation runs. Answers `ensured`
    /// or, for an epoch below the workspace's floor, `fenced`.
    #[serde(rename = "v3_ensure")]
    Ensure {
        /// Workspace id.
        workspace_id: String,
        /// Generation the container serves.
        generation: u64,
        /// Backend ownership epoch, at least 1. Raises the workspace's
        /// durable floor before accessing its machine.
        fence_epoch: u64,
        /// Expected image digest; refused unless it is one of the images
        /// the launcher was configured with (the current one or a retained
        /// older one).
        image_digest: String,
        /// Resources.
        tier: Tier,
    },
    /// Raise the workspace's durable ownership epoch. Answers `fenced`
    /// with the current epoch even when the requested epoch is older.
    #[serde(rename = "v3_fence")]
    Fence {
        /// Workspace id.
        workspace_id: String,
        /// Backend ownership epoch, at least 1.
        fence_epoch: u64,
    },
    /// Stop and remove the container of `generation`. Answers `stopped`
    /// or, if the ownership epoch condition fails, `fenced`.
    #[serde(rename = "v3_stop")]
    Stop {
        /// Workspace id.
        workspace_id: String,
        /// Generation to stop.
        generation: u64,
        /// Grace period before the runtime kills it, in milliseconds.
        grace_ms: u64,
        /// When set, the durable ownership epoch must equal this value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_epoch: Option<u64>,
    },
    /// What runs or might still run for the workspace. Answers `inspected`
    /// if the launcher can identify every potentially live generation.
    #[serde(rename = "v3_inspect")]
    Inspect {
        /// Workspace id.
        workspace_id: String,
    },
    /// Bytes used by the workspace's volumes. Answers `usage`.
    #[serde(rename = "v3_usage")]
    Usage {
        /// Workspace id.
        workspace_id: String,
    },
    /// Recreate the home volume. Refused while a container exists.
    /// Answers `done`.
    #[serde(rename = "v3_reset_home")]
    ResetHome {
        /// Workspace id.
        workspace_id: String,
    },
    /// Remove both volumes. Refused while a container exists. Answers
    /// `done`.
    #[serde(rename = "v3_destroy")]
    Destroy {
        /// Workspace id.
        workspace_id: String,
    },
    /// Every workspace the launcher holds a container or volume for, as
    /// the runtime lists them. Changes nothing. Answers `inventory`.
    #[serde(rename = "v3_inventory")]
    Inventory,
    /// What boundary this launcher's machines have, from host-side checks
    /// only, never from a guest (ADR 0057 §5.1). Changes nothing. Answers
    /// `described`. A launcher that predates it answers `invalid_request`,
    /// and the adapter then assumes [`Boundary::SharedKernel`].
    Describe,
}

/// Longest text field of a `described` answer, in bytes.
pub const DESCRIBE_TEXT_MAX_BYTES: usize = 128;
/// Most recorded items a `described` answer lists.
pub const DESCRIBE_UNMET_MAX: usize = 16;

/// The isolation boundary of a launcher's machines (ADR 0057 §5.4),
/// weakest first. A value this crate does not know reads as
/// [`Boundary::Unknown`]; the adapter refuses it, which keeps the sandbox
/// off (ADR 0057 C-24).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Boundary {
    /// Containers on the host kernel (runc, crun).
    SharedKernel,
    /// A user-space kernel (gVisor).
    UserSpaceKernel,
    /// A hypervisor run by a vendor's stack (Docker Sandboxes).
    #[serde(rename = "vendor_microvm")]
    VendorMicroVm,
    /// A hypervisor and a guest kernel of our own.
    #[serde(rename = "microvm")]
    MicroVm,
    /// A value from a newer launcher.
    #[serde(other)]
    Unknown,
}

/// A recorded checklist item (ADR 0057 §1, R-1 to R-9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordedItem {
    /// R-1: no network device in the guest.
    R1,
    /// R-2: AgentKit owns kernel config, init and boot command line.
    R2,
    /// R-3: the boundary is a hypervisor.
    R3,
    /// R-4: every component is ours or a pinned open-source runtime.
    R4,
    /// R-5: hard disk quota.
    R5,
    /// R-6: status after host loss.
    R6,
    /// R-7: no state shared with the owner's other use of the tool.
    R7,
    /// R-8: the guest reaches no host endpoint but its own.
    R8,
    /// R-9: the machine never outlives its host-side process.
    R9,
    /// A value from a newer launcher.
    #[serde(other)]
    Unknown,
}

/// The answer to `describe`, computed by host-side checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Description {
    /// The machines' isolation boundary.
    pub boundary: Boundary,
    /// The runtime, for example `runc`, `runsc`, `vz` or `sbx`; at most
    /// [`DESCRIBE_TEXT_MAX_BYTES`].
    pub runtime: String,
    /// Its version; at most [`DESCRIBE_TEXT_MAX_BYTES`].
    pub runtime_version: String,
    /// The image this launcher starts for new workspaces.
    pub image_digest: String,
    /// Recorded items not met; at most [`DESCRIBE_UNMET_MAX`].
    pub unmet: Vec<RecordedItem>,
}

/// What the launcher holds for one workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldWorkspace {
    /// Workspace id.
    pub workspace_id: String,
    /// Generation of its running container or VM, if any.
    pub running: Option<u64>,
    /// True when one of its volumes or disk files exists.
    pub has_storage: bool,
}

/// Container resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier {
    /// CPU quota in thousandths of a CPU.
    pub cpus_milli: u32,
    /// Memory limit in bytes.
    pub memory_bytes: u64,
    /// Process limit.
    pub pids: u32,
}

/// A reply from the launcher. Tagged by `"type"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    /// The container of the requested generation runs.
    Ensured {
        /// Runtime container id.
        container_id: String,
        /// The per-generation channel token placed in the container's
        /// environment (`AGENTKIT_CHANNEL_TOKEN`); the guest answers it in
        /// `hello`.
        channel_token: String,
    },
    /// Answer to `fence`, to `ensure` below the current epoch, or to a
    /// conditional `stop` whose epoch did not match.
    Fenced {
        /// The workspace's durable ownership epoch, zero if none was recorded.
        current: u64,
    },
    /// Answer to `stop`.
    Stopped {
        /// True only when the runtime lists no container for that
        /// workspace and generation.
        proven: bool,
        /// Why it is not proven.
        reason: Option<String>,
    },
    /// Answer to `inspect`.
    Inspected {
        /// Highest generation that is running or could still resume, if any.
        running: Option<u64>,
        /// Highest generation proven stopped, if any.
        stopped_through: Option<u64>,
    },
    /// Answer to `usage`.
    Usage {
        /// Bytes used by the workspace volume.
        workspace_bytes: u64,
        /// Bytes used by the home volume.
        home_bytes: u64,
    },
    /// Answer to `inventory`, at most [`INVENTORY_MAX`] entries.
    Inventory {
        /// The workspaces held, in no particular order.
        workspaces: Vec<HeldWorkspace>,
    },
    /// Answer to `describe`.
    Described(Description),
    /// The request completed.
    Done,
    /// The request was refused or failed. The code's fields sit beside
    /// `code` and `message`, for example
    /// `{ "type": "error", "code": "stale_generation", "current": 4, "message": "…" }`.
    Error(LauncherError),
}

/// A refused or failed launcher request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherError {
    /// What failed; its fields are flattened beside `code`.
    #[serde(flatten)]
    pub code: LauncherErrorCode,
    /// Detail for logs; never a discriminant.
    pub message: String,
}

/// Why the launcher refused or failed a request. Tagged by `"code"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum LauncherErrorCode {
    /// The generation is at or below one proven stopped, or another
    /// generation's container runs.
    StaleGeneration {
        /// The generation the launcher holds as current.
        current: u64,
    },
    /// A container of the workspace exists (for `reset_home`, `destroy`).
    Busy,
    /// No such workspace, container or volume.
    NotFound,
    /// The request is malformed (for example an invalid workspace id).
    InvalidRequest,
    /// The container runtime failed.
    RuntimeFailed,
    /// The requested image digest is none of the launcher's configured
    /// images.
    ImageMismatch,
}

#[cfg(test)]
mod tests;
