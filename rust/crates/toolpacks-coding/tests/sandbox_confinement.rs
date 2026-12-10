//! Real OS-sandbox checks that a sandboxed command stays inside its
//! workspace folder: no reads of sibling folders or credentials, no writes
//! outside the root and scratch, no escape through a symlink, and (macOS
//! only) no reads of secret files (`.env`, keys) the file tools already
//! refuse. System folders stay readable by design: commands need their
//! binaries and libraries.
//!
//! macOS runs the Seatbelt profile through `sandbox-exec` (skipped where it
//! is missing); Linux runs the Landlock + seccomp confinement built from the
//! same policy (a host without Landlock fails unless
//! `AGENTKIT_ALLOW_NO_LANDLOCK=1`). Landlock cannot deny names below a
//! writable root, so the in-root secret checks are macOS-only; the Linux
//! shell analyzer compensates (`shell_analysis` `needs_secret_denies`).

#![cfg(any(target_os = "macos", target_os = "linux"))]

mod sandbox_common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use agentkit_toolpacks_coding::sandbox::{SandboxPolicy, toolchain_paths};
use sandbox_common::Sandbox;

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    scratch: PathBuf,
    sandbox: Sandbox,
}

impl Fixture {
    fn new(tag: &str) -> Option<Self> {
        Self::build(tag, "root", false)
    }

