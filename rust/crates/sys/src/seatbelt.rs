//! macOS Seatbelt (`sandbox-exec`) confinement for a host child process
//! that is not a shell command, such as an MCP stdio server.
//!
//! The rules follow the coding pack's shell profile
//! (`agentkit-toolpacks-coding/src/sandbox.rs`): home, volumes and shared
//! temp roots are unreadable, credential paths are unreadable and
//! unwritable, the escape routes through unsandboxed system services
//! (LaunchServices, AppleEvents, launchd, task ports) are closed, and the
//! network is opt-in. Writes are confined to the declared root.
//!
//! The profile and the argument vector are pure text, so they are built and
//! tested on every platform. Only `sandbox-exec` itself is macOS-only:
//! [`seatbelt_supported`] answers false everywhere else, and a caller that
//! asked for confinement must then refuse to start the process.

use std::path::Path;

/// The macOS Seatbelt launcher. Always this absolute path, never resolved
/// through the child's `PATH`.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Longest path (in bytes) the profile embeds.
const MAX_PROFILE_PATH_BYTES: usize = 1024;

/// Home, volumes and shared temp roots hold credentials and other projects.
const DENIED_READ_ROOTS: &[&str] = &[
    "/Users",
    "/Volumes",
    "/private/tmp",
    "/private/var/folders",
    "/private/var/root",
];

/// Credential stores, denied for reads and writes anywhere, including below
/// the declared root.
const CREDENTIAL_PATTERNS: &[&str] = &[
    "/\\.(netrc|npmrc|pypirc|git-credentials)$",
    "/\\.cargo/credentials(\\.toml)?$",
    "/\\.(ssh|aws|gnupg|kube|docker|azure|terraform\\.d|password-store)(/|$)",
    "/\\.pgpass$",
    "/\\.config/(gh|gcloud|hub)(/|$)",
    "/\\.local/share/keyrings(/|$)",
    "/Library/(Keychains|Cookies)(/|$)",
];

/// `(allow default)` leaves the Mach/AppleEvent plumbing open, which lets a
/// confined process ask an UNSANDBOXED system service to act for it. Same
/// set as the coding pack, which verified it against real `sandbox-exec`.
const ESCAPE_DENIES: &str = concat!(
    "(deny lsopen)",
    "(deny appleevent-send)",
    "(deny mach-lookup (global-name \"com.apple.coreservices.launchservicesd\") ",
    "(global-name-regex #\"^com\\.apple\\.lsd\\.\") ",
    "(global-name \"com.apple.coreservices.quarantine-resolver\"))",
    "(deny mach-priv-task-port)",
    "(deny mach-lookup (global-name-regex #\"^com\\.apple\\.xpc\\.launchd\\.domain\\.\"))",
);

/// With the network off, DNS through `mDNSResponder` and raw PF_SYSTEM
/// sockets are closed too, or a "no network" process could still leak data.
const NO_NETWORK_DENIES: &str = concat!(
    "(deny mach-lookup (global-name \"com.apple.mDNSResponder\") ",
    "(global-name \"com.apple.dnssd.service\"))",
    "(deny system-socket)",
);

/// What one confined process may touch. Every path must already be
/// canonical (Seatbelt matches resolved paths: `/tmp` is `/private/tmp`);
/// the builder does no filesystem access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatbeltPolicy {
    /// The only writable directory; also readable.
    pub root: String,
    /// Extra read-only directories, such as the toolchain the server's
    /// executable lives in. Never writable, even below the root.
    pub readable: Vec<String>,
    /// Whether the process may open network connections.
    pub network: bool,
    /// The user's home directory, raw and canonical; at least one is
    /// required. Each is unreadable, and a grant equal to or above any of
    /// them is refused, as it would re-expose every credential directory
    /// beneath it.
    pub home_dirs: Vec<String>,
}

