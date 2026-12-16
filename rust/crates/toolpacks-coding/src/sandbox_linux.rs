//! The Linux sandbox for the shell tools: a Landlock ruleset plus a seccomp
//! filter (both in `agentkit-sys`) that mirror the macOS Seatbelt profile in
//! [`crate::sandbox`] as far as Landlock can express it.
//!
//! Seatbelt starts from "allow everything" and denies; Landlock grants and
//! cannot deny below a grant. The policy is therefore a fixed allow-list:
//!
//! - read and execute: the system folders (`/usr`, `/bin`, `/lib*`, `/opt`,
//!   Nix and Snap stores), the toolchains [`crate::sandbox::toolchain_paths`]
//!   finds, the extra readable folders and the read-only roots;
//! - read only: `/etc` without its credential entries (`shadow`, `sudoers`,
//!   `ssh` host keys, `ssl/private`, ...), a few system-wide `/proc` files,
//!   `/proc/sys`, the CPU and cgroup parts of `/sys`, and the random devices;
//! - read and write: the workspace root and the pack's scratch folder (also
//!   `TMPDIR`), plus `/dev/null`, `/dev/zero`, `/dev/full` and `/dev/tty`
//!   (no device ioctls);
//! - nothing else: not the home folder (outside the workspace), `/tmp`,
//!   `/var`, `/run`, `/mnt`, `/media`, `/srv`, `/dev/shm` or the rest of
//!   `/proc`. Landlock's ptrace scoping covers another process's `mem` but
//!   not its `environ` or `cmdline`, so `/proc` is never granted whole: the
//!   host's environment holds provider keys.
//!
//! Network: the seccomp filter refuses `socket(2)` for every family when the
//! network is off and allows only IPv4, IPv6 and routing netlink when it is
//! on. `AF_UNIX` sockets are refused in both modes because a pathname socket
//! (the session bus, the Docker socket) would let an unconfined service act
//! for the command; Seatbelt allows them with the network on, so Linux is
//! stricter here. `socketpair(2)` works.
//!
//! Not expressible with Landlock, and therefore weaker than Seatbelt:
//! - `.git` is writable like the rest of the workspace (Seatbelt fences it,
//!   or its hooks and config with `allowGitWrites`). `git_inspect` still
//!   neutralises hooks, fsmonitor and drivers, but a planted hook runs if
//!   the user later runs git outside the sandbox.
//! - Sensitive names inside the workspace (`.env`, keys, `credentials*`)
//!   are readable by commands even when the file tools refuse them. The
//!   shell analyzer (ADR 0044) therefore proves nothing that walks a folder
//!   on this sandbox ([`confinement_denies_root_secrets`]).
//! - A read-only root inside the workspace or the scratch folder cannot be
//!   kept read-only, and a workspace at or above the home folder cannot be
//!   kept away from `~/.ssh`: both are refused rather than run weaker.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentkit_sys::{ConfineError, Confinement, ConfinementPolicy, PathAccess, PathRule};

use crate::errors::CodingError;
use crate::sandbox::{SandboxEnvironment, SandboxPolicy, home_dir, is_home_or_ancestor};

/// Which OS sandbox confines `run_command` on this host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxEngine {
    /// macOS `sandbox-exec` with the Seatbelt profile.
    Seatbelt,
    /// Linux Landlock (at the given ABI) plus seccomp.
    Landlock {
        /// The kernel's Landlock ABI.
        abi: u32,
    },
    /// No sandbox this pack can enforce here.
    Unavailable,
}

/// The sandbox that would confine commands for `env`. `env.platform` is
/// the pack's platform (a test seam); Landlock is used only when it says
/// `linux` and the process really runs on a Linux kernel that supports it.
pub fn sandbox_engine(env: &SandboxEnvironment) -> SandboxEngine {
    if crate::sandbox::sandbox_available(env) {
        return SandboxEngine::Seatbelt;
    }
    if env.platform == "linux"
        && cfg!(target_os = "linux")
        && let Ok(abi) = agentkit_sys::confinement_support()
    {
        return SandboxEngine::Landlock { abi };
    }
    SandboxEngine::Unavailable
}