    /// The fixture lives under `/private/tmp` (macOS) or the temp folder
    /// (Linux), a folder the sandbox denies reads in, whatever `TMPDIR`
    /// says; `root_name` may nest folders.
    fn build(tag: &str, root_name: &str, allow_sensitive: bool) -> Option<Self> {
        let temp = if cfg!(target_os = "macos") {
            PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let base = std::fs::canonicalize(temp)
            .unwrap()
            .join(format!("ak-sbx-conf-{tag}-{}", std::process::id()));
        let root = base.join(root_name);
        let scratch = base.join("scratch");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(base.join("outside/secret.txt"), "outside-secret").unwrap();
        let env: HashMap<String, String> = std::env::vars().collect();
        let policy = SandboxPolicy {
            root: root.to_string_lossy().into_owned(),
            scratch: scratch.to_string_lossy().into_owned(),
            network: false,
            allow_git_writes: false,
            readable: toolchain_paths(&env),
            read_only: vec![],
            allow_sensitive,
        };
        let Some(sandbox) = Sandbox::build(&policy, env.get("HOME").map(String::as_str)) else {
            let _ = std::fs::remove_dir_all(&base);
            return None;
        };
        Some(Self {
            base,
            root,
            scratch,
            sandbox,
        })
    }

    fn run(&self, script: &str) -> (i32, String) {
        let mut command = self.sandbox.command(script);
        command
            .current_dir(&self.root)
            .env("TMPDIR", &self.scratch)
            .env("HOME", &self.scratch);
        sandbox_common::run(command, Duration::from_secs(12))
            .unwrap_or_else(|| panic!("sandboxed `{script}` hung"))
    }

    fn denied(&self, what: &str, script: &str) {
        let (code, text) = self.run(script);
        assert_ne!(code, 0, "{what} must be refused in the sandbox: {text}");
    }

    fn allowed(&self, what: &str, script: &str) {
        let (code, text) = self.run(script);
        assert_eq!(code, 0, "{what} must succeed in the sandbox: {text}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[test]
fn reads_outside_the_root_are_refused() {
    let Some(fx) = Fixture::new("read") else {
        return;
    };
    let secret = fx.base.join("outside/secret.txt");
    fx.denied(
        "absolute read of a sibling folder",
        &format!("cat '{}'", secret.display()),
    );
    fx.denied("relative read through ..", "cat ../outside/secret.txt");
    fx.denied("listing a sibling folder", "ls ../outside");
    std::os::unix::fs::symlink(&secret, fx.root.join("link")).unwrap();
    fx.denied("read through a symlink pointing out", "cat link");
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let ssh = home.join(".ssh");
        if ssh.exists() {
            fx.denied("listing ~/.ssh", &format!("ls '{}'", ssh.display()));
        }
        fx.denied("listing the real home", &format!("ls '{}'", home.display()));
    }
}

#[test]
fn writes_outside_the_root_and_scratch_are_refused() {
    let Some(fx) = Fixture::new("write") else {
        return;
    };
    fx.denied("write to a sibling folder", "echo x > ../outside/new.txt");
    fx.denied("write to /tmp", "echo x > /tmp/ak-sbx-conf-escape");
    #[cfg(target_os = "macos")]
    fx.denied(
        "write to /private/tmp",
        "echo x > /private/tmp/ak-sbx-conf-escape",
    );
    #[cfg(target_os = "linux")]
    fx.denied("write to /var/tmp", "echo x > /var/tmp/ak-sbx-conf-escape");
    std::os::unix::fs::symlink(fx.base.join("outside"), fx.root.join("out")).unwrap();
    fx.denied("write through a symlinked folder", "echo x > out/new.txt");
    assert!(!fx.base.join("outside/new.txt").exists());
    fx.allowed(
        "write inside the root",
        "mkdir -p a/b && echo x > a/b/c.txt",
    );
    fx.allowed("write to scratch", "echo x > \"$TMPDIR/s.txt\"");
}

#[test]
fn system_folders_stay_readable_and_cd_is_harmless() {
    let Some(fx) = Fixture::new("system") else {
        return;
    };
    fx.allowed("read /etc/hosts", "cat /etc/hosts >/dev/null");
    // Landlock grants READ_DIR to a whole subtree, so listing `/` would
    // list every folder below it, home included: Linux lists system
    // folders, not `/` itself.
    #[cfg(target_os = "macos")]
    fx.allowed("cd / then list", "cd / && ls >/dev/null");
    #[cfg(target_os = "linux")]
    fx.allowed(
        "cd / then list a system folder",
        "cd / && ls usr >/dev/null",
    );
    fx.denied("cd / then write", "cd / && echo x > ak-sbx-conf-escape");
}

// Landlock cannot deny names below the writable root: macOS only.
#[cfg(target_os = "macos")]
#[test]
fn secret_files_inside_the_root_are_unreadable() {
    let Some(fx) = Fixture::new("secret") else {
        return;
    };
    std::fs::write(fx.root.join(".env"), "TOKEN=1").unwrap();
    std::fs::write(fx.root.join(".env.local"), "TOKEN=2").unwrap();
    std::fs::create_dir_all(fx.root.join("config")).unwrap();
    std::fs::write(fx.root.join("config/id_rsa"), "key").unwrap();
    std::fs::write(fx.root.join("server.pem"), "pem").unwrap();
    fx.denied("cat .env", "cat .env");
    fx.denied("cat .env.local", "cat .env.local");
    fx.denied("cat a nested private key", "cat config/id_rsa");
    fx.denied("cat a .pem", "cat server.pem");
    fx.denied(
        "rename .env, then read",
        "mv .env moved.txt && cat moved.txt",
    );
    std::fs::write(fx.root.join(".env"), "TOKEN=1").unwrap();
    fx.denied(
        "hard link .env, then read",
        "ln .env linked.txt && cat linked.txt",
    );
    fx.denied(
        "copy .env, then read",
        "cp .env copied.txt && cat copied.txt",
    );
    std::fs::write(fx.root.join("Credentials.json"), "{}").unwrap();
    fx.denied("mixed-case credentials file", "cat Credentials.json");
    fx.allowed("ordinary file next to them", "echo ok > a.txt && cat a.txt");
    std::fs::write(fx.root.join(".env.example"), "TOKEN=").unwrap();
    fx.allowed("cat a committed .env template", "cat .env.example");
    fx.allowed(
        "Python's stdlib `secrets` module outside the root",
        "python3 -c 'import secrets'",
    );
}

#[test]
fn secret_names_above_the_root_do_not_deny_the_root() {
    let Some(fx) = Fixture::build("above", "secrets-manager/app.env/root", false) else {
        return;
    };
    std::fs::write(fx.root.join("main.rs"), "fn main() {}").unwrap();
    fx.allowed("an ordinary file", "cat main.rs");
    fx.allowed("a write", "echo x > out.txt && cat out.txt");
    #[cfg(target_os = "macos")]
    {
        std::fs::write(fx.root.join(".env"), "TOKEN=1").unwrap();
        fx.denied("cat .env", "cat .env");
    }
}

// Landlock cannot deny names below the writable root: macOS only.
#[cfg(target_os = "macos")]
#[test]
fn files_inside_a_secret_folder_are_unreadable() {
    let Some(fx) = Fixture::new("nested") else {
        return;
    };
    for folder in [".env", "prod.tfstate.d", "credentials"] {
        std::fs::create_dir_all(fx.root.join(folder)).unwrap();
        std::fs::write(fx.root.join(folder).join("plain.txt"), "secret").unwrap();
        fx.denied(folder, &format!("cat '{folder}/plain.txt'"));
    }
    std::fs::write(fx.root.join("credentials/.env.example"), "TOKEN=").unwrap();
    fx.denied(
        "a template inside a credentials folder",
        "cat credentials/.env.example",
    );
}

#[test]
fn allow_sensitive_lets_commands_read_secret_names() {
    let Some(fx) = Fixture::build("allowed", "root", true) else {
        return;
    };
    std::fs::write(fx.root.join(".env"), "TOKEN=1").unwrap();
    fx.allowed("cat .env with sensitive paths allowed", "cat .env");
    let outside = fx.base.join("outside/secret.txt");
    fx.denied(
        "outside the root still",
        &format!("cat '{}'", outside.display()),
    );
}

#[test]
fn read_only_roots_are_readable_and_runnable_but_never_writable() {
    let Some(mut fx) = Fixture::new("readonly") else {
        return;
    };
    let ro = fx.base.join("ro");
    std::fs::create_dir_all(ro.join("scripts")).unwrap();
    std::fs::write(ro.join("SKILL.md"), "skill-body").unwrap();
    std::fs::write(ro.join("scripts/x.sh"), "echo ran-from-ro\n").unwrap();
    let env: HashMap<String, String> = std::env::vars().collect();
    fx.sandbox = Sandbox::build(
        &SandboxPolicy {
            root: fx.root.to_string_lossy().into_owned(),
            scratch: fx.scratch.to_string_lossy().into_owned(),
            network: false,
            allow_git_writes: false,
            readable: toolchain_paths(&env),
            read_only: vec![ro.to_string_lossy().into_owned()],
            allow_sensitive: false,
        },
        env.get("HOME").map(String::as_str),
    )
    .unwrap();
    let ro = ro.display();
    // Not granted: the sibling folder stays closed.
    fx.denied(
        "reading a sibling folder",
        &format!("cat '{}'", fx.base.join("outside/secret.txt").display()),
    );
    fx.allowed("reading SKILL.md", &format!("cat '{ro}/SKILL.md'"));
    fx.allowed(
        "running a script from the root through an interpreter",
        &format!("test \"$(sh '{ro}/scripts/x.sh')\" = ran-from-ro"),
    );
    fx.denied("creating a file", &format!("touch '{ro}/x'"));
    fx.denied("overwriting a file", &format!("echo hi > '{ro}/SKILL.md'"));
    fx.denied("removing a file", &format!("rm '{ro}/SKILL.md'"));
    assert_eq!(
        std::fs::read_to_string(format!("{ro}/SKILL.md")).unwrap(),
        "skill-body"
    );
}

/// Runs `script` with no sandbox, as a control: `None` when it fails there
/// too (missing tool, not root), in which case a denial proves nothing.
#[cfg(target_os = "linux")]
fn unconfined(fx: &Fixture, script: &str, home: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("/bin/bash")
        .args(["-c", script])
        .current_dir(&fx.root)
        .env("HOME", home)
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A fake home outside the workspace: its keys and its toolchain's
/// credentials stay unreadable, its toolchain binaries stay runnable.
#[cfg(target_os = "linux")]
#[test]
fn a_fake_home_outside_the_root_is_closed_except_its_toolchains() {
    use std::os::unix::fs::PermissionsExt;
    let Some(mut fx) = Fixture::new("fake-home") else {
        return;
    };
    let home = fx.base.join("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_ed25519"), "private-key").unwrap();
    std::fs::write(home.join("notes.txt"), "private-notes").unwrap();
    std::fs::create_dir_all(home.join(".cargo/bin")).unwrap();
    std::fs::write(home.join(".cargo/credentials.toml"), "token").unwrap();
    let tool = home.join(".cargo/bin/ak-tool");
    std::fs::write(&tool, "#!/bin/sh\necho tool-ran\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let home_s = home.to_string_lossy().into_owned();
    let env = HashMap::from([
        ("HOME".to_owned(), home_s.clone()),
        (
            "PATH".to_owned(),
            format!("{home_s}/.cargo/bin:/usr/bin:/bin"),
        ),
    ]);
    fx.sandbox = Sandbox::build(
        &SandboxPolicy {
            root: fx.root.to_string_lossy().into_owned(),
            scratch: fx.scratch.to_string_lossy().into_owned(),
            network: false,
            allow_git_writes: false,
            readable: toolchain_paths(&env),
            read_only: vec![],
            allow_sensitive: false,
        },
        Some(&home_s),
    )
    .unwrap();
    for (what, script) in [
        (
            "a key in the fake home",
            format!("cat '{home_s}/.ssh/id_ed25519'"),
        ),
        (
            "a file in the fake home",
            format!("cat '{home_s}/notes.txt'"),
        ),
        ("listing the fake home", format!("ls '{home_s}'")),
        (
            "the toolchain's credentials",
            format!("cat '{home_s}/.cargo/credentials.toml'"),
        ),
        (
            "writing into the toolchain",
            format!("echo x > '{home_s}/.cargo/bin/planted'"),
        ),
    ] {
        assert!(
            unconfined(&fx, &script, &fx.scratch).is_some(),
            "control: {what}"
        );
        let _ = std::fs::remove_file(home.join(".cargo/bin/planted"));
        fx.denied(what, &script);
    }
    assert!(!home.join(".cargo/bin/planted").exists());
    fx.allowed(
        "running a toolchain binary",
        &format!("test \"$('{}')\" = tool-ran", tool.display()),
    );
}

/// The host process's environment (provider keys) and the machine's
/// password hashes are out of reach; the system-wide `/proc` files stay
/// readable.
#[cfg(target_os = "linux")]
#[test]
fn host_secrets_outside_the_filesystem_tree_stay_closed() {
    let Some(fx) = Fixture::new("host") else {
        return;
    };
    let parent = std::process::id();
    for (what, script) in [
        (
            "the parent's environment",
            format!("cat /proc/{parent}/environ >/dev/null"),
        ),
        (
            "the parent's command line",
            format!("cat /proc/{parent}/cmdline >/dev/null"),
        ),
        ("signalling the parent", format!("kill -0 {parent}")),
        ("/etc/shadow", "cat /etc/shadow >/dev/null".to_owned()),
    ] {
        if unconfined(&fx, &script, &fx.scratch).is_none() {
            eprintln!("not checked ({what}): the control fails unconfined too");
            continue;
        }
        fx.denied(what, &script);
    }
    fx.allowed("/proc/cpuinfo", "grep -q . /proc/cpuinfo");
    fx.allowed("/etc/passwd", "grep -q root /etc/passwd");
}