/// Why a profile or invocation was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SeatbeltError {
    /// A path is relative, too long, or holds a quote, backslash or control
    /// character, so it cannot sit inside an SBPL string literal.
    #[error("a Seatbelt path is not absolute or cannot be embedded in the profile")]
    UnsafePath,
    /// A grant covers `/`, a top-level directory, the home directory or a
    /// denied root, which would undo the profile's denials.
    #[error("a Seatbelt grant covers the home directory or a system root")]
    BroadGrant,
    /// No home directory was given, so the profile could neither refuse a
    /// grant that covers it nor deny reading it.
    #[error("the user's home directory is unknown")]
    UnknownHome,
    /// The program is empty or starts with `-`, so `sandbox-exec` would
    /// read it as an option.
    #[error("the confined program name is empty or looks like an option")]
    InvalidProgram,
}

/// True only where `sandbox-exec` can enforce a profile: macOS with the
/// launcher present.
pub fn seatbelt_supported() -> bool {
    cfg!(target_os = "macos") && Path::new(SANDBOX_EXEC).is_file()
}

/// Whether `path` can be embedded in an SBPL string literal as-is.
fn profile_safe_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() > 1
        && path.len() <= MAX_PROFILE_PATH_BYTES
        && !path
            .chars()
            .any(|ch| ch == '"' || ch == '\\' || ch.is_control())
}

/// `ancestor` equals `path` or contains it.
fn covers(ancestor: &str, path: &str) -> bool {
    let ancestor = ancestor.trim_end_matches('/');
    let path = path.trim_end_matches('/');
    ancestor.is_empty() || ancestor == path || path.starts_with(&format!("{ancestor}/"))
}

/// Refuses a grant that would undo the profile's denials: `/` or any
/// top-level directory, the home directory or an ancestor of it, and a
/// denied root or an ancestor of one. A directory strictly below a denied
/// root (a project under `/Users/me/src`) is the point of the grant and is
/// allowed.
fn checked_grant(path: &str, policy: &SeatbeltPolicy) -> Result<(), SeatbeltError> {
    if !profile_safe_path(path) {
        return Err(SeatbeltError::UnsafePath);
    }
    let trimmed = path.trim_end_matches('/');
    let depth = trimmed.split('/').filter(|part| !part.is_empty()).count();
    if depth < 2
        || trimmed.split('/').any(|part| part == ".." || part == ".")
        || policy
            .home_dirs
            .iter()
            .filter(|home| !home.is_empty())
            .any(|home| covers(trimmed, home))
        || DENIED_READ_ROOTS.iter().any(|root| covers(trimmed, root))
        || trimmed == "/private/var"
    {
        return Err(SeatbeltError::BroadGrant);
    }
    Ok(())
}

fn subpath(path: &str) -> String {
    format!("(subpath \"{}\")", path.trim_end_matches('/'))
}

