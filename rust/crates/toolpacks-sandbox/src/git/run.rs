//! Hardened host git (ADR 0050 §4, "Hardened git"): one absolute `git`, a
//! cleared environment, fixed `-c` options and every filter driver the
//! repository config names overridden with nothing. Every call has a
//! deadline and its child is killed when the call is dropped.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::error::{GitFlowError, cut};

/// The deadline of one host git call (ADR 0050 §4).
pub const GIT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Options on every call. `core.hooksPath`, `core.fsmonitor`,
/// `core.attributesFile` and `core.untrackedCache` are the ADR's; the rest
/// keep git from starting a pager, ssh, an external diff, a transport (a
/// partial clone's lazy fetch), an automatic gc or a signing program.
pub const GIT_HARDENING_ARGS: &[&str] = &[
    "--no-pager",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.sshCommand=false",
    "-c",
    "core.askPass=false",
    "-c",
    "core.pager=cat",
    "-c",
    "core.autocrlf=false",
    "-c",
    "diff.external=",
    "-c",
    "protocol.allow=never",
    // A repository's own `protocol.<name>.allow` outranks the general key.
    "-c",
    "protocol.file.allow=never",
    "-c",
    "protocol.git.allow=never",
    "-c",
    "protocol.ssh.allow=never",
    "-c",
    "protocol.http.allow=never",
    "-c",
    "protocol.https.allow=never",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "gc.auto=0",
    "-c",
    "maintenance.auto=false",
    "-c",
    "commit.gpgSign=false",
];

/// The whole environment of a host git call (`env_clear` first).
pub const GIT_HARDENING_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_ATTR_NOSYSTEM", "1"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("LC_ALL", "C"),
];

const STDERR_MAX_BYTES: usize = 64 * 1024;

/// The git binary and the deadline of each call.
#[derive(Debug, Clone)]
pub struct HardenedGit {
    git: PathBuf,
    timeout: Duration,
}

/// One call: arguments after the hardening, extra environment, stdin
/// bytes (none is a null stdin) and the most stdout it may print.
pub(crate) struct GitCall {
    pub(crate) command: &'static str,
    pub(crate) args: Vec<OsString>,
    pub(crate) env: Vec<(&'static str, OsString)>,
    pub(crate) stdin: Option<Vec<u8>>,
    pub(crate) max_stdout: usize,
}

impl GitCall {
    pub(crate) fn new(command: &'static str, args: &[&str]) -> Self {
        Self {
            command,
            args: args.iter().map(OsString::from).collect(),
            env: Vec::new(),
            stdin: None,
            max_stdout: 1 << 20,
        }
    }

    pub(crate) fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub(crate) fn env(mut self, key: &'static str, value: impl Into<OsString>) -> Self {
        self.env.push((key, value.into()));
        self
    }

    pub(crate) fn stdin(mut self, bytes: Vec<u8>) -> Self {
        self.stdin = Some(bytes);
        self
    }

    pub(crate) fn max_stdout(mut self, bytes: usize) -> Self {
        self.max_stdout = bytes;
        self
    }
}

/// What a call printed.
#[derive(Debug)]
pub(crate) struct GitOutput {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
}

impl GitOutput {
    pub(crate) fn success(&self) -> bool {
        self.code == Some(0)
    }

    pub(crate) fn failed(&self, command: &'static str) -> GitFlowError {
        GitFlowError::GitFailed {
            command,
            detail: format!(
                "exit {}: {}",
                self.code
                    .map_or_else(|| "signal".to_owned(), |c| c.to_string()),
                cut(&self.stderr)
            ),
        }
    }
}

impl HardenedGit {
    /// `git` at `path`, which must be absolute.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, GitFlowError> {
        let git = path.into();
        if !git.is_absolute() {
            return Err(GitFlowError::GitConfig {
                detail: format!("git path {} is not absolute", git.display()),
            });
        }
        Ok(Self {
            git,
            timeout: GIT_CALL_TIMEOUT,
        })
    }