/// Why the Linux sandbox is unavailable here, for the refusal message.
pub fn linux_unavailable_reason() -> String {
    match agentkit_sys::confinement_support() {
        Ok(abi) => format!("Landlock ABI {abi} available"),
        Err(error) => error.to_string(),
    }
}

/// Whether the sandbox in force denies sensitive names (`.env`, keys)
/// inside the workspace, as Seatbelt does. The shell analyzer relies on it
/// for commands that walk folders; Landlock cannot express it.
pub fn confinement_denies_root_secrets() -> bool {
    cfg!(target_os = "macos")
}

/// System folders commands read and run from.
const SYSTEM_READ_EXEC: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/opt",
    "/nix",
    "/snap",
    "/gnu",
    "/run/current-system",
    "/run/booted-system",
];

/// `/etc` entries that hold secrets or host credentials; every other entry
/// is granted read-only. `ssh` and `ssl` are walked one level instead.
const ETC_DENIED: &[&str] = &[
    "shadow",
    "shadow-",
    "gshadow",
    "gshadow-",
    "sudoers",
    "sudoers.d",
    "security",
    "krb5.keytab",
    "wireguard",
    "NetworkManager",
    "docker",
    "containers",
    "credstore",
    "credstore.encrypted",
    "ipsec.secrets",
    "ipsec.d",
    "ppp",
    "openvpn",
];
/// Entries of `/etc/ssh` and `/etc/ssl` that are granted (host keys and
/// `ssl/private` are not).
const ETC_SSH_ALLOWED: &[&str] = &["ssh_config", "ssh_config.d", "moduli"];
const ETC_SSL_DENIED: &[&str] = &["private"];

/// System-wide `/proc` entries (never per-process ones).
const PROC_READ: &[&str] = &[
    "/proc/cpuinfo",
    "/proc/meminfo",
    "/proc/stat",
    "/proc/loadavg",
    "/proc/uptime",
    "/proc/version",
    "/proc/filesystems",
    "/proc/sys",
];
const SYS_READ: &[&str] = &["/sys/devices/system/cpu", "/sys/fs/cgroup"];
const DEV_READ_WRITE: &[&str] = &["/dev/null", "/dev/zero", "/dev/full", "/dev/tty"];
const DEV_READ: &[&str] = &["/dev/random", "/dev/urandom"];

/// Names that hold credentials when they sit directly inside a granted
/// toolchain folder (`~/.cargo/credentials.toml`); the folder is then
/// granted entry by entry without them. Mirrors the Seatbelt
/// `CREDENTIAL_PATTERNS`.
const CREDENTIAL_ENTRIES: &[&str] = &[
    "credentials",
    "credentials.toml",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".pgpass",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".azure",
    ".terraform.d",
    ".password-store",
    "keyrings",
];

fn rule(path: impl Into<PathBuf>, access: PathAccess) -> PathRule {
    PathRule {
        path: path.into(),
        access,
    }
}

fn refuse(message: impl Into<String>) -> CodingError {
    CodingError::new("shell_isolation_unavailable", message)
}

/// `path` equals `other` or lies below it.
fn within(path: &str, other: &str) -> bool {
    let path = path.trim_end_matches('/');
    let other = other.trim_end_matches('/');
    path == other || path.starts_with(&format!("{other}/"))
}

/// Grants `dir` whole, or entry by entry without `skip` when one of its
/// entries is in `skip`. A folder that cannot be listed is granted whole:
/// the grant is only as wide as the folder anyway. Entry by entry, a
/// symlink is skipped: a rule follows it, so it would grant its target
/// (wherever that is) instead of a path inside `dir`.
fn grant_without(rules: &mut Vec<PathRule>, dir: &Path, access: PathAccess, skip: &[&str]) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        rules.push(rule(dir, access));
        return;
    };
    let entries: Vec<std::fs::DirEntry> = entries.flatten().collect();
    let skipped = |name: &std::ffi::OsStr| skip.iter().any(|denied| name == *denied);
    if !entries.iter().any(|entry| skipped(&entry.file_name())) {
        rules.push(rule(dir, access));
        return;
    }
    for entry in entries {
        let is_link = entry.file_type().map_or(true, |kind| kind.is_symlink());
        if !skipped(&entry.file_name()) && !is_link {
            rules.push(rule(entry.path(), access));
        }
    }
}