/// The SBPL profile for `policy`. SBPL applies the last matching rule:
/// broad deny, narrow allow, final deny.
pub fn seatbelt_profile(policy: &SeatbeltPolicy) -> Result<String, SeatbeltError> {
    let homes: Vec<&String> = policy
        .home_dirs
        .iter()
        .filter(|home| !home.is_empty())
        .collect();
    if homes.is_empty() {
        return Err(SeatbeltError::UnknownHome);
    }
    if !homes.iter().all(|home| profile_safe_path(home)) {
        return Err(SeatbeltError::UnsafePath);
    }
    checked_grant(&policy.root, policy)?;
    for path in &policy.readable {
        checked_grant(path, policy)?;
    }
    let mut profile = String::from("(version 1)(allow default)");
    if !policy.network {
        profile.push_str("(deny network*)");
    }
    profile.push_str(ESCAPE_DENIES);
    if !policy.network {
        profile.push_str(NO_NETWORK_DENIES);
    }
    profile.push_str("(deny file-write*)");
    profile.push_str(&format!(
        "(allow file-write* {} (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/dtracehelper\") (regex #\"^/dev/fd/[0-9]+$\"))",
        subpath(&policy.root)
    ));
    if !policy.readable.is_empty() {
        profile.push_str(&format!(
            "(deny file-write* {})",
            policy
                .readable
                .iter()
                .map(|path| subpath(path))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    profile.push_str(&format!(
        "(deny file-read-data {})",
        DENIED_READ_ROOTS
            .iter()
            .copied()
            .chain(homes.iter().map(|home| home.as_str()))
            .map(subpath)
            .collect::<Vec<_>>()
            .join(" ")
    ));
    profile.push_str(&format!(
        "(allow file-read-data {})",
        std::iter::once(&policy.root)
            .chain(policy.readable.iter())
            .map(|path| subpath(path))
            .collect::<Vec<_>>()
            .join(" ")
    ));
    profile.push_str(&format!(
        "(deny file-read-data file-write* {})",
        CREDENTIAL_PATTERNS
            .iter()
            .map(|pattern| format!("(regex #\"{pattern}\")"))
            .collect::<Vec<_>>()
            .join(" ")
    ));
    Ok(profile)
}

/// The program and arguments that run `program arguments…` under the
/// profile for `policy`: `/usr/bin/sandbox-exec -p <profile> program
/// arguments…`. Building it does not check that Seatbelt is available; a
/// caller checks [`seatbelt_supported`] before spawning.
pub fn seatbelt_command(
    policy: &SeatbeltPolicy,
    program: &str,
    arguments: &[String],
) -> Result<(String, Vec<String>), SeatbeltError> {
    if program.is_empty() || program.starts_with('-') || program.contains('\0') {
        return Err(SeatbeltError::InvalidProgram);
    }
    let profile = seatbelt_profile(policy)?;
    let mut args = Vec::with_capacity(arguments.len() + 3);
    args.push("-p".to_owned());
    args.push(profile);
    args.push(program.to_owned());
    args.extend(arguments.iter().cloned());
    Ok((SANDBOX_EXEC.to_owned(), args))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(root: &str) -> SeatbeltPolicy {
        SeatbeltPolicy {
            root: root.to_owned(),
            readable: vec!["/Users/me/.nvm/versions/node/v22/bin".to_owned()],
            network: false,
            home_dirs: vec!["/Users/me".to_owned()],
        }
    }

    fn index(profile: &str, needle: &str) -> usize {
        profile
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} missing from {profile}"))
    }

    #[test]
    fn profile_orders_deny_allow_deny_and_denies_network_by_default() {
        let profile = seatbelt_profile(&policy("/Users/me/src/project")).unwrap();
        assert!(profile.starts_with("(version 1)(allow default)(deny network*)"));
        assert!(profile.contains(ESCAPE_DENIES));
        assert!(profile.contains(NO_NETWORK_DENIES));
        let write_deny = index(&profile, "(deny file-write*)");
        let write_allow = index(
            &profile,
            "(allow file-write* (subpath \"/Users/me/src/project\")",
        );
        let readable_write_deny = index(
            &profile,
            "(deny file-write* (subpath \"/Users/me/.nvm/versions/node/v22/bin\"))",
        );
        let home_deny = index(&profile, "(deny file-read-data (subpath \"/Users\")");
        let root_allow = index(
            &profile,
            "(allow file-read-data (subpath \"/Users/me/src/project\") (subpath \"/Users/me/.nvm/versions/node/v22/bin\"))",
        );
        let credentials = index(&profile, "(deny file-read-data file-write* (regex");
        assert!(write_deny < write_allow);
        assert!(write_allow < readable_write_deny);
        assert!(readable_write_deny < home_deny);
        assert!(home_deny < root_allow);
        assert!(root_allow < credentials, "credential deny must come last");
        assert!(profile.ends_with("))"));
        for pattern in CREDENTIAL_PATTERNS {
            assert!(profile.contains(pattern), "{pattern}");
        }
        assert!(profile.contains("ssh|aws|gnupg"));
    }

    #[test]
    fn network_grant_drops_only_the_network_denies() {
        let mut networked = policy("/Users/me/src/project");
        networked.network = true;
        let profile = seatbelt_profile(&networked).unwrap();
        assert!(!profile.contains("(deny network*)"));
        assert!(!profile.contains(NO_NETWORK_DENIES));
        assert!(profile.contains(ESCAPE_DENIES));
        assert!(profile.contains("(deny file-read-data (subpath \"/Users\")"));
    }

    #[test]
    fn broad_or_unsafe_grants_are_refused() {
        for root in [
            "/Users",
            "/Users/",
            "/Users/me",
            "/Users/me/",
            "/home",
            "/opt",
            "/private",
            "/private/var",
            "/private/tmp",
            "/private/var/folders",
            "/Volumes",
            "/Users/me/src/../..",
        ] {
            assert_eq!(
                seatbelt_profile(&policy(root)),
                Err(SeatbeltError::BroadGrant),
                "{root}"
            );
        }
        // `/` alone is never a profile-safe path, so it fails the first check.
        for root in [
            "/",
            "relative/dir",
            "/Users/me/src/\"q",
            "/Users/me/src/b\\s",
            "/Users/me/src/new\nline",
            "",
        ] {
            assert_eq!(
                seatbelt_profile(&policy(root)),
                Err(SeatbeltError::UnsafePath),
                "{root:?}"
            );
        }
        let mut readable_home = policy("/Users/me/src/project");
        readable_home.readable = vec!["/Users/me".to_owned()];
        assert_eq!(
            seatbelt_profile(&readable_home),
            Err(SeatbeltError::BroadGrant)
        );
        // A canonical home spelled differently from the raw one is also covered.
        let mut canonical = policy("/private/var/home/me");
        canonical.home_dirs.push("/private/var/home/me".to_owned());
        assert_eq!(seatbelt_profile(&canonical), Err(SeatbeltError::BroadGrant));
    }

    #[test]
    fn a_missing_home_is_refused() {
        let mut no_home = policy("/Users/me/src/project");
        no_home.home_dirs = vec![String::new()];
        assert_eq!(seatbelt_profile(&no_home), Err(SeatbeltError::UnknownHome));
        no_home.home_dirs.clear();
        assert_eq!(seatbelt_profile(&no_home), Err(SeatbeltError::UnknownHome));
        let mut unsafe_home = policy("/Users/me/src/project");
        unsafe_home.home_dirs = vec!["/home/\"me\"".to_owned()];
        assert_eq!(
            seatbelt_profile(&unsafe_home),
            Err(SeatbeltError::UnsafePath)
        );
    }

    #[test]
    fn a_home_outside_users_is_denied_before_the_root_allow() {
        let linux_style = SeatbeltPolicy {
            root: "/home/me/src/project".to_owned(),
            readable: Vec::new(),
            network: false,
            home_dirs: vec!["/home/me".to_owned(), "/private/home/me".to_owned()],
        };
        let profile = seatbelt_profile(&linux_style).unwrap();
        let home_deny = index(
            &profile,
            "(subpath \"/private/var/root\") (subpath \"/home/me\") (subpath \"/private/home/me\"))",
        );
        let root_allow = index(
            &profile,
            "(allow file-read-data (subpath \"/home/me/src/project\"))",
        );
        assert!(index(&profile, "(deny file-read-data (subpath \"/Users\")") < home_deny);
        assert!(home_deny < root_allow);
    }

    #[test]
    fn a_root_below_a_denied_root_is_allowed() {
        assert!(seatbelt_profile(&policy("/private/var/folders/ab/T/mcp-root")).is_ok());
        assert!(seatbelt_profile(&policy("/Users/me/Documents/Default Project")).is_ok());
    }

    #[test]
    fn command_wraps_the_program_after_the_profile() {
        let arguments = vec!["--stdio".to_owned(), "x y".to_owned()];
        let (program, args) = seatbelt_command(
            &policy("/Users/me/src/project"),
            "/usr/local/bin/srv",
            &arguments,
        )
        .unwrap();
        assert_eq!(program, SANDBOX_EXEC);
        assert_eq!(args[0], "-p");
        assert_eq!(
            args[1],
            seatbelt_profile(&policy("/Users/me/src/project")).unwrap()
        );
        assert_eq!(&args[2..], ["/usr/local/bin/srv", "--stdio", "x y"]);
    }

    #[test]
    fn option_like_or_empty_programs_are_refused() {
        for program in ["", "-f", "--", "-p"] {
            assert_eq!(
                seatbelt_command(&policy("/Users/me/src/project"), program, &[]),
                Err(SeatbeltError::InvalidProgram),
                "{program:?}"
            );
        }
    }

    #[test]
    fn seatbelt_is_unsupported_off_macos() {
        if !cfg!(target_os = "macos") {
            assert!(!seatbelt_supported());
        }
    }
}
