//! Real OS-sandbox checks of the escape routes: on macOS the Seatbelt
//! profile closes LaunchServices / AppleEvents / launchd / DNS (skipped
//! where `sandbox-exec` is missing); on Linux Landlock + seccomp close unix
//! sockets to unconfined services (the session bus, the Docker socket),
//! the network when it is off, and the host process. Ordinary build
//! tooling keeps working on both.

#![cfg(any(target_os = "macos", target_os = "linux"))]

mod sandbox_common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use agentkit_toolpacks_coding::sandbox::{SandboxPolicy, toolchain_paths};
use sandbox_common::Sandbox;

struct Fixture {
    root: PathBuf,
    scratch: PathBuf,
    sandbox: Sandbox,
}

impl Fixture {
    fn new(tag: &str, network: bool) -> Option<Self> {
        let base = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("ak-sbx-{tag}-{}", std::process::id()));
        let root = base.join("root");
        let scratch = base.join("scratch");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        let env: HashMap<String, String> = std::env::vars().collect();
        let policy = SandboxPolicy {
            root: root.to_string_lossy().into_owned(),
            scratch: scratch.to_string_lossy().into_owned(),
            network,
            allow_git_writes: false,
            readable: toolchain_paths(&env),
            read_only: vec![],
            allow_sensitive: false,
        };
        let Some(sandbox) = Sandbox::build(&policy, env.get("HOME").map(String::as_str)) else {
            let _ = std::fs::remove_dir_all(&base);
            return None;
        };
        Some(Self {
            root,
            scratch,
            sandbox,
        })
    }

    /// Run `bash -c script` inside the sandbox; `None` when it did not
    /// finish within the deadline (and was killed).
    fn run(&self, script: &str, home: Option<&Path>) -> Option<(i32, String)> {
        let mut command = self.sandbox.command(script);
        command.current_dir(&self.root).env("TMPDIR", &self.scratch);
        if let Some(home) = home {
            command.env("HOME", home);
        }
        sandbox_common::run(command, Duration::from_secs(12))
    }

    fn succeeds(&self, what: &str, script: &str) {
        let result = self.run(script, Some(&self.scratch));
        assert!(
            matches!(result, Some((0, _))),
            "{what} must succeed in the sandbox: {result:?}"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.root.parent().unwrap());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn launch_services_apple_events_and_launchd_are_unreachable() {
    let Some(fx) = Fixture::new("escape", false) else {
        return;
    };
    // LaunchServices lookup of an installed app must not resolve.
    let open = fx.run("open -a TextEdit", None);
    assert!(
        !matches!(open, Some((0, _))),
        "`open` must fail in the sandbox: {open:?}"
    );
    // AppleEvents to Terminal: if the escape worked, the (unsandboxed)
    // Terminal would create the marker. A hang or error both mean blocked.
    let marker = fx.root.join("terminal-ran");
    let script = format!(
        "osascript -e 'tell app \"Terminal\" to do script \"touch {}\"'",
        marker.display()
    );
    let osa = fx.run(&script, None);
    assert!(
        !matches!(osa, Some((0, _))),
        "osascript must not drive Terminal: {osa:?}"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !marker.exists(),
        "Terminal executed a command for the sandbox"
    );
    // launchd job submission.
    let submit = fx.run(
        "launchctl submit -l ak.sandbox.escape -- /usr/bin/true",
        None,
    );
    assert!(
        !matches!(submit, Some((0, _))),
        "launchctl submit must fail: {submit:?}"
    );
    let listed = Command::new("/bin/launchctl").arg("list").output().unwrap();
    assert!(
        !String::from_utf8_lossy(&listed.stdout).contains("ak.sandbox.escape"),
        "a launchd job was registered from inside the sandbox"
    );
    let _ = Command::new("/bin/launchctl")
        .args(["remove", "ak.sandbox.escape"])
        .output();
}

#[cfg(target_os = "macos")]
#[test]
fn dns_lookups_fail_when_the_network_is_off() {
    let Some(fx) = Fixture::new("dns", false) else {
        return;
    };
    let result = fx.run(
        "dscacheutil -q host -a name example.com | grep -q ip_address",
        None,
    );
    assert!(
        !matches!(result, Some((0, _))),
        "name resolution must not work offline: {result:?}"
    );
}

#[test]
fn ordinary_tooling_still_works() {
    let Some(fx) = Fixture::new("legit", false) else {
        return;
    };
    fx.succeeds("git --version", "git --version");
    fx.succeeds("workspace write", "echo hi > f && test \"$(cat f)\" = hi");
    fx.succeeds("python3", "python3 -c 1");
    fx.succeeds(
        "node (if installed)",
        "! command -v node >/dev/null || node -e 1",
    );
    fx.succeeds(
        "cc",
        "printf 'int main(){return 0;}' > a.c && cc a.c -o a.out && ./a.out",
    );
    fx.succeeds("pipes", "echo a | sed s/a/b/ | cat >/dev/null");
    if let Some(cargo) = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".cargo/bin/cargo"))
        .filter(|path| path.exists())
    {
        let result = fx.run(
            &format!("{} --version", cargo.display()),
            std::env::var_os("HOME").as_deref().map(Path::new),
        );
        assert!(
            matches!(result, Some((0, _))),
            "cargo --version: {result:?}"
        );
    }
    // `git status` in a repo created outside the sandbox (`.git` is
    // read-only inside it by design).
    let init = Command::new("git")
        .args(["init", "-q"])
        .arg(&fx.root)
        .status()
        .unwrap();
    assert!(init.success());
    fx.succeeds("git status", "git status --short");
}