/// An `/etc` symlink is granted only when its target is a system path: a
/// rule follows the link, and `/etc/mtab` (`/proc/self/mounts`) would
/// otherwise grant a file of the process that builds the policy.
fn etc_link_target_allowed(path: &Path) -> bool {
    let Ok(target) = std::fs::canonicalize(path) else {
        return false;
    };
    let target = target.to_string_lossy();
    [
        "/etc",
        "/usr",
        "/run/systemd/resolve",
        "/run/current-system",
        "/nix/store",
        "/var/lib/dpkg/alternatives",
    ]
    .iter()
    .any(|allowed| within(&target, allowed))
}

/// Grants `/etc` without its credential entries.
fn etc_rules(rules: &mut Vec<PathRule>) {
    let Ok(entries) = std::fs::read_dir("/etc") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if ETC_DENIED.contains(&name) {
            continue;
        }
        let path = Path::new("/etc").join(name);
        if entry.file_type().map_or(true, |kind| kind.is_symlink())
            && !etc_link_target_allowed(&path)
        {
            continue;
        }
        match name {
            "ssh" => {
                for allowed in ETC_SSH_ALLOWED {
                    rules.push(rule(path.join(allowed), PathAccess::Read));
                }
            }
            "ssl" => grant_without(rules, &path, PathAccess::Read, ETC_SSL_DENIED),
            _ => rules.push(rule(path, PathAccess::Read)),
        }
    }
}

/// The Landlock policy for `policy`. `home` is the command environment's
/// `HOME` (the passwd entry's home is checked as well).
pub fn landlock_policy(
    policy: &SandboxPolicy,
    home: Option<&str>,
) -> Result<ConfinementPolicy, CodingError> {
    let homes: Vec<(String, Option<String>)> = home
        .map(str::to_owned)
        .into_iter()
        .chain(home_dir())
        .filter(|home| !home.is_empty())
        .map(|home| {
            let real = std::fs::canonicalize(&home)
                .ok()
                .map(|real| real.to_string_lossy().into_owned());
            (home, real)
        })
        .collect();
    // "/" and "/home" count even without a home: `is_home_or_ancestor`
    // names them.
    let covers_home = |path: &str| {
        is_home_or_ancestor(path, "/", None)
            || homes
                .iter()
                .any(|(home, real)| is_home_or_ancestor(path, home, real.as_deref()))
    };
    for (label, path) in [
        ("workspace root", &policy.root),
        ("scratch folder", &policy.scratch),
    ] {
        if !path.starts_with('/') {
            return Err(refuse(format!(
                "the {label} is not an absolute path; refusing to build the Linux sandbox"
            )));
        }
        if covers_home(path) {
            return Err(refuse(format!(
                "the {label} ({path}) is the home folder or contains it; the Linux sandbox cannot keep ~/.ssh and other credentials out of it"
            )));
        }
    }
    for read_only in &policy.read_only {
        for (label, writable) in [
            ("workspace root", &policy.root),
            ("scratch folder", &policy.scratch),
        ] {
            if within(read_only, writable) || within(writable, read_only) {
                return Err(refuse(format!(
                    "the read-only root {read_only} overlaps the {label}; the Linux sandbox cannot keep it read-only"
                )));
            }
        }
    }
    let mut rules: Vec<PathRule> = SYSTEM_READ_EXEC
        .iter()
        .map(|path| rule(*path, PathAccess::ReadExec))
        .collect();
    etc_rules(&mut rules);
    rules.extend(PROC_READ.iter().map(|path| rule(*path, PathAccess::Read)));
    rules.extend(SYS_READ.iter().map(|path| rule(*path, PathAccess::Read)));
    rules.extend(
        DEV_READ_WRITE
            .iter()
            .map(|path| rule(*path, PathAccess::ReadWriteFile)),
    );
    rules.extend(DEV_READ.iter().map(|path| rule(*path, PathAccess::Read)));
    for readable in &policy.readable {
        // As `toolchain_paths` already does: a grant of the home folder (or
        // above) would re-open every credential folder beneath it.
        if !readable.starts_with('/') || covers_home(readable) {
            continue;
        }
        grant_without(
            &mut rules,
            Path::new(readable),
            PathAccess::ReadExec,
            CREDENTIAL_ENTRIES,
        );
    }
    for read_only in &policy.read_only {
        if read_only.starts_with('/') && !covers_home(read_only) {
            rules.push(rule(read_only, PathAccess::ReadExec));
        }
    }
    rules.push(rule(&policy.root, PathAccess::ReadWrite));
    rules.push(rule(&policy.scratch, PathAccess::ReadWrite));
    Ok(ConfinementPolicy {
        rules,
        network: policy.network,
    })
}

