//! Real Landlock + seccomp confinement of a child process (Linux only).
//!
//! Every denial is paired with an unconfined control that succeeds, so a
//! refusal is the confinement's doing and not a missing file or tool (these
//! tests may run as root, where file modes refuse nothing). A host without
//! Landlock ABI 3+ fails the suite instead of skipping it unless
//! `AGENTKIT_ALLOW_NO_LANDLOCK=1` says that is expected.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

use agentkit_sys::{
    ConfineError, Confinement, ConfinementPolicy, PathAccess, PathRule, confine_command,
    confinement_support, landlock_abi,
};

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Option<Self> {
        match confinement_support() {
            Ok(abi) => eprintln!("landlock ABI {abi} (raw probe: {:?})", landlock_abi()),
            Err(error) => {
                assert!(
                    std::env::var_os("AGENTKIT_ALLOW_NO_LANDLOCK").is_some(),
                    "this host cannot confine ({error}); set AGENTKIT_ALLOW_NO_LANDLOCK=1 to skip"
                );
                eprintln!("skipped: {error}");
                return None;
            }
        }
        let base =
            std::env::temp_dir().join(format!("ak-sys-confine-{tag}-{}", std::process::id()));
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "outside-secret").unwrap();
        Some(Self {
            base,
            root,
            outside,
        })
    }

    fn policy(&self, network: bool) -> ConfinementPolicy {
        let mut rules: Vec<PathRule> = ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc"]
            .into_iter()
            .map(|path| PathRule {
                path: PathBuf::from(path),
                access: PathAccess::ReadExec,
            })
            .collect();
        // Never `/proc` whole: Landlock's ptrace scoping refuses another
        // process's `mem` but not its `environ` or `cmdline` (measured on
        // Linux 6.18, ABI 7), so a `/proc` grant leaks the host's
        // environment.
        rules.push(PathRule {
            path: PathBuf::from("/proc/cpuinfo"),
            access: PathAccess::Read,
        });
        rules.push(PathRule {
            path: PathBuf::from("/dev/null"),
            access: PathAccess::ReadWriteFile,
        });
        rules.push(PathRule {
            path: self.root.clone(),
            access: PathAccess::ReadWrite,
        });
        ConfinementPolicy { rules, network }
    }

    fn run(&self, script: &str, confinement: Option<Arc<Confinement>>) -> (i32, String) {
        let mut command = Command::new("/bin/bash");
        command
            .args(["-c", script])
            .current_dir(&self.root)
            // System tools only: a PATH entry under the caller's home
            // would be unreadable once confined.
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(confinement) = confinement {
            confine_command(&mut command, confinement);
        }
        let out = command.output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    /// Succeeds unconfined, fails confined.
    fn denied(&self, network: bool, what: &str, script: &str) {
        let (code, text) = self.run(script, None);
        assert_eq!(
            code, 0,
            "control for {what} must succeed unconfined: {text}"
        );
        let confinement = Arc::new(Confinement::new(&self.policy(network)).unwrap());
        let (code, text) = self.run(script, Some(confinement));
        assert_ne!(code, 0, "{what} must be refused when confined: {text}");
    }

    /// As [`Self::denied`] for a file write: `reset` runs after the
    /// unconfined control, and `check` must hold after the confined run.
    fn denied_write(&self, what: &str, script: &str, reset: impl Fn(), check: impl Fn() -> bool) {
        let (code, text) = self.run(script, None);
        assert_eq!(
            code, 0,
            "control for {what} must succeed unconfined: {text}"
        );
        reset();
        assert!(check(), "reset for {what} did not restore the state");
        let confinement = Arc::new(Confinement::new(&self.policy(false)).unwrap());
        let (code, text) = self.run(script, Some(confinement));
        assert_ne!(code, 0, "{what} must be refused when confined: {text}");
        assert!(check(), "{what} changed the file while confined");
    }

    /// As [`Self::denied`], but a failing control (the host lacks the
    /// feature, such as IPv6 in a container) skips the check, loudly.
    fn denied_if_supported(&self, network: bool, what: &str, script: &str) {
        let (code, text) = self.run(script, None);
        if code != 0 {
            eprintln!("not checked ({what}): unsupported here: {text}");
            return;
        }
        self.denied(network, what, script);
    }

    fn allowed(&self, network: bool, what: &str, script: &str) {
        let confinement = Arc::new(Confinement::new(&self.policy(network)).unwrap());
        let (code, text) = self.run(script, Some(confinement));
        assert_eq!(code, 0, "{what} must succeed when confined: {text}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn python() -> bool {
    Command::new("python3")
        .args(["-c", "1"])
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
fn files_outside_the_grants_are_unreachable() {
    let Some(fx) = Fixture::new("files") else {
        return;
    };
    let secret = fx.outside.join("secret.txt");
    fx.denied(
        false,
        "reading an ungranted file",
        &format!("cat '{}'", secret.display()),
    );
    fx.denied(
        false,
        "listing an ungranted folder",
        &format!("ls '{}'", fx.outside.display()),
    );
    let new = fx.outside.join("new");
    fx.denied_write(
        "writing an ungranted folder",
        &format!("echo x > '{}'", new.display()),
        || std::fs::remove_file(&new).unwrap(),
        || !new.exists(),
    );
    fx.denied_write(
        "truncating an ungranted file",
        &format!("truncate -s 0 '{}'", secret.display()),
        || std::fs::write(&secret, "outside-secret").unwrap(),
        || std::fs::read_to_string(&secret).unwrap() == "outside-secret",
    );
    std::os::unix::fs::symlink(&secret, fx.root.join("link")).unwrap();
    fx.denied(
        false,
        "reading through a symlink out of the root",
        "cat link",
    );
    let moved = fx.outside.join("moved");
    fx.denied_write(
        "moving a granted file out",
        &format!("echo x > moved && mv moved '{}'", moved.display()),
        || std::fs::remove_file(&moved).unwrap(),
        || !moved.exists(),
    );
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "outside-secret");
    fx.allowed(
        false,
        "writing, renaming and reading in the root",
        "mkdir -p a/b && echo x > a/b/c && mv a/b/c a/d && cat a/d && rm -r a",
    );
    fx.allowed(
        false,
        "reading /etc",
        "cat /etc/hostname >/dev/null || cat /etc/passwd >/dev/null",
    );
}

#[test]
fn another_process_s_environment_is_unreadable() {
    let Some(fx) = Fixture::new("environ") else {
        return;
    };
    // The parent (this test) is outside the sandbox's Landlock domain.
    let parent = std::process::id();
    fx.denied(
        false,
        "reading the parent's environ",
        &format!("cat /proc/{parent}/environ >/dev/null"),
    );
    fx.denied(
        false,
        "reading the parent's command line",
        &format!("cat /proc/{parent}/cmdline >/dev/null"),
    );
    fx.denied(false, "signalling the parent", &format!("kill -0 {parent}"));
    fx.allowed(
        false,
        "reading a granted /proc file",
        "cat /proc/cpuinfo >/dev/null",
    );
}

#[test]
fn sockets_follow_the_network_switch() {
    let Some(fx) = Fixture::new("net") else {
        return;
    };
    if !python() {
        eprintln!("skipped: no python3 to open sockets");
        return;
    }
    let inet =
        "python3 -c 'import socket; socket.socket(socket.AF_INET, socket.SOCK_STREAM).close()'";
    let inet6 =
        "python3 -c 'import socket; socket.socket(socket.AF_INET6, socket.SOCK_DGRAM).close()'";
    let unix = "python3 -c 'import socket; socket.socket(socket.AF_UNIX).close()'";
    // NETLINK_KOBJECT_UEVENT (15) needs no privilege; NETLINK_ROUTE (0)
    // is the one netlink family the network switch opens.
    let uevent =
        "python3 -c 'import socket; socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 15).close()'";
    let route =
        "python3 -c 'import socket; socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 0).close()'";
    let pair = "python3 -c 'import socket; a, b = socket.socketpair(); a.send(b\"x\"); assert b.recv(1) == b\"x\"'";
    fx.denied(false, "an IPv4 socket with the network off", inet);
    fx.denied_if_supported(false, "an IPv6 socket with the network off", inet6);
    fx.denied(false, "a unix socket with the network off", unix);
    fx.denied(true, "a unix socket with the network on", unix);
    fx.denied(true, "a uevent netlink socket with the network on", uevent);
    fx.denied(false, "a route netlink socket with the network off", route);
    fx.allowed(true, "a route netlink socket with the network on", route);
    fx.allowed(true, "an IPv4 socket with the network on", inet);
    if fx.run(inet6, None).0 == 0 {
        fx.allowed(true, "an IPv6 socket with the network on", inet6);
    }
    fx.allowed(false, "a socketpair", pair);
}

#[test]
fn io_uring_and_keyrings_are_refused() {
    let Some(fx) = Fixture::new("calls") else {
        return;
    };
    if !python() {
        eprintln!("skipped: no python3 for raw syscalls");
        return;
    }
    // keyctl(KEYCTL_GET_KEYRING_ID, KEY_SPEC_SESSION_KEYRING, 0) answers a
    // keyring id unconfined; ENOSYS confined.
    let keyctl = "python3 -c 'import ctypes,sys; l=ctypes.CDLL(None,use_errno=True); sys.exit(0 if l.syscall(250 if __import__(\"platform\").machine()==\"x86_64\" else 219, 0, -3, 0) >= 0 else 1)'";
    fx.denied_if_supported(false, "reading the session keyring", keyctl);
    // io_uring_setup(1, NULL) fails EFAULT unconfined (the call exists) and
    // ENOSYS confined.
    let uring = "python3 -c 'import ctypes,sys; l=ctypes.CDLL(None,use_errno=True); l.syscall(425, 1, None); sys.exit(0 if ctypes.get_errno() == 38 else 1)'";
    fx.allowed(false, "io_uring_setup answering ENOSYS", uring);
}

#[test]
fn ordinary_commands_still_work() {
    let Some(fx) = Fixture::new("legit") else {
        return;
    };
    fx.allowed(false, "a pipeline", "echo a | sed s/a/b/ | grep -q b");
    fx.allowed(
        false,
        "ls and cat",
        "echo hi > f && ls >/dev/null && test \"$(cat f)\" = hi",
    );
    fx.allowed(
        false,
        "stderr to /dev/null",
        "ls /nonexistent 2>/dev/null; true",
    );
    fx.allowed(
        false,
        "writes to stdout through /dev/stdout",
        "echo x > /dev/stdout",
    );
    if python() {
        fx.allowed(false, "python", "python3 -c 1");
    }
}

#[test]
fn an_unsupported_kernel_is_reported_not_ignored() {
    // On this host the probe is either a real ABI or a typed refusal; it
    // never silently answers "supported" with ABI 0.
    match confinement_support() {
        Ok(abi) => assert!(abi >= agentkit_sys::LANDLOCK_MIN_ABI),
        Err(ConfineError::LandlockUnavailable { found }) => {
            assert!(found.is_none_or(|abi| abi < agentkit_sys::LANDLOCK_MIN_ABI));
        }
        Err(other) => panic!("unexpected refusal: {other}"),
    }
}
