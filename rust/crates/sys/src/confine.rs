//! Linux confinement for one child process: a Landlock filesystem ruleset
//! plus a seccomp BPF filter, both built in the parent before the spawn and
//! applied in the child between `fork` and `exec`.
//!
//! The child's `pre_exec` hook makes three async-signal-safe calls and
//! nothing else: `prctl(PR_SET_NO_NEW_PRIVS)`, `landlock_restrict_self` on
//! the prebuilt ruleset descriptor, and `prctl(PR_SET_SECCOMP)` with the
//! prebuilt filter. It allocates nothing and takes no lock.
//!
//! Landlock is an allow-list: a path is reachable only if some rule grants
//! it, and a grant covers the whole hierarchy below its path. A rule can
//! never take away what a rule on an ancestor granted, so a read-only
//! folder inside a writable one cannot be expressed. Callers that need that
//! must refuse instead (see `agentkit-toolpacks-coding`'s Linux sandbox).
//!
//! The seccomp filter:
//! - kills the process on a syscall from a foreign architecture (the i386
//!   compat ABI on x86_64) and refuses the x32 ABI, so no second syscall
//!   table bypasses the checks below;
//! - refuses `socket(2)` for every address family except, with the network
//!   on, `AF_INET`, `AF_INET6` and `AF_NETLINK`/`NETLINK_ROUTE` (the
//!   resolver's interface query). `AF_UNIX` is refused in both modes: a
//!   pathname socket is not covered by the Landlock rights this crate
//!   knows, so a confined process could otherwise reach the session bus or
//!   the Docker socket and have an unconfined service act for it.
//!   `socketpair(2)` stays allowed: its two ends reach nothing else;
//! - refuses `io_uring_*` (its `IORING_OP_SOCKET` creates sockets without
//!   `socket(2)`) and the kernel keyring calls (`keyctl`, `add_key`,
//!   `request_key`), whose session keyring is shared with the parent;
//! - refuses the `TIOCSTI` and `TIOCLINUX` ioctls, which push input into a
//!   terminal that an unconfined shell then reads.
//!
//! With the network off the ruleset also handles Landlock's TCP rights
//! (ABI 4+) and grants none, a second fence behind the seccomp filter. From
//! ABI 6 the ruleset scopes signals and abstract unix sockets to the
//! sandbox, so a confined process cannot signal the host.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// Lowest Landlock ABI the confinement accepts. ABI 1 and 2 do not handle
/// `truncate(2)`, so a confined process could still empty any file it can
/// name; ABI 2 adds cross-directory renames (`REFER`).
pub const LANDLOCK_MIN_ABI: u32 = 3;

/// What a path rule grants below its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathAccess {
    /// Read files and list directories.
    Read,
    /// Read, list and execute.
    ReadExec,
    /// Everything the ruleset handles: read, execute, create, write,
    /// truncate, remove, rename and link. Never device ioctls.
    ReadWrite,
    /// Read and write an existing file (a device node such as `/dev/null`);
    /// no creation, no ioctl.
    ReadWriteFile,
}

/// One grant: `access` below `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathRule {
    /// Absolute path; symlinks are followed when the rule is built.
    pub path: PathBuf,
    /// The rights granted below it.
    pub access: PathAccess,
}

/// The whole policy for one child.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfinementPolicy {
    /// The grants. A path that does not exist is skipped (nothing to
    /// grant); every other failure to open one is an error.
    pub rules: Vec<PathRule>,
    /// Outbound IPv4/IPv6 sockets allowed.
    pub network: bool,
}

