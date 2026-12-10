//! OS confinement for MCP stdio servers.
//!
//! A stdio server is third-party code running as the host user. Without
//! confinement it can read the user's home (SSH keys, cloud credentials)
//! and reach the network. [`StdioConfinement::Confined`] wraps the spawn in
//! macOS Seatbelt (`agentkit_sys::seatbelt`): only the declared root is
//! writable, home and credential paths are unreadable, and the network is
//! off unless declared. Where Seatbelt is unavailable (every platform but
//! macOS today) a confined server is refused, never started unconfined.

use crate::McpClientError;
use agentkit_sys::seatbelt::{SeatbeltPolicy, seatbelt_command, seatbelt_supported};
use std::path::{Path, PathBuf};

/// How a stdio MCP server process is confined.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum StdioConfinement {
    /// The server runs as a plain host process with a cleared environment
    /// (the behaviour of [`crate::McpClient::stdio`]).
    #[default]
    None,
    /// The server runs under an OS sandbox, or does not run at all.
    Confined(ConfinedStdio),
}

/// The sandbox a confined stdio server runs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfinedStdio {
    /// The only writable directory; also readable. Must exist. It may not be
    /// `/`, a top-level directory, the home directory or an ancestor of it.
    pub root: PathBuf,
    /// Whether the server may open network connections.
    pub network: bool,
    /// Extra read-only directories, such as the toolchain the executable is
    /// installed in (`~/.nvm/.../bin`). Each must exist, and the same
    /// breadth rule as `root` applies.
    pub readable: Vec<PathBuf>,
}

impl ConfinedStdio {
    /// A confined server with `root`, no network and no extra readable paths.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            network: false,
            readable: Vec::new(),
        }
    }
}

/// The program and arguments to spawn for `executable arguments…` under
/// `confinement`. Refuses, before anything is spawned, when confinement was
/// asked for and cannot be enforced on this host.
pub(crate) fn invocation(
    executable: &str,
    arguments: &[String],
    confinement: &StdioConfinement,
) -> Result<(String, Vec<String>), McpClientError> {
    match confinement {
        StdioConfinement::None => Ok((executable.to_owned(), arguments.to_vec())),
        StdioConfinement::Confined(confined) => {
            if !seatbelt_supported() {
                tracing::warn!(
                    "MCP stdio server asked for confinement this host cannot enforce; refusing to start it"
                );
                return Err(McpClientError::Confinement);
            }
            seatbelt_invocation(executable, arguments, confined, &host_home_dirs())
        }
    }
}

/// The Seatbelt invocation for `confined`, with every path canonicalized
/// (Seatbelt matches resolved paths). Does not check that Seatbelt exists.
pub(crate) fn seatbelt_invocation(
    executable: &str,
    arguments: &[String],
    confined: &ConfinedStdio,
    home_dirs: &[String],
) -> Result<(String, Vec<String>), McpClientError> {
    let policy = SeatbeltPolicy {
        root: canonical(&confined.root)?,
        readable: confined
            .readable
            .iter()
            .map(|path| canonical(path))
            .collect::<Result<_, _>>()?,
        network: confined.network,
        home_dirs: home_dirs.to_vec(),
    };
    seatbelt_command(&policy, executable, arguments).map_err(|error| {
        tracing::warn!(%error, "MCP stdio confinement policy refused");
        McpClientError::Confinement
    })
}

fn canonical(path: &Path) -> Result<String, McpClientError> {
    if !path.is_absolute() {
        return Err(McpClientError::Confinement);
    }
    let real = std::fs::canonicalize(path).map_err(|_| McpClientError::Confinement)?;
    if !real.is_dir() {
        return Err(McpClientError::Confinement);
    }
    real.into_os_string()
        .into_string()
        .map_err(|_| McpClientError::Confinement)
}

