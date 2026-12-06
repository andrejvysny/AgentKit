//! Real `sandbox-exec` checks that a sandboxed command stays inside its
//! workspace folder: no reads of sibling folders or credentials, no writes
//! outside the root and scratch, no escape through a symlink, and no reads
//! of secret files (`.env`, keys) the file tools already refuse. System
//! folders stay readable by design: commands need their binaries and
//! libraries. Skipped where `sandbox-exec` is missing.

#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agentkit_toolpacks_coding::sandbox::{
    SANDBOX_EXEC, SandboxPolicy, sandbox_profile, toolchain_paths,
};

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    scratch: PathBuf,
    profile: String,
}

impl Fixture {
    fn new(tag: &str) -> Option<Self> {
        Self::build(tag, "root", false)
    }

    /// The fixture lives under `/private/tmp`, a folder the profile denies
    /// reads in, whatever `TMPDIR` says; `root_name` may nest folders.
    fn build(tag: &str, root_name: &str, allow_sensitive: bool) -> Option<Self> {
        if !Path::new(SANDBOX_EXEC).exists() {
            eprintln!("skipped: {SANDBOX_EXEC} missing");
            return None;
        }
        let base = std::fs::canonicalize("/private/tmp")
            .unwrap()
            .join(format!("ak-sbx-conf-{tag}-{}", std::process::id()));
        let root = base.join(root_name);
        let scratch = base.join("scratch");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(base.join("outside/secret.txt"), "outside-secret").unwrap();
        let env: HashMap<String, String> = std::env::vars().collect();
        let profile = sandbox_profile(&SandboxPolicy {
            root: root.to_string_lossy().into_owned(),
            scratch: scratch.to_string_lossy().into_owned(),
            network: false,
            allow_git_writes: false,
            readable: toolchain_paths(&env),
            read_only: vec![],
            allow_sensitive,
        })
        .unwrap();
        Some(Self {
            base,
            root,
            scratch,
            profile,
        })
    }

    fn run(&self, script: &str) -> (i32, String) {
        let mut child = Command::new(SANDBOX_EXEC)
            .args(["-p", &self.profile, "/bin/bash", "-c", script])
            .current_dir(&self.root)
            .env("TMPDIR", &self.scratch)
            .env("HOME", &self.scratch)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if child.try_wait().unwrap().is_some() {
                let out = child.wait_with_output().unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                return (out.status.code().unwrap_or(-1), text);
            }
            assert!(Instant::now() < deadline, "sandboxed `{script}` hung");
            std::thread::sleep(Duration::from_millis(50));
        }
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
    fx.denied(
        "write to /private/tmp",
        "echo x > /private/tmp/ak-sbx-conf-escape",
    );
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
    fx.allowed("cd / then list", "cd / && ls >/dev/null");
    fx.denied("cd / then write", "cd / && echo x > ak-sbx-conf-escape");
}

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
    std::fs::write(fx.root.join(".env"), "TOKEN=1").unwrap();
    fx.denied("cat .env", "cat .env");
}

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
    fx.profile = sandbox_profile(&SandboxPolicy {
        root: fx.root.to_string_lossy().into_owned(),
        scratch: fx.scratch.to_string_lossy().into_owned(),
        network: false,
        allow_git_writes: false,
        readable: toolchain_paths(&env),
        read_only: vec![ro.to_string_lossy().into_owned()],
        allow_sensitive: false,
    })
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