/// Builds the confinement for one command, or refuses with
/// `shell_isolation_unavailable`.
pub fn landlock_confinement(
    policy: &SandboxPolicy,
    home: Option<&str>,
) -> Result<Arc<Confinement>, CodingError> {
    let policy = landlock_policy(policy, home)?;
    Confinement::new(&policy).map(Arc::new).map_err(|error| {
        let detail = match &error {
            ConfineError::Rule { .. } | ConfineError::Syscall { .. } => {
                "the Linux sandbox could not be built"
            }
            _ => "the Linux sandbox is not available",
        };
        refuse(format!(
            "{detail} ({error}); refusing to run an unsandboxed command. Set sandbox: \"off\" explicitly to accept that."
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(root: &str, scratch: &str) -> SandboxPolicy {
        SandboxPolicy {
            root: root.to_owned(),
            scratch: scratch.to_owned(),
            network: false,
            allow_git_writes: false,
            readable: vec![],
            read_only: vec![],
            allow_sensitive: false,
        }
    }

    fn granted(policy: &ConfinementPolicy, path: &str) -> Option<PathAccess> {
        policy
            .rules
            .iter()
            .rev()
            .find(|rule| rule.path == Path::new(path))
            .map(|rule| rule.access)
    }

    #[test]
    fn the_root_and_scratch_are_writable_and_system_folders_read_only() {
        let built = landlock_policy(&policy("/w/root", "/w/scratch"), Some("/home/me")).unwrap();
        assert_eq!(granted(&built, "/w/root"), Some(PathAccess::ReadWrite));
        assert_eq!(granted(&built, "/w/scratch"), Some(PathAccess::ReadWrite));
        assert_eq!(granted(&built, "/usr"), Some(PathAccess::ReadExec));
        assert_eq!(
            granted(&built, "/dev/null"),
            Some(PathAccess::ReadWriteFile)
        );
        for never in [
            "/",
            "/home",
            "/home/me",
            "/root",
            "/tmp",
            "/var",
            "/run",
            "/proc",
            "/mnt",
            "/media",
            "/dev/shm",
            "/etc/shadow",
            "/etc/sudoers",
            "/etc/ssh",
        ] {
            assert_eq!(granted(&built, never), None, "{never}");
        }
        assert!(!built.network);
    }

    #[test]
    fn a_root_at_or_above_home_is_refused() {
        for root in ["/home/me", "/home", "/"] {
            let error = landlock_policy(&policy(root, "/w/scratch"), Some("/home/me")).unwrap_err();
            assert_eq!(error.code, "shell_isolation_unavailable", "{root}");
        }
        let error = landlock_policy(&policy("/w/root", "/home/me"), Some("/home/me")).unwrap_err();
        assert!(
            error.message.contains("scratch folder"),
            "{}",
            error.message
        );
        landlock_policy(&policy("/home/me/project", "/w/scratch"), Some("/home/me")).unwrap();
    }

    #[test]
    fn a_read_only_root_overlapping_a_writable_one_is_refused() {
        for read_only in ["/w/root/skills", "/w/root", "/w", "/w/scratch/x"] {
            let mut p = policy("/w/root", "/w/scratch");
            p.read_only = vec![read_only.to_owned()];
            let error = landlock_policy(&p, None).unwrap_err();
            assert!(error.message.contains("read-only root"), "{read_only}");
        }
        let mut p = policy("/w/root", "/w/scratch");
        p.read_only = vec!["/skills/a".to_owned(), "/w/rootless".to_owned()];
        let built = landlock_policy(&p, None).unwrap();
        assert_eq!(granted(&built, "/skills/a"), Some(PathAccess::ReadExec));
    }

    #[cfg(unix)]
    #[test]
    fn toolchain_folders_are_granted_without_their_credentials() {
        let base = std::env::temp_dir().join(format!("ak-landlock-policy-{}", std::process::id()));
        let cargo = base.join(".cargo");
        std::fs::create_dir_all(cargo.join("bin")).unwrap();
        std::fs::create_dir_all(cargo.join("registry")).unwrap();
        std::fs::write(cargo.join("credentials.toml"), "token").unwrap();
        std::fs::create_dir_all(base.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), cargo.join("link-out")).unwrap();
        let plain = base.join("plain");
        std::fs::create_dir_all(plain.join("bin")).unwrap();
        let mut p = policy("/w/root", "/w/scratch");
        p.readable = vec![
            cargo.to_string_lossy().into_owned(),
            plain.to_string_lossy().into_owned(),
        ];
        let built = landlock_policy(&p, None).unwrap();
        let path = |p: &Path| p.to_string_lossy().into_owned();
        assert_eq!(granted(&built, &path(&cargo)), None);
        assert_eq!(
            granted(&built, &path(&cargo.join("bin"))),
            Some(PathAccess::ReadExec)
        );
        assert_eq!(
            granted(&built, &path(&cargo.join("registry"))),
            Some(PathAccess::ReadExec)
        );
        assert_eq!(
            granted(&built, &path(&cargo.join("credentials.toml"))),
            None
        );
        assert_eq!(granted(&built, &path(&plain)), Some(PathAccess::ReadExec));
        // The home folder itself is never granted, whoever asks.
        let mut p = policy("/w/root", "/w/scratch");
        p.readable = vec!["/home/me".to_owned(), "/home".to_owned()];
        p.read_only = vec!["/home/me".to_owned()];
        let built_home = landlock_policy(&p, Some("/home/me")).unwrap();
        assert_eq!(granted(&built_home, "/home/me"), None);
        assert_eq!(granted(&built_home, "/home"), None);
        // A symlink entry would grant its target; it is skipped.
        assert_eq!(granted(&built, &path(&cargo.join("link-out"))), None);
        assert!(
            !built
                .rules
                .iter()
                .any(|rule| rule.path == Path::new("/etc/mtab"))
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn the_network_switch_reaches_the_filter() {
        let mut p = policy("/w/root", "/w/scratch");
        p.network = true;
        assert!(landlock_policy(&p, None).unwrap().network);
    }

    #[test]
    fn only_seatbelt_denies_secret_names_inside_the_root() {
        assert_eq!(confinement_denies_root_secrets(), cfg!(target_os = "macos"));
    }

    #[test]
    fn the_engine_follows_the_platform_seam() {
        let windows = SandboxEnvironment {
            platform: "win32".to_owned(),
            sandbox_exec_path: "/bin/sh".to_owned(),
        };
        assert_eq!(sandbox_engine(&windows), SandboxEngine::Unavailable);
        let linux = SandboxEnvironment {
            platform: "linux".to_owned(),
            sandbox_exec_path: String::new(),
        };
        let expected = match agentkit_sys::confinement_support() {
            Ok(abi) if cfg!(target_os = "linux") => SandboxEngine::Landlock { abi },
            _ => SandboxEngine::Unavailable,
        };
        assert_eq!(sandbox_engine(&linux), expected);
    }
}