/// The host user's home, raw and canonical, so no grant can cover it.
fn host_home_dirs() -> Vec<String> {
    let mut homes = Vec::new();
    if let Some(home) = std::env::var_os("HOME").and_then(|home| home.into_string().ok())
        && !home.is_empty()
    {
        if let Ok(real) = std::fs::canonicalize(&home)
            && let Ok(real) = real.into_os_string().into_string()
        {
            homes.push(real);
        }
        homes.push(home);
    }
    homes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfined_invocation_is_the_plain_command() {
        let args = vec!["--stdio".to_owned()];
        assert_eq!(
            invocation("server", &args, &StdioConfinement::None),
            Ok(("server".to_owned(), args.clone()))
        );
    }

    #[test]
    fn confinement_is_refused_where_seatbelt_is_unavailable() {
        if seatbelt_supported() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let confined = StdioConfinement::Confined(ConfinedStdio::new(root.path()));
        assert_eq!(
            invocation("/bin/sh", &[], &confined),
            Err(McpClientError::Confinement)
        );
    }

    #[test]
    fn seatbelt_invocation_canonicalizes_and_wraps_the_server() {
        let root = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let confined = ConfinedStdio {
            root: root.path().to_owned(),
            network: true,
            readable: vec![tools.path().join(".")],
        };
        let (program, args) = seatbelt_invocation(
            "node",
            &["server.js".to_owned()],
            &confined,
            &["/nonexistent-home".to_owned()],
        )
        .unwrap();
        assert_eq!(program, agentkit_sys::seatbelt::SANDBOX_EXEC);
        assert_eq!(args[0], "-p");
        let real_root = std::fs::canonicalize(root.path()).unwrap();
        let real_tools = std::fs::canonicalize(tools.path()).unwrap();
        assert!(args[1].contains(&format!(
            "(allow file-write* (subpath \"{}\")",
            real_root.display()
        )));
        assert!(args[1].contains(&format!(
            "(deny file-write* (subpath \"{}\"))",
            real_tools.display()
        )));
        assert!(!args[1].contains("(deny network*)"));
        assert_eq!(&args[2..], ["node", "server.js"]);
    }

    #[test]
    fn seatbelt_invocation_refuses_bad_roots_and_programs() {
        let root = tempfile::tempdir().unwrap();
        let real_root = std::fs::canonicalize(root.path()).unwrap();
        let home = real_root.to_string_lossy().into_owned();
        let dummy_home = ["/nonexistent-home".to_owned()];
        let refuse = |confined: ConfinedStdio, program: &str, homes: &[String]| {
            assert_eq!(
                seatbelt_invocation(program, &[], &confined, homes),
                Err(McpClientError::Confinement)
            );
        };
        // The root is the home directory.
        refuse(
            ConfinedStdio::new(root.path()),
            "server",
            std::slice::from_ref(&home),
        );
        // The root is an ancestor of the home directory.
        refuse(
            ConfinedStdio::new(root.path()),
            "server",
            &[format!("{home}/user")],
        );
        // Relative, missing, or a file rather than a directory.
        refuse(ConfinedStdio::new("relative"), "server", &dummy_home);
        refuse(
            ConfinedStdio::new(root.path().join("missing")),
            "server",
            &dummy_home,
        );
        let file = root.path().join("file");
        std::fs::write(&file, b"").unwrap();
        refuse(ConfinedStdio::new(&file), "server", &dummy_home);
        // A readable entry that does not exist.
        let mut missing_readable = ConfinedStdio::new(root.path().join("."));
        missing_readable.readable = vec![root.path().join("missing")];
        let inner = tempfile::tempdir().unwrap();
        missing_readable.root = inner.path().to_owned();
        refuse(missing_readable, "server", &dummy_home);
        // An unknown home cannot be fenced off.
        refuse(ConfinedStdio::new(inner.path()), "server", &[]);
        // The control: the same root with a home is accepted.
        assert!(
            seatbelt_invocation(
                "server",
                &[],
                &ConfinedStdio::new(inner.path()),
                &dummy_home
            )
            .is_ok()
        );
        // `sandbox-exec` would read the program as an option.
        refuse(ConfinedStdio::new(inner.path()), "-f", &dummy_home);
    }
}
