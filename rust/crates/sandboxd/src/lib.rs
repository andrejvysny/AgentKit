//! Guest supervisor of the Track B sandbox backend (ADR 0039). The binary
//! runs as PID 1 of a sandbox container and serves the host over the
//! framed protocol of `agentkit-sandbox-proto`: it dials the host's control
//! socket, checks `hello` and answers it with the launcher's channel token
//! (never logged), then runs commands and file operations for the
//! host until `shutdown` or until the channel is lost, when it ends every
//! process, syncs and exits.
//!
//! - Commands: `bash -c` in a new session, clean
//!   environment from the image's environment file, output through a pipe
//!   into `/workspace/.sandbox/logs/<op>.log` bounded by the output limit,
//!   deadline, cancel, and one receipt per operation id.
//! - Files: atomic, digest-checked writes (compare-and-swap with
//!   protocol 3); bounded reads and listings; a usage count that says when
//!   part of a tree could not be measured; `find` and `search` through the
//!   image's ripgrep with a fixed argv; `unpack` of a checked tar stream
//!   into a new directory.
//!   Every path below `/workspace` and `/home/agent` is resolved one
//!   component at a time without following links.
//! - Processes: what ends with an operation depends on the
//!   [`ProcessMode`]; as PID 1 every process but the supervisor ends.
//! - Egress: a TCP shim on `127.0.0.1:3128` piping to the host's egress
//!   socket.
//! - Transport: in a container both links are unix sockets; in a microVM
//!   guest (Linux, ADR 0040 §4) the supervisor listens on a vsock port
//!   for its one control connection and the shim pipes to the host over
//!   vsock ([`Transport`]). The session over either is the same.
//!
//! Logs go to stderr and name lifecycle events only, never a command or
//! its output.
//!
//! The core is portable Unix and tested on macOS; `prctl`, `kill(-1)` as
//! PID 1 and the `/proc` descendant sweep are Linux-only and verified in a
//! container of the image.

mod config;
mod conn;
mod envfile;
mod error;
mod exec;
mod fence;
mod files;
mod listing;
mod optable;
mod output;
mod paths;
mod reaper;
mod search;
mod server;
mod shim;
// Only a vsock guest (Linux) accepts its control channel; the tests drive
// the same accept path over a unix listener everywhere.
#[cfg(any(target_os = "linux", test))]
mod transport;
mod unpack;
mod usage;
mod write;

use std::io;

pub use config::{Config, ProcessMode, Transport};
pub use error::{ConfigError, HandshakeError, StartupError};
pub use server::{Exit, run, run_with, serve};

/// Require an unprivileged production identity, then make the process
/// non-dumpable and a child subreaper (Linux), before anything else runs.
/// Embedded supervisors share their process and change nothing; on
/// non-Linux platforms without `prctl` hardening is a no-op.
pub fn harden_process(mode: ProcessMode) -> io::Result<()> {
    if mode == ProcessMode::Embedded {
        return Ok(());
    }
    let euid = agentkit_sys::effective_uid().map_err(io::Error::other)?;
    require_unprivileged(mode, euid)?;
    required(agentkit_sys::set_non_dumpable())?;
    required(agentkit_sys::set_child_subreaper())
}

fn require_unprivileged(mode: ProcessMode, euid: u32) -> io::Result<()> {
    if mode != ProcessMode::Embedded && euid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the sandbox supervisor must not run as root",
        ));
    }
    Ok(())
}

fn required(outcome: io::Result<()>) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // Linux is the production guest. Missing either prctl guarantee means
        // we cannot account for detached descendants or protect supervisor
        // state from same-uid workloads, so startup must fail closed.
        outcome
    }
    #[cfg(not(target_os = "linux"))]
    {
        match outcome {
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                eprintln!("agentkit-sandboxd: process hardening is unsupported on this platform");
                Ok(())
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn unsupported_hardening_is_a_linux_startup_error() {
        let unsupported = || Err(io::Error::from(io::ErrorKind::Unsupported));
        #[cfg(target_os = "linux")]
        assert_eq!(
            required(unsupported()).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        #[cfg(not(target_os = "linux"))]
        assert!(required(unsupported()).is_ok());
    }

    #[test]
    fn production_supervisor_modes_refuse_root_identity() {
        for mode in [ProcessMode::Init, ProcessMode::Supervisor] {
            assert_eq!(
                require_unprivileged(mode, 0).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(require_unprivileged(mode, 1000).is_ok());
        }
        assert!(require_unprivileged(ProcessMode::Embedded, 0).is_ok());
    }
}