    /// The first `git` on `PATH`, resolved once to an absolute path.
    pub fn locate() -> Result<Self, GitFlowError> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("git"))
            .find(|candidate| candidate.is_file())
            .ok_or_else(|| GitFlowError::GitConfig {
                detail: "no git on PATH".to_owned(),
            })
            .and_then(Self::new)
    }

    /// The same git with another per-call deadline.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The binary.
    pub fn path(&self) -> &Path {
        &self.git
    }

    /// `-c filter.<name>.{clean,smudge,process}= -c
    /// filter.<name>.required=false` for every filter driver the config of
    /// `repo` names (local, worktree and included files; system and global
    /// config are off). A name that cannot be written as a `-c` key fails
    /// closed.
    pub(crate) async fn filter_overrides(&self, repo: &Path) -> Result<Vec<String>, GitFlowError> {
        let call = GitCall::new(
            "config",
            &[
                "config",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\.",
            ],
        );
        let output = self.raw(repo, &[], call).await?;
        // `git config --get-regexp` exits 1 when nothing matches.
        if output.code == Some(1) && output.stdout.is_empty() {
            return Ok(Vec::new());
        }
        if !output.success() {
            return Err(GitFlowError::GitConfig {
                detail: cut(&output.stderr),
            });
        }
        let mut names = std::collections::BTreeSet::new();
        for key in output.stdout.split(|b| *b == 0).filter(|k| !k.is_empty()) {
            let key = std::str::from_utf8(key).map_err(|_| GitFlowError::GitConfig {
                detail: "a filter key is not UTF-8".to_owned(),
            })?;
            let name = key
                .strip_prefix("filter.")
                .and_then(|rest| rest.rsplit_once('.'))
                .map(|(name, _)| name)
                .ok_or_else(|| GitFlowError::GitConfig {
                    detail: format!("filter key {key:?} has no driver name"),
                })?;
            if name.is_empty() || name.contains(['=', '\n', '\0']) {
                return Err(GitFlowError::GitConfig {
                    detail: format!("filter driver {name:?} cannot be neutralized"),
                });
            }
            names.insert(name.to_owned());
        }
        Ok(names
            .into_iter()
            .flat_map(|name| {
                [
                    format!("filter.{name}.clean="),
                    format!("filter.{name}.smudge="),
                    format!("filter.{name}.process="),
                    format!("filter.{name}.required=false"),
                ]
            })
            .collect())
    }

    /// Run `call` in `repo` with the hardening and `filters` (from
    /// [`Self::filter_overrides`]).
    pub(crate) async fn run(
        &self,
        repo: &Path,
        filters: &[String],
        call: GitCall,
    ) -> Result<GitOutput, GitFlowError> {
        self.raw(repo, filters, call).await
    }

    async fn raw(
        &self,
        repo: &Path,
        filters: &[String],
        call: GitCall,
    ) -> Result<GitOutput, GitFlowError> {
        let command = call.command;
        let mut process = tokio::process::Command::new(&self.git);
        process.env_clear();
        process.envs(GIT_HARDENING_ENV.iter().copied());
        if let Some(parent) = repo.parent() {
            process.env("GIT_CEILING_DIRECTORIES", parent);
        }
        process.envs(call.env.iter().map(|(k, v)| (k, v)));
        process.args(GIT_HARDENING_ARGS);
        for filter in filters {
            process.arg("-c").arg(filter);
        }
        process.args(&call.args);
        process
            .current_dir(repo)
            .stdin(if call.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = process.spawn().map_err(|error| GitFlowError::GitFailed {
            command,
            detail: format!("spawn: {error}"),
        })?;
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let input = call.stdin;
        let max = call.max_stdout;
        let work = async {
            let write = async {
                if let (Some(mut pipe), Some(bytes)) = (stdin, input) {
                    // A child that stops reading early closes the pipe; its
                    // exit status tells what happened.
                    let _ = pipe.write_all(&bytes).await;
                    let _ = pipe.shutdown().await;
                }
            };
            // Owns the pipe: past `max` it returns and drops the read end,
            // so a child still printing gets EPIPE and ends instead of
            // blocking until the deadline.
            let read_out = async move {
                let mut out = Vec::new();
                let mut chunk = vec![0u8; 64 * 1024];
                loop {
                    let n = stdout.read(&mut chunk).await?;
                    if n == 0 {
                        return Ok::<_, std::io::Error>((out, false));
                    }
                    if out.len() + n > max {
                        return Ok((out, true));
                    }
                    out.extend_from_slice(&chunk[..n]);
                }
            };
            // Keeps the first bytes and drains the rest, so a child that
            // prints a lot to stderr never blocks on a full pipe.
            let read_err = async {
                let mut err = Vec::new();
                let mut chunk = vec![0u8; 16 * 1024];
                while let Ok(n) = stderr.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    let room = STDERR_MAX_BYTES.saturating_sub(err.len());
                    err.extend_from_slice(&chunk[..n.min(room)]);
                }
                err
            };
            let ((), out, err) = tokio::join!(write, read_out, read_err);
            (out, err)
        };
        let ((out, err), status) = match tokio::time::timeout(self.timeout, async {
            let read = work.await;
            match read.0 {
                Ok((_, true)) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    (read, None)
                }
                _ => {
                    let status = child.wait().await;
                    (read, Some(status))
                }
            }
        })
        .await
        {
            Ok(done) => done,
            Err(_) => return Err(GitFlowError::GitTimeout { command }),
        };
        let (stdout, overflow) = out.map_err(|error| GitFlowError::GitFailed {
            command,
            detail: format!("read: {error}"),
        })?;
        if overflow {
            return Err(GitFlowError::GitFailed {
                command,
                detail: format!("printed more than {max} bytes"),
            });
        }
        let status = status
            .expect("a status without overflow")
            .map_err(|error| GitFlowError::GitFailed {
                command,
                detail: format!("wait: {error}"),
            })?;
        Ok(GitOutput {
            code: status.code(),
            stdout,
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A fresh directory below the system temp dir.
    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentkit-run-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-git");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        assert!(
            Command::new("chmod")
                .arg("+x")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        path
    }

    fn plain_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[tokio::test]
    async fn the_overrides_switch_off_a_required_filter_the_repository_names() {
        let dir = temp("filters");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        plain_git(&repo, &["init", "-q"]);
        std::fs::write(repo.join(".gitattributes"), "* filter=evil\n").unwrap();
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        let marker = dir.join("marker");
        let run = format!("sh -c 'touch {}'", marker.display());
        for (key, value) in [
            ("filter.evil.clean", run.as_str()),
            ("filter.evil.process", run.as_str()),
            ("filter.evil.required", "true"),
        ] {
            plain_git(&repo, &["config", key, value]);
        }
        let git = HardenedGit::locate().unwrap();
        let filters = git.filter_overrides(&repo).await.unwrap();
        assert_eq!(
            filters,
            [
                "filter.evil.clean=",
                "filter.evil.smudge=",
                "filter.evil.process=",
                "filter.evil.required=false"
            ]
        );
        // `git add` runs the clean filter; with the overrides nothing runs.
        let add = || GitCall::new("add", &["add", "a.txt"]);
        let output = git.run(&repo, &filters, add()).await.unwrap();
        assert!(output.success(), "{}", output.stderr);
        assert!(!marker.exists());
        // Without them the same call runs the repository's driver.
        std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
        let output = git.run(&repo, &[], add()).await.unwrap();
        assert!(!output.success() || marker.exists());
        assert!(marker.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_filter_name_that_cannot_be_overridden_fails_closed() {
        let dir = temp("bad-filter");
        plain_git(&dir, &["init", "-q"]);
        plain_git(&dir, &["config", "filter.a=b.clean", "x"]);
        let git = HardenedGit::locate().unwrap();
        let error = git.filter_overrides(&dir).await.unwrap_err();
        assert_eq!(error.code(), "git_config_unreadable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_child_printing_past_the_cap_ends_at_once() {
        let dir = temp("flood");
        let git = HardenedGit::new(script(&dir, "while :; do echo 0123456789abcdef; done"))
            .unwrap()
            .with_timeout(Duration::from_secs(20));
        let started = std::time::Instant::now();
        let call = GitCall::new("flood", &[]).max_stdout(4096);
        let error = git.run(&dir, &[], call).await.unwrap_err();
        assert!(
            matches!(&error, GitFlowError::GitFailed { detail, .. } if detail.contains("more than 4096")),
            "{error:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_child_printing_much_to_stderr_is_drained_and_cut() {
        let dir = temp("stderr");
        let body = "i=0; while [ $i -lt 20000 ]; do echo 0123456789abcdef >&2; i=$((i+1)); done; echo done";
        let git = HardenedGit::new(script(&dir, body))
            .unwrap()
            .with_timeout(Duration::from_secs(20));
        let output = git
            .run(&dir, &[], GitCall::new("noise", &[]))
            .await
            .unwrap();
        assert!(output.success());
        assert_eq!(output.stdout, b"done\n");
        assert_eq!(output.stderr.len(), STDERR_MAX_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
