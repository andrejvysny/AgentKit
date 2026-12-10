//! The OS sandbox the `sandbox_confinement` and `sandbox_escape` suites
//! drive: macOS `sandbox-exec` with the Seatbelt profile, or Linux Landlock
//! + seccomp built from the same [`SandboxPolicy`].

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agentkit_toolpacks_coding::sandbox::SandboxPolicy;

pub enum Sandbox {
    #[cfg(target_os = "macos")]
    Seatbelt(String),
    #[cfg(target_os = "linux")]
    Landlock(std::sync::Arc<agentkit_sys::Confinement>),
}

impl Sandbox {
    /// `None` when this host has no sandbox to test (macOS without
    /// `sandbox-exec`). A Linux host without Landlock fails the suite unless
    /// `AGENTKIT_ALLOW_NO_LANDLOCK=1` says that is expected.
    pub fn build(policy: &SandboxPolicy, home: Option<&str>) -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            let _ = home;
            let exec = agentkit_toolpacks_coding::sandbox::SANDBOX_EXEC;
            if !std::path::Path::new(exec).exists() {
                eprintln!("skipped: {exec} missing");
                return None;
            }
            Some(Self::Seatbelt(
                agentkit_toolpacks_coding::sandbox::sandbox_profile(policy).unwrap(),
            ))
        }
        #[cfg(target_os = "linux")]
        {
            match agentkit_sys::confinement_support() {
                Ok(abi) => eprintln!("confining with Landlock ABI {abi} + seccomp"),
                Err(error) => {
                    assert!(
                        std::env::var_os("AGENTKIT_ALLOW_NO_LANDLOCK").is_some(),
                        "this host cannot confine commands ({error}); set AGENTKIT_ALLOW_NO_LANDLOCK=1 to skip"
                    );
                    eprintln!("skipped: {error}");
                    return None;
                }
            }
            Some(Self::Landlock(
                agentkit_toolpacks_coding::sandbox_linux::landlock_confinement(policy, home)
                    .unwrap(),
            ))
        }
    }

    /// `bash -c script` inside the sandbox, stdin closed, output piped.
    pub fn command(&self, script: &str) -> Command {
        let mut command = match self {
            #[cfg(target_os = "macos")]
            Self::Seatbelt(profile) => {
                let mut command = Command::new(agentkit_toolpacks_coding::sandbox::SANDBOX_EXEC);
                command.args(["-p", profile, "/bin/bash", "-c", script]);
                command
            }
            #[cfg(target_os = "linux")]
            Self::Landlock(confinement) => {
                let mut command = Command::new("/bin/bash");
                command.args(["-c", script]);
                agentkit_sys::confine_command(&mut command, std::sync::Arc::clone(confinement));
                command
            }
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

/// Runs `command`; `None` when it did not finish within `limit` (and was
/// killed).
pub fn run(mut command: Command, limit: Duration) -> Option<(i32, String)> {
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + limit;
    loop {
        if child.try_wait().unwrap().is_some() {
            let out = child.wait_with_output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return Some((out.status.code().unwrap_or(-1), text));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