/// Why a confinement could not be built or applied. The discriminant is
/// the outcome class; strings and errors are context only (ADR 0021 R7).
#[derive(Debug, thiserror::Error)]
pub enum ConfineError {
    /// Not Linux, or an architecture this filter has no syscall table for.
    #[error("Landlock and seccomp confinement is not supported on this platform")]
    Unsupported,
    /// The kernel has no Landlock (disabled, not built in, or not in the
    /// active LSM list), or only an ABI below [`LANDLOCK_MIN_ABI`].
    #[error("Landlock ABI {LANDLOCK_MIN_ABI}+ is not available (found: {})", found.map_or_else(|| "none".to_owned(), |abi| abi.to_string()))]
    LandlockUnavailable {
        /// The ABI the kernel reported, `None` when it has no Landlock.
        found: Option<u32>,
    },
    /// The kernel has no seccomp filter support.
    #[error("seccomp filtering is not available: {source}")]
    SeccompUnavailable {
        /// The OS error the probe reported.
        source: io::Error,
    },
    /// A rule's path could not be opened or added.
    #[error("cannot grant {path}: {source}")]
    Rule {
        /// The path of the rule.
        path: PathBuf,
        /// The OS error.
        source: io::Error,
    },
    /// A Landlock or seccomp call failed while building the confinement.
    #[error("{call} failed: {source}")]
    Syscall {
        /// The failing call.
        call: &'static str,
        /// The OS error.
        source: io::Error,
    },
}

/// A prebuilt confinement: the Landlock ruleset descriptor and the seccomp
/// program, ready for [`confine_command`] / [`confine_tokio_command`]. Share
/// it through an [`Arc`]; one value can confine many children.
pub struct Confinement {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    inner: imp::Prebuilt,
    abi: u32,
}

impl std::fmt::Debug for Confinement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Confinement")
            .field("abi", &self.abi)
            .finish_non_exhaustive()
    }
}

impl Confinement {
    /// Builds the ruleset and the filter for `policy`. Refuses when the
    /// kernel cannot enforce them ([`confinement_support`]).
    pub fn new(policy: &ConfinementPolicy) -> Result<Self, ConfineError> {
        let abi = confinement_support()?;
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            Ok(Self {
                inner: imp::Prebuilt::new(policy, abi)?,
                abi,
            })
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            let _ = policy;
            let _ = abi;
            Err(ConfineError::Unsupported)
        }
    }

    /// The Landlock ABI the ruleset was built for.
    pub fn abi(&self) -> u32 {
        self.abi
    }
}

/// The Landlock ABI the running kernel offers, probed once per process;
/// `None` when it has none (or this is not Linux).
pub fn landlock_abi() -> Option<u32> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        static ABI: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
        *ABI.get_or_init(imp::probe_landlock_abi)
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        None
    }
}

/// `Ok(abi)` when this host can enforce a [`Confinement`]: Linux on a
/// supported architecture, Landlock at [`LANDLOCK_MIN_ABI`] or newer, and
/// seccomp filtering.
pub fn confinement_support() -> Result<u32, ConfineError> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let abi = landlock_abi();
        match abi {
            Some(abi) if abi >= LANDLOCK_MIN_ABI => {}
            found => return Err(ConfineError::LandlockUnavailable { found }),
        }
        imp::probe_seccomp()?;
        Ok(abi.unwrap_or_default())
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        Err(ConfineError::Unsupported)
    }
}

/// Applies `confinement` to the child `cmd` will spawn, after every other
/// pre-exec step the command already has.
#[cfg(unix)]
pub fn confine_command(cmd: &mut std::process::Command, confinement: Arc<Confinement>) {
    use std::os::unix::process::CommandExt;
    let hook = move || apply_in_child(&confinement);
    // SAFETY: the hook only makes the async-signal-safe calls listed in
    // `apply_in_child`; it allocates nothing and takes no lock, as
    // `pre_exec` requires.
    unsafe { cmd.pre_exec(hook) };
}

/// As [`confine_command`], for a tokio command.
#[cfg(unix)]
pub fn confine_tokio_command(cmd: &mut tokio::process::Command, confinement: Arc<Confinement>) {
    let hook = move || apply_in_child(&confinement);
    // SAFETY: as in `confine_command`.
    unsafe { cmd.pre_exec(hook) };
}

#[cfg(unix)]
fn apply_in_child(confinement: &Confinement) -> io::Result<()> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        confinement.inner.apply()
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = confinement;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod imp;