#[test]
fn ordinary_tooling_still_works_with_the_network_allowed() {
    let Some(fx) = Fixture::new("legit-net", true) else {
        return;
    };
    fx.succeeds("git --version", "git --version");
    fx.succeeds("curl --version", "curl --version >/dev/null");
}

#[cfg(target_os = "linux")]
fn python() -> bool {
    Command::new("python3")
        .args(["-c", "1"])
        .status()
        .is_ok_and(|status| status.success())
}

/// A unix socket served by an unconfined process outside the workspace
/// (standing in for the session bus or the Docker socket) is unreachable in
/// both network modes: Landlock does not cover connecting to a pathname
/// socket, so the seccomp filter refuses `AF_UNIX` sockets outright.
#[cfg(target_os = "linux")]
#[test]
fn unix_sockets_to_unconfined_services_are_unreachable() {
    if !python() {
        eprintln!("skipped: no python3");
        return;
    }
    for network in [false, true] {
        let Some(fx) = Fixture::new(&format!("unix-{network}"), network) else {
            return;
        };
        let socket = fx.scratch.parent().unwrap().join("service.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let script = format!(
            "python3 -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect(\"{}\")'",
            socket.display()
        );
        let control = Command::new("/bin/bash")
            .args(["-c", &script])
            .status()
            .unwrap();
        assert!(
            control.success(),
            "control: the socket is reachable unconfined"
        );
        let result = fx.run(&script, Some(&fx.scratch));
        assert!(
            !matches!(result, Some((0, _))),
            "a unix socket outside the sandbox must be unreachable (network {network}): {result:?}"
        );
        drop(listener);
        fx.succeeds(
            "a socketpair",
            "python3 -c 'import socket; a, b = socket.socketpair(); a.send(b\"x\"); assert b.recv(1) == b\"x\"'",
        );
    }
}

/// With the network off no IPv4/IPv6 socket opens (so no DNS, no exfil);
/// with it on, one does.
#[cfg(target_os = "linux")]
#[test]
fn the_network_switch_decides_inet_sockets() {
    if !python() {
        eprintln!("skipped: no python3");
        return;
    }
    let script =
        "python3 -c 'import socket; socket.socket(socket.AF_INET, socket.SOCK_DGRAM).close()'";
    let Some(off) = Fixture::new("net-off", false) else {
        return;
    };
    let result = off.run(script, Some(&off.scratch));
    assert!(
        !matches!(result, Some((0, _))),
        "an IPv4 socket must fail with the network off: {result:?}"
    );
    let Some(on) = Fixture::new("net-on", true) else {
        return;
    };
    on.succeeds("an IPv4 socket with the network on", script);
}

/// The sandbox cannot signal or read the host process that spawned it.
#[cfg(target_os = "linux")]
#[test]
fn the_host_process_is_out_of_reach() {
    let Some(fx) = Fixture::new("host", false) else {
        return;
    };
    let host = std::process::id();
    for script in [
        format!("kill -0 {host}"),
        format!("cat /proc/{host}/environ >/dev/null"),
    ] {
        let result = fx.run(&script, Some(&fx.scratch));
        assert!(
            !matches!(result, Some((0, _))),
            "`{script}` must fail in the sandbox: {result:?}"
        );
    }
}
