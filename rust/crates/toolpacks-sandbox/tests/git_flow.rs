//! Clean-clone copy-in and git export against real git (ADR 0055 §4, §5;
//! containment row C-15). The host repository is a real repository in a
//! temporary directory, read and changed only through the reference
//! `GitRepoSource` and `GitPatchApplier`; the guest is the fake backend,
//! whose git steps are scripted with ids computed by real git.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use agentkit_testkit::Program;
use agentkit_toolpacks_sandbox::git::{
    ApplyRequest, CloneIn, ExportIn, ExportOutcome, GitFlow, GitFlowError, GitPatchApplier,
    GitRepoSource, HardenedGit, SessionName,
};
use agentkit_toolpacks_sandbox::{
    PatchAcceptanceScope, PatchProposal, PatchReceipt, PatchSinkError, RepoBase,
    SandboxPatchAcceptance, SandboxPatchSink, SandboxRepoSource,
};
use agentkit_workspaces::{
    AgentId, Binding, FileRef, ObjectFormat, ObjectId, OpContext, OperationId, PatchRefusalReason,
    Sha256, TreeEntry, TreeMode, WorkspaceKey, WorkspaceKind, blob_id, check_repo_path,
    expected_tree_id,
};
use async_trait::async_trait;

// ---- host fixtures ------------------------------------------------------

/// A directory removed when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("agentkit-git-flow-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        Self(base.canonicalize().unwrap())
    }

    fn join(&self, part: &str) -> PathBuf {
        self.0.join(part)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The armed filters, switched off for the test's own git.
const TEST_FILTERS_OFF: &[&str] = &[
    "filter.evil.clean=",
    "filter.evil.smudge=",
    "filter.evil.process=",
    "filter.evil.required=false",
    "filter.evil2.clean=",
    "filter.evil2.smudge=",
    "filter.evil2.process=",
    "filter.evil2.required=false",
];

/// The test's own git: isolated config, hooks, fsmonitor and the armed
/// filters off, fixed identity. Never the code under test.
fn git_with(dir: &Path, args: &[&str], env: &[(&str, &str)], input: Option<&[u8]>) -> Vec<u8> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "owner")
        .env("GIT_AUTHOR_EMAIL", "owner@example.com")
        .env("GIT_COMMITTER_NAME", "owner")
        .env("GIT_COMMITTER_EMAIL", "owner@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .envs(env.iter().copied())
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(TEST_FILTERS_OFF.iter().flat_map(|key| ["-c", key]))
        .args(args)
        .stdin(if input.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("git runs");
    if let Some(bytes) = input {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(bytes).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_with(dir, args, &[], None))
        .unwrap()
        .trim()
        .to_owned()
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn executable(path: &Path) {
    let status = Command::new("chmod").arg("+x").arg(path).status().unwrap();
    assert!(status.success());
}

fn hash_blob(dir: &Path, bytes: &[u8]) -> String {
    String::from_utf8(git_with(
        dir,
        &["hash-object", "-w", "--stdin"],
        &[],
        Some(bytes),
    ))
    .unwrap()
    .trim()
    .to_owned()
}

const HOOKS: &[&str] = &[
    "pre-commit",
    "post-commit",
    "post-checkout",
    "reference-transaction",
    "post-index-change",
    "pre-auto-gc",
    "post-rewrite",
];

/// The owner's repository:
///
/// - tracked: `a.txt`, `bin/run.sh` (executable), `link` → `a.txt`, an
///   LFS pointer, `.gitignore`, `.gitattributes` naming filter `evil` for
///   every path, and a gitlink `sub`;
/// - untracked `.env`, ignored `secrets/key`;
/// - a remote URL with a token;
/// - after the commit: every hook, `core.fsmonitor` and the filters
///   `evil` and `evil2` (required) write a marker into `markers`.
struct HostRepo {
    dir: Temp,
    repo: PathBuf,
    markers: PathBuf,
    scratch: PathBuf,
    head: String,
}

impl HostRepo {
    fn new(name: &str, format: &str) -> Self {
        Self::with_link(name, format, true)
    }

    /// The fake guest stores no links: the driver tests use a repository
    /// without one.
    fn with_link(name: &str, format: &str, with_link: bool) -> Self {
        let dir = Temp::new(name);
        let repo = dir.join("repo");
        let markers = dir.join("markers");
        let scratch = dir.join("scratch");
        for d in [&repo, &markers, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        git(
            &repo,
            &[
                "init",
                "-q",
                &format!("--object-format={format}"),
                "-b",
                "main",
            ],
        );
        write(&repo.join("a.txt"), b"hello\n");
        write(&repo.join("bin/run.sh"), b"#!/bin/sh\necho hi\n");
        write(&repo.join(".gitignore"), b"secrets/\n");
        write(&repo.join(".gitattributes"), b"* filter=evil\n");
        write(
            &repo.join("big.bin"),
            b"version https://git-lfs.github.com/spec/v1\noid sha256:4d7a\nsize 12345\n",
        );
        git(
            &repo,
            &[
                "add",
                "a.txt",
                "bin/run.sh",
                ".gitignore",
                ".gitattributes",
                "big.bin",
            ],
        );
        git(&repo, &["update-index", "--chmod=+x", "bin/run.sh"]);
        if with_link {
            let link = hash_blob(&repo, b"a.txt");
            git(
                &repo,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("120000,{link},link"),
                ],
            );
        }
        let fake_commit = "1".repeat(if format == "sha256" { 64 } else { 40 });
        git(
            &repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{fake_commit},sub"),
            ],
        );
        git(&repo, &["commit", "-q", "-m", "base"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        // Untracked and ignored files the clone must never see.
        write(&repo.join(".env"), b"TOKEN=secret\n");
        write(&repo.join("secrets/key"), b"private\n");
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://user:token@example.com/x.git",
            ],
        );
        let host = Self {
            dir,
            repo,
            markers,
            scratch,
            head,
        };
        host.arm();
        host
    }

    /// Hooks, fsmonitor and filters that would leave a marker if run.
    fn arm(&self) {
        let marker = |name: &str| format!("touch {}/{name}", self.markers.display());
        for hook in HOOKS {
            let path = self.repo.join(".git/hooks").join(hook);
            write(&path, format!("#!/bin/sh\n{}\n", marker(hook)).as_bytes());
            executable(&path);
        }
        let monitor = self.dir.join("fsmonitor.sh");
        write(
            &monitor,
            format!("#!/bin/sh\n{}\n", marker("fsmonitor")).as_bytes(),
        );
        executable(&monitor);
        let set = |key: &str, value: &str| git(&self.repo, &["config", key, value]);
        set("core.fsmonitor", monitor.to_str().unwrap());
        for filter in ["evil", "evil2"] {
            set(
                &format!("filter.{filter}.clean"),
                &format!("sh -c '{}-clean; cat'", marker(filter)),
            );
            set(
                &format!("filter.{filter}.smudge"),
                &format!("sh -c '{}-smudge; cat'", marker(filter)),
            );
            set(
                &format!("filter.{filter}.process"),
                &format!("sh -c '{}-process'", marker(filter)),
            );
            set(&format!("filter.{filter}.required"), "true");
        }
    }

    fn markers(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.markers)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn git() -> HardenedGit {
        HardenedGit::locate().expect("git on PATH")
    }

    fn source(&self) -> GitRepoSource {
        GitRepoSource::new(Self::git(), &self.repo).unwrap()
    }

    fn applier(&self) -> GitPatchApplier {
        GitPatchApplier::new(Self::git(), &self.repo, &self.scratch).unwrap()
    }

    fn format(&self) -> ObjectFormat {
        ObjectFormat::parse(&git(&self.repo, &["rev-parse", "--show-object-format"])).unwrap()
    }

    fn id(&self, text: &str) -> ObjectId {
        ObjectId::parse(self.format(), text).unwrap()
    }

    /// Everything a refused or failed apply must leave alone.
    fn state(&self, with_objects: bool) -> String {
        let mut out = String::new();
        out += &git(
            &self.repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        out += &git(&self.repo, &["rev-parse", "HEAD"]);
        out += &String::from_utf8_lossy(&std::fs::read(self.repo.join(".git/index")).unwrap());
        out += &std::fs::read_to_string(self.repo.join(".git/config")).unwrap();
        for file in ["a.txt", "bin/run.sh", ".env", "secrets/key"] {
            out += &std::fs::read_to_string(self.repo.join(file)).unwrap();
        }
        let mut hooks: Vec<String> = std::fs::read_dir(self.repo.join(".git/hooks"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        hooks.sort();
        out += &hooks.join(",");
        if with_objects {
            out += &git(&self.repo, &["count-objects", "-v"]);
        }
        out
    }

    /// A guest-like clone: the base without the gitlink, committed, then
    /// `change` applied, then the patch exactly as the guest's export step
    /// writes it. Answers (patch, new tree).
    fn guest_patch(&self, change: impl FnOnce(&Path)) -> (Vec<u8>, String) {
        let guest = self.dir.join("guest");
        let _ = std::fs::remove_dir_all(&guest);
        git(
            &self.dir.0,
            &[
                "clone",
                "-q",
                "--no-hardlinks",
                "--no-checkout",
                self.repo.to_str().unwrap(),
                "guest",
            ],
        );
        git(
            &guest,
            &["-c", "filter.evil.required=false", "checkout", "-q", "main"],
        );
        git(&guest, &["rm", "-q", "--cached", "sub"]);
        git(&guest, &["commit", "-q", "-m", "guest base"]);
        let base = git(&guest, &["rev-parse", "HEAD^{tree}"]);
        change(&guest);
        let g = [
            "-c",
            "core.quotePath=true",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "diff.relative=false",
        ];
        let mut args: Vec<&str> = g.to_vec();
        args.extend(["add", "-A"]);
        git(&guest, &args);
        let mut args: Vec<&str> = g.to_vec();
        args.push("write-tree");
        let tree = git(&guest, &args);
        let mut args: Vec<&str> = g.to_vec();
        args.extend([
            "diff",
            "--binary",
            "--full-index",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &base,
            &tree,
        ]);
        let patch = git_with(&guest, &args, &[], None);
        (patch, tree)
    }
}

fn session(name: &str) -> SessionName {
    SessionName::parse(name).unwrap()
}

fn request<'a>(
    op: &'a str,
    base: &'a ObjectId,
    patch: &'a [u8],
    tree: &'a ObjectId,
) -> ApplyRequest<'a> {
    ApplyRequest {
        operation_id: op,
        host_base_commit: base,
        patch,
        new_tree: tree,
        time_secs: 1_700_000_100,
    }
}

// ---- the clean clone source ---------------------------------------------

#[tokio::test]
async fn the_source_lists_tracked_files_only_and_runs_nothing_the_repo_names() {
    let host = HostRepo::new("source", "sha1");
    let listing = host.source().list(&RepoBase::Head).await.unwrap();
    assert_eq!(listing.format, ObjectFormat::Sha1);
    assert_eq!(listing.commit.as_str(), host.head);
    assert_eq!(
        listing.tree.as_str(),
        git(&host.repo, &["rev-parse", "HEAD^{tree}"])
    );
    let paths: Vec<(&str, TreeMode)> = listing
        .entries
        .iter()
        .map(|e| (e.entry.path.as_str(), e.entry.mode))
        .collect();
    assert_eq!(
        paths,
        [
            (".gitattributes", TreeMode::Regular),
            (".gitignore", TreeMode::Regular),
            ("a.txt", TreeMode::Regular),
            ("big.bin", TreeMode::Regular),
            ("bin/run.sh", TreeMode::Executable),
            ("link", TreeMode::Symlink),
            ("sub", TreeMode::Gitlink),
        ]
    );
    // The blobs are the stored bytes: the LFS pointer as it is, the link's
    // target, no filter output.
    let ids: Vec<ObjectId> = listing
        .entries
        .iter()
        .filter(|e| e.entry.mode != TreeMode::Gitlink)
        .map(|e| e.entry.oid.clone())
        .collect();
    let blobs = host.source().blobs(listing.format, &ids).await.unwrap();
    assert_eq!(blobs[2], b"hello\n");
    assert!(blobs[3].starts_with(b"version https://git-lfs.github.com/spec/v1\n"));
    assert_eq!(blobs[5], b"a.txt");
    // The Rust tree id of the listing without its gitlink is the tree git
    // writes without it.
    let index = host.dir.join("tmp-index");
    let env = [("GIT_INDEX_FILE", index.to_str().unwrap())];
    git_with(&host.repo, &["read-tree", "HEAD"], &env, None);
    git_with(&host.repo, &["rm", "-q", "--cached", "sub"], &env, None);
    let without_gitlink =
        String::from_utf8(git_with(&host.repo, &["write-tree"], &env, None)).unwrap();
    let entries: Vec<TreeEntry> = listing.entries.iter().map(|e| e.entry.clone()).collect();
    assert_eq!(
        expected_tree_id(listing.format, &entries).unwrap().as_str(),
        without_gitlink.trim()
    );
    assert_eq!(host.markers(), Vec::<String>::new());
}

#[tokio::test]
async fn a_sha256_repository_is_listed_and_hashed_in_its_own_format() {
    let host = HostRepo::new("sha256", "sha256");
    let listing = host.source().list(&RepoBase::Head).await.unwrap();
    assert_eq!(listing.format, ObjectFormat::Sha256);
    assert_eq!(listing.commit.as_str().len(), 64);
    let a = listing
        .entries
        .iter()
        .find(|e| e.entry.path == "a.txt")
        .unwrap();
    let blobs = host
        .source()
        .blobs(listing.format, std::slice::from_ref(&a.entry.oid))
        .await
        .unwrap();
    assert_eq!(blob_id(ObjectFormat::Sha256, &blobs[0]), a.entry.oid);
    assert_eq!(host.markers(), Vec::<String>::new());
}

#[tokio::test]
async fn a_missing_base_is_clone_base_missing() {
    let host = HostRepo::new("missing", "sha1");
    let gone = host.id(&"e".repeat(40));
    let error = host
        .source()
        .list(&RepoBase::Commit(gone))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "clone_base_missing");
    let sha256 = ObjectId::parse(ObjectFormat::Sha256, &"e".repeat(64)).unwrap();
    let error = host
        .source()
        .list(&RepoBase::Commit(sha256))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "clone_base_missing");
}

/// A commit whose tree holds `.GIT/hooks/post-commit`, made with plumbing
/// (a checkout would refuse it).
fn crafted_dot_git_commit(host: &HostRepo) -> String {
    let blob = hash_blob(&host.repo, b"#!/bin/sh\ntouch /tmp/pwned\n");
    let mktree = |text: String| {
        String::from_utf8(git_with(
            &host.repo,
            &["mktree"],
            &[],
            Some(text.as_bytes()),
        ))
        .unwrap()
        .trim()
        .to_owned()
    };
    let hooks = mktree(format!("100755 blob {blob}\tpost-commit\n"));
    let dot_git = mktree(format!("040000 tree {hooks}\thooks\n"));
    let root = mktree(format!("040000 tree {dot_git}\t.GIT\n"));
    git(&host.repo, &["commit-tree", &root, "-m", "crafted"])
}

#[tokio::test]
async fn a_crafted_git_directory_in_the_tree_is_listed_for_refusal() {
    let host = HostRepo::new("crafted", "sha1");
    let commit = crafted_dot_git_commit(&host);
    let listing = host
        .source()
        .list(&RepoBase::Commit(host.id(&commit)))
        .await
        .unwrap();
    assert_eq!(listing.entries.len(), 1);
    let path = &listing.entries[0].entry.path;
    assert_eq!(path, ".GIT/hooks/post-commit");
    assert!(check_repo_path(path).unwrap_err().is_git_dir());
}

// ---- the applier: C-15 --------------------------------------------------

fn hostile(path: &str, mode: &str, content: &[u8]) -> Vec<u8> {
    let id = blob_id(ObjectFormat::Sha1, content);
    let mut patch = format!(
        "diff --git a/{path} b/{path}\nnew file mode {mode}\nindex {zero}..{id}\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n",
        zero = "0".repeat(40),
    )
    .into_bytes();
    let text = String::from_utf8_lossy(content);
    match text.strip_suffix('\n') {
        Some(line) => patch.extend(format!("+{line}\n").bytes()),
        None => patch.extend(format!("+{text}\n\\ No newline at end of file\n").bytes()),
    }
    patch
}

#[tokio::test]
async fn hostile_patches_are_refused_before_git_runs_and_change_nothing() {
    let host = HostRepo::new("hostile", "sha1");
    let base = host.id(&host.head);
    let tree = host.id(&"f".repeat(40));
    let gitlink_commit = format!("Subproject commit {}", "2".repeat(40));
    let gitlink_id = "2".repeat(40);
    let gitlink = format!(
        "diff --git a/vendor/x b/vendor/x\nnew file mode 160000\nindex {}..{gitlink_id}\n--- /dev/null\n+++ b/vendor/x\n@@ -0,0 +1 @@\n+{gitlink_commit}\n",
        "0".repeat(40)
    );
    let cases: Vec<(&str, Vec<u8>, PatchRefusalReason)> = vec![
        (
            "hook",
            hostile(".git/hooks/post-checkout", "100755", b"touch /tmp/pwned\n"),
            PatchRefusalReason::GitDir,
        ),
        (
            "ssh link",
            hostile("keys", "120000", b"/home/user/.ssh"),
            PatchRefusalReason::Symlink,
        ),
        (
            "escape",
            hostile("../outside.txt", "100644", b"x\n"),
            PatchRefusalReason::PathEscape,
        ),
        ("gitlink", gitlink.into_bytes(), PatchRefusalReason::Gitlink),
        (
            "below the base link",
            hostile("link/x", "100644", b"x\n"),
            PatchRefusalReason::Symlink,
        ),
        (
            "below the base gitlink",
            hostile("sub/x", "100644", b"x\n"),
            PatchRefusalReason::Gitlink,
        ),
    ];
    let before = host.state(true);
    for (name, patch, reason) in cases {
        let error = host
            .applier()
            .apply(request("export-1", &base, &patch, &tree))
            .await
            .unwrap_err();
        match error {
            GitFlowError::PatchRefused(refusal) => {
                assert_eq!(refusal.reason, reason, "{name}");
                assert_eq!(refusal.code(), "patch_refused");
            }
            other => panic!("{name}: {other:?}"),
        }
        assert_eq!(host.state(true), before, "{name} changed the repository");
    }
    assert_eq!(host.markers(), Vec::<String>::new());
    assert!(std::fs::read_dir(&host.scratch).unwrap().next().is_none());
}

/// `bytes` as one stored zlib stream (no compression library needed).
fn zlib_stored(bytes: &[u8]) -> Vec<u8> {
    let len = u16::try_from(bytes.len()).unwrap();
    let mut out = vec![0x78, 0x01, 0x01];
    out.extend(len.to_le_bytes());
    out.extend((!len).to_le_bytes());
    out.extend(bytes);
    let (mut a, mut b) = (1u32, 0u32);
    for byte in bytes {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    out.extend(((b << 16) | a).to_be_bytes());
    out
}

/// git's base85 data lines (`encode_85`, 52 bytes a line).
fn base85_lines(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 85] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
    let mut out = String::new();
    for chunk in bytes.chunks(52) {
        let len = u8::try_from(chunk.len()).unwrap();
        out.push(char::from(if len <= 26 {
            b'A' + len - 1
        } else {
            b'a' + len - 27
        }));
        for group in chunk.chunks(4) {
            let mut word = [0u8; 4];
            word[..group.len()].copy_from_slice(group);
            let mut acc = u32::from_be_bytes(word);
            let mut digits = [0u8; 5];
            for digit in digits.iter_mut().rev() {
                *digit = DIGITS[(acc % 85) as usize];
                acc /= 85;
            }
            out.push_str(std::str::from_utf8(&digits).unwrap());
        }
        out.push('\n');
    }
    out
}

fn delta_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// A binary modify of `path` whose delta copies the whole 64 KiB base blob
/// `copies` times (`0x80`: offset 0, size 0x10000).
fn copy_delta_patch(path: &str, old: &str, new: &str, copies: u64) -> Vec<u8> {
    let mut delta = Vec::new();
    delta_varint(0x10000, &mut delta);
    delta_varint(copies * 0x10000, &mut delta);
    delta.extend(std::iter::repeat_n(
        0x80u8,
        usize::try_from(copies).unwrap(),
    ));
    format!(
        "diff --git a/{path} b/{path}\nindex {old}..{new} 100644\nGIT binary patch\ndelta {}\n{}\n",
        delta.len(),
        base85_lines(&zlib_stored(&delta))
    )
    .into_bytes()
}

#[tokio::test]
async fn a_binary_delta_whose_header_states_a_huge_result_is_refused_before_git_runs() {
    let host = HostRepo::new("delta-bomb", "sha1");
    // A 64 KiB binary file in the host base.
    let blob: Vec<u8> = (0..0x10000u32)
        .map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    write(&host.repo.join("blob.bin"), &blob);
    git(&host.repo, &["add", "blob.bin"]);
    git(&host.repo, &["commit", "-q", "-m", "blob"]);
    let head = git(&host.repo, &["rev-parse", "HEAD"]);
    let old = git(&host.repo, &["rev-parse", "HEAD:blob.bin"]);
    let base = host.id(&head);
    let tree = host.id(&"f".repeat(40));

    // Control: the same construction with two copies is a patch git
    // applies (the guest tree is wrong on purpose, so nothing commits).
    let doubled = [blob.as_slice(), blob.as_slice()].concat();
    let doubled_id = String::from_utf8(git_with(
        &host.repo,
        &["hash-object", "--stdin"],
        &[],
        Some(&doubled),
    ))
    .unwrap();
    let control = copy_delta_patch("blob.bin", &old, doubled_id.trim(), 2);
    let error = host
        .applier()
        .apply(request("export-1", &base, &control, &tree))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "patch_tree_mismatch", "{error:?}");

    // 8,208 copies: 513 MiB from 64 KiB. Refused by the validator, so
    // host git never allocates or writes the result.
    let before = host.state(true);
    let bomb = copy_delta_patch("blob.bin", &old, &"e".repeat(40), 8208);
    let error = host
        .applier()
        .apply(request("export-2", &base, &bomb, &tree))
        .await
        .unwrap_err();
    match error {
        GitFlowError::PatchRefused(refusal) => {
            assert_eq!(refusal.reason, PatchRefusalReason::TooLarge);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(host.state(true), before, "the bomb changed the repository");
    assert_eq!(host.markers(), Vec::<String>::new());
    assert!(std::fs::read_dir(&host.scratch).unwrap().next().is_none());
}

#[tokio::test]
async fn a_gitattributes_filter_driver_in_a_patch_runs_no_filter_and_no_hook() {
    let host = HostRepo::new("attributes", "sha1");
    let (patch, tree) = host.guest_patch(|guest| {
        write(&guest.join(".gitattributes"), b"* filter=evil2\n");
        write(&guest.join("a.txt"), b"hello\nfrom the guest\n");
        write(&guest.join("new/file.txt"), b"new\n");
    });
    let base = host.id(&host.head);
    let tree = host.id(&tree);
    let applied = host
        .applier()
        .apply(request("export-1", &base, &patch, &tree))
        .await
        .unwrap();
    let files: Vec<&str> = applied
        .validated
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(files, [".gitattributes", "a.txt", "new/file.txt"]);
    // The commit holds the patch's bytes, unfiltered, and keeps the
    // host's gitlink.
    let commit = applied.commit.as_str();
    assert_eq!(
        git(&host.repo, &["rev-parse", &format!("{commit}^")]),
        host.head
    );
    assert_eq!(
        git(
            &host.repo,
            &["cat-file", "blob", &format!("{commit}:a.txt")]
        ),
        "hello\nfrom the guest"
    );
    assert!(git(&host.repo, &["ls-tree", commit, "sub"]).starts_with("160000 commit "));
    assert_eq!(
        git(&host.repo, &["log", "-1", "--format=%an <%ae>", commit]),
        "agentkit <sandbox@agentkit.invalid>"
    );
    // Nothing points at it until a branch is made; the branch refuses to
    // move once it exists.
    let s = session("s-1");
    let branch = host
        .applier()
        .create_branch(&s, 1, &applied.commit)
        .await
        .unwrap();
    assert_eq!(branch, "refs/heads/agentkit/s-1/1");
    assert_eq!(git(&host.repo, &["rev-parse", &branch]), commit);
    host.applier()
        .create_branch(&s, 1, &applied.commit)
        .await
        .unwrap();
    let other = host.id(&host.head);
    let error = host
        .applier()
        .create_branch(&s, 1, &other)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "git_failed");
    // The owner's checkout, index and HEAD did not move.
    assert_eq!(git(&host.repo, &["rev-parse", "HEAD"]), host.head);
    assert_eq!(std::fs::read(host.repo.join("a.txt")).unwrap(), b"hello\n");
    assert_eq!(host.markers(), Vec::<String>::new());
    assert!(std::fs::read_dir(&host.scratch).unwrap().next().is_none());
}

#[tokio::test]
async fn a_patch_whose_result_is_not_the_guest_tree_makes_no_ref() {
    let host = HostRepo::new("mismatch", "sha1");
    let (patch, _) = host.guest_patch(|guest| write(&guest.join("a.txt"), b"changed\n"));
    let base = host.id(&host.head);
    let claimed = host.id(&"f".repeat(40));
    let before = host.state(false);
    let error = host
        .applier()
        .apply(request("export-1", &base, &patch, &claimed))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "patch_tree_mismatch", "{error:?}");
    // Refs, HEAD, the index, config, hooks and the checkout are unchanged.
    // Objects `apply --cached` wrote stay as unreachable objects.
    assert_eq!(host.state(false), before);
    assert_eq!(host.markers(), Vec::<String>::new());
}

#[tokio::test]
async fn a_patch_that_does_not_apply_on_the_host_base_fails_without_a_ref() {
    let host = HostRepo::new("stale", "sha1");
    let (patch, tree) = host.guest_patch(|guest| write(&guest.join("a.txt"), b"changed\n"));
    // The host base the proposal names has another a.txt.
    write(&host.repo.join("a.txt"), b"moved on\n");
    let index = host.dir.join("idx");
    let env = [("GIT_INDEX_FILE", index.to_str().unwrap())];
    git_with(&host.repo, &["read-tree", "HEAD"], &env, None);
    let blob = hash_blob(&host.repo, b"moved on\n");
    git_with(
        &host.repo,
        &[
            "update-index",
            "--cacheinfo",
            &format!("100644,{blob},a.txt"),
        ],
        &env,
        None,
    );
    let moved_tree = String::from_utf8(git_with(&host.repo, &["write-tree"], &env, None)).unwrap();
    let moved = git(
        &host.repo,
        &[
            "commit-tree",
            moved_tree.trim(),
            "-p",
            &host.head,
            "-m",
            "moved",
        ],
    );
    write(&host.repo.join("a.txt"), b"hello\n");
    let before = host.state(false);
    let error = host
        .applier()
        .apply(request(
            "export-1",
            &host.id(&moved),
            &patch,
            &host.id(&tree),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "git_failed", "{error:?}");
    assert_eq!(host.state(false), before);
}

#[tokio::test]
async fn the_base_pin_keeps_an_accepted_commit_alive_until_the_session_ends() {
    let host = HostRepo::new("pin", "sha1");
    let s = session("s-2");
    let applier = host.applier();
    let head = host.id(&host.head);
    applier.pin_base(&s, &head).await.unwrap();
    applier.pin_base(&s, &head).await.unwrap();
    let (patch, tree) = host.guest_patch(|guest| write(&guest.join("a.txt"), b"one\n"));
    let applied = applier
        .apply(request("export-1", &head, &patch, &host.id(&tree)))
        .await
        .unwrap();
    applier
        .advance_base(&s, &head, &applied.commit)
        .await
        .unwrap();
    // A pin that moved elsewhere is not moved again.
    assert_eq!(
        applier
            .advance_base(&s, &head, &head)
            .await
            .unwrap_err()
            .code(),
        "git_failed"
    );
    assert_eq!(
        applier.pinned_base(&s).await.unwrap(),
        Some(applied.commit.clone())
    );
    git(&host.repo, &["gc", "-q", "--prune=now"]);
    assert_eq!(
        git(&host.repo, &["cat-file", "-t", applied.commit.as_str()]),
        "commit"
    );
    applier.end_session(&s).await.unwrap();
    applier.end_session(&s).await.unwrap();
    assert_eq!(applier.pinned_base(&s).await.unwrap(), None);
    git(&host.repo, &["reflog", "expire", "--expire=now", "--all"]);
    git(&host.repo, &["gc", "-q", "--prune=now"]);
    let error = applier
        .apply(request(
            "export-2",
            &applied.commit,
            &patch,
            &host.id(&tree),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "clone_base_missing", "{error:?}");
    assert_eq!(host.markers(), Vec::<String>::new());
}

#[tokio::test]
async fn every_host_git_call_runs_in_the_owners_repository_with_a_cleared_environment() {
    let host = HostRepo::new("wrapper", "sha1");
    let real = HostRepo::git();
    let log = host.dir.join("calls.log");
    let wrapper = host.dir.join("git-wrapper");
    write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$PWD\" \"$GIT_CONFIG_GLOBAL\" \"${{HOME-unset}}\" \"${{GIT_DIR-unset}}\" >> {}\nexec {} \"$@\"\n",
            log.display(),
            real.path().display()
        )
        .as_bytes(),
    );
    executable(&wrapper);
    let git = HardenedGit::new(&wrapper).unwrap();
    let source = GitRepoSource::new(git.clone(), &host.repo).unwrap();
    let applier = GitPatchApplier::new(git, &host.repo, &host.scratch).unwrap();
    let listing = source.list(&RepoBase::Head).await.unwrap();
    let ids = [listing.entries[0].entry.oid.clone()];
    source.blobs(listing.format, &ids).await.unwrap();
    let (patch, tree) = host.guest_patch(|guest| write(&guest.join("a.txt"), b"two\n"));
    let s = session("s-3");
    applier.pin_base(&s, &listing.commit).await.unwrap();
    let applied = applier
        .apply(request(
            "export-1",
            &listing.commit,
            &patch,
            &host.id(&tree),
        ))
        .await
        .unwrap();
    applier.create_branch(&s, 1, &applied.commit).await.unwrap();
    applier.end_session(&s).await.unwrap();
    let calls = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert!(lines.len() >= 10, "{calls}");
    let expected = format!("{}|/dev/null|unset|unset", host.repo.display());
    for line in lines {
        assert_eq!(line, expected);
    }
    assert_eq!(host.markers(), Vec::<String>::new());
}

#[tokio::test]
async fn a_git_call_past_its_deadline_is_killed() {
    let host = HostRepo::new("timeout", "sha1");
    let sleep = ["/bin/sleep", "/usr/bin/sleep"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .expect("sleep");
    let pid_file = host.dir.join("pid");
    let wrapper = host.dir.join("slow-git");
    write(
        &wrapper,
        format!(
            "#!/bin/sh\necho $$ > {}\nexec {sleep} 30\n",
            pid_file.display()
        )
        .as_bytes(),
    );
    executable(&wrapper);
    let git = HardenedGit::new(&wrapper)
        .unwrap()
        .with_timeout(std::time::Duration::from_millis(500));
    let source = GitRepoSource::new(git, &host.repo).unwrap();
    let started = std::time::Instant::now();
    let error = source.list(&RepoBase::Head).await.unwrap_err();
    assert_eq!(error.code(), "git_timeout");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    if !Path::new("/proc").exists() {
        return;
    }
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let stat = format!("/proc/{}/stat", pid.trim());
    for _ in 0..50 {
        match std::fs::read_to_string(&stat) {
            Err(_) => return,
            Ok(text) if text.split(' ').nth(2) == Some("Z") => return,
            Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    }
    panic!("the git child {pid} is still running");
}

#[test]
fn a_relative_git_or_repository_path_is_refused() {
    assert!(HardenedGit::new("git").is_err());
    let git = HardenedGit::locate().unwrap();
    assert!(git.path().is_absolute());
    assert!(GitRepoSource::new(git.clone(), "repo").is_err());
    assert!(GitPatchApplier::new(git, "/repo", "scratch").is_err());
}

// ---- the driver over the fake guest -------------------------------------

#[derive(Default)]
struct Proposals(Mutex<Vec<PatchProposal>>);

#[async_trait]
impl SandboxPatchSink for Proposals {
    async fn propose(&self, proposal: PatchProposal) -> Result<PatchReceipt, PatchSinkError> {
        let mut all = self.0.lock().unwrap();
        all.push(proposal);
        Ok(PatchReceipt {
            proposal_id: format!("p{}", all.len()),
        })
    }
}

fn code_binding() -> (Binding, AgentId) {
    (
        Binding {
            key: WorkspaceKey::new("agent:coder"),
            kind: WorkspaceKind::AgentHome,
            owner_scope: "owner:1".into(),
            folder: Some(support::rel("code/s1")),
        },
        AgentId::new("coder"),
    )
}

fn op(id: &str, agent: &AgentId) -> OpContext {
    OpContext::new(
        OperationId::new(id),
        Sha256::of(id.as_bytes()),
        "run-1",
        agent.clone(),
    )
}

fn clone_command(op_segment: &str) -> String {
    format!(
        "git init -q --object-format=sha1 && \
         git -c core.autocrlf=false -c core.hooksPath=/dev/null add -A -f && \
         git -c user.name=agentkit -c user.email=sandbox@agentkit.invalid \
         -c core.hooksPath=/dev/null -c commit.gpgSign=false \
         commit -q --no-verify --allow-empty -m base && \
         mkdir -p /workspace/.sandbox/clone && \
         git rev-parse HEAD 'HEAD^{{tree}}' > /workspace/.sandbox/clone/{op_segment}.ids"
    )
}

const GUEST_GIT: &str = "git -c core.hooksPath=/dev/null -c core.quotePath=true \
     -c diff.noprefix=false -c diff.mnemonicPrefix=false -c diff.relative=false";

fn export_command(segment: &str, base: &str) -> String {
    format!(
        "G=\"{GUEST_GIT}\"; \
         $G cat-file -e {base}^{{tree}} 2>/dev/null || exit 97; \
         mkdir -p /workspace/.sandbox/export && $G add -A && t=$($G write-tree) && \
         printf '%s\\n' \"$t\" > /workspace/.sandbox/export/{segment}.tree && \
         $G diff --binary --full-index --no-renames --no-ext-diff --no-textconv \
         --no-color --src-prefix=a/ --dst-prefix=b/ {base} \"$t\" > /workspace/.sandbox/export/{segment}.patch"
    )
}

fn pin_command(segment: &str, tree: &str, parent: &str) -> String {
    format!(
        "c=$({GUEST_GIT} -c user.name=agentkit -c user.email=sandbox@agentkit.invalid \
         commit-tree {tree} -p {parent} -m export) && \
         {GUEST_GIT} update-ref refs/agentkit/exports/{segment} \"$c\""
    )
}

fn flow(world: &support::World, host: &HostRepo) -> GitFlow {
    GitFlow::new(
        world.service.clone(),
        Arc::new(host.source()),
        host.applier(),
        &host.scratch,
    )
    .unwrap()
}

#[derive(Default)]
struct OneUseApprovals(Mutex<Vec<PatchAcceptanceScope>>);

#[async_trait]
impl SandboxPatchAcceptance for OneUseApprovals {
    async fn consume(&self, scope: &PatchAcceptanceScope) -> bool {
        let mut grants = self.0.lock().unwrap();
        let Some(at) = grants.iter().position(|grant| grant == scope) else {
            return false;
        };
        grants.remove(at);
        true
    }
}

fn flow_with_approvals(
    world: &support::World,
    host: &HostRepo,
    approvals: Arc<OneUseApprovals>,
) -> GitFlow {
    GitFlow::new_with_acceptance(
        world.service.clone(),
        Arc::new(host.source()),
        host.applier(),
        &host.scratch,
        approvals,
    )
    .unwrap()
}

/// The tree a guest commit of the base holds: the base without gitlinks.
fn guest_base_tree(host: &HostRepo) -> String {
    let index = host.dir.join("guest-index");
    let env = [("GIT_INDEX_FILE", index.to_str().unwrap())];
    git_with(&host.repo, &["read-tree", "HEAD"], &env, None);
    git_with(&host.repo, &["rm", "-q", "--cached", "sub"], &env, None);
    String::from_utf8(git_with(&host.repo, &["write-tree"], &env, None))
        .unwrap()
        .trim()
        .to_owned()
}

#[tokio::test]
async fn a_clean_clone_goes_in_is_exported_and_accepted_as_a_branch() {
    let host = HostRepo::with_link("driver", "sha1", false);
    let world = support::World::new(None);
    let (binding, agent) = code_binding();
    let approvals = Arc::new(OneUseApprovals::default());
    let flow = flow_with_approvals(&world, &host, approvals.clone());
    let s = session("s-9");
    let guest_commit = "c".repeat(40);
    let base_tree = guest_base_tree(&host);
    world.fake.script(
        &clone_command("clone-1-commit"),
        Program::exit(0).append(
            ".sandbox/clone/clone-1-commit.ids",
            format!("{guest_commit}\n{base_tree}\n"),
        ),
    );
    let (unpack, commit) = (op("clone-1-unpack", &agent), op("clone-1-commit", &agent));
    let report = flow
        .clone_in(CloneIn {
            binding: &binding,
            session: &s,
            base: &RepoBase::Head,
            unpack: &unpack,
            commit: &commit,
        })
        .await
        .unwrap();
    assert!(report.recorded);
    assert_eq!(report.left_out, ["sub"]);
    // The untracked `.env` is neither copied nor named.
    assert_eq!(report.tracked_secrets, Vec::<String>::new());
    assert_eq!(report.record.base_commit.as_str(), host.head);
    assert_eq!(report.record.export_base_tree.as_str(), base_tree);
    assert_eq!(report.record.guest_base_commit.as_str(), guest_commit);
    assert_eq!(
        git(
            &host.repo,
            &["rev-parse", "refs/agentkit/sessions/s-9/base"]
        ),
        host.head
    );
    // The guest holds the tracked files only.
    let root = Binding {
        folder: None,
        ..binding.clone()
    };
    let read = |path: &str| {
        let service = world.service.clone();
        let (root, agent) = (root.clone(), agent.clone());
        let path = support::rel(path);
        async move {
            service
                .read_for_export(&root, &agent, &FileRef::workspace(path))
                .await
        }
    };
    assert_eq!(read("code/s1/a.txt").await.unwrap().bytes, b"hello\n");
    assert_eq!(
        read("code/s1/bin/run.sh").await.unwrap().bytes,
        b"#!/bin/sh\necho hi\n"
    );
    for absent in [
        "code/s1/.env",
        "code/s1/secrets/key",
        "code/s1/.git/config",
        "code/s1/sub",
    ] {
        assert!(read(absent).await.is_err(), "{absent} entered the guest");
    }
    // A redelivered copy-in answers the same clone.
    let again = flow
        .clone_in(CloneIn {
            binding: &binding,
            session: &s,
            base: &RepoBase::Head,
            unpack: &unpack,
            commit: &commit,
        })
        .await
        .unwrap();
    assert!(!again.recorded);
    assert_eq!(again.record, report.record);

    // The turn changed a.txt; the guest's export step leaves the patch.
    let (patch, new_tree) =
        host.guest_patch(|guest| write(&guest.join("a.txt"), b"hello\nagain\n"));
    world.fake.script(
        &export_command("export-1", &base_tree),
        Program::exit(0)
            .append(".sandbox/export/export-1.tree", format!("{new_tree}\n"))
            .append(".sandbox/export/export-1.patch", &patch),
    );
    world.fake.script(
        &pin_command("export-1", &new_tree, &guest_commit),
        Program::exit(0),
    );
    let sink = Proposals::default();
    let (produce, pin) = (op("export-1", &agent), op("export-1-pin", &agent));
    let outcome = flow
        .export(
            ExportIn {
                binding: &binding,
                session: &s,
                produce: &produce,
                pin: &pin,
            },
            &sink,
        )
        .await
        .unwrap();
    let ExportOutcome::Proposed { proposal, receipt } = outcome else {
        panic!("no proposal");
    };
    assert_eq!(receipt.proposal_id, "p1");
    assert_eq!(proposal.patch, patch);
    assert_eq!(proposal.sha256, Sha256::of(&patch));
    assert_eq!(proposal.new_tree.as_str(), new_tree);
    assert_eq!(proposal.export_base_tree.as_str(), base_tree);
    assert_eq!(proposal.files.len(), 1);
    assert_eq!(sink.0.lock().unwrap().len(), 1);

    let missing = flow
        .accept_branch(&binding, "owner-run", &proposal, 1, 1_700_000_200)
        .await
        .unwrap_err();
    assert_eq!(missing.code(), "patch_approval_required");
    let mut changed = proposal.clone();
    changed.files.clear();
    let mismatch = flow
        .accept_branch(&binding, "owner-run", &changed, 1, 1_700_000_200)
        .await
        .unwrap_err();
    assert_eq!(mismatch.code(), "patch_tree_mismatch");
    approvals.0.lock().unwrap().push(PatchAcceptanceScope {
        session: proposal.session.as_str().to_owned(),
        agent_id: proposal.agent_id.clone(),
        host_base_commit: proposal.host_base_commit.as_str().to_owned(),
        sha256: proposal.sha256.clone(),
        files: proposal
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect(),
    });

    // The owner accepts it as a branch; a concurrent second accept of the
    // same proposal makes no branch.
    let (first, second) = tokio::join!(
        flow.accept_branch(&binding, "owner-run", &proposal, 1, 1_700_000_200),
        flow.accept_branch(&binding, "owner-run", &proposal, 2, 1_700_000_250),
    );
    let accepted = first.unwrap();
    assert_eq!(second.unwrap_err().code(), "patch_tree_mismatch");
    assert_eq!(
        git(
            &host.repo,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads/agentkit/"
            ]
        ),
        "refs/heads/agentkit/s-9/1"
    );
    assert_eq!(accepted.branch, "refs/heads/agentkit/s-9/1");
    assert_eq!(
        git(
            &host.repo,
            &["cat-file", "blob", "refs/heads/agentkit/s-9/1:a.txt"]
        ),
        "hello\nagain"
    );
    assert_eq!(
        git(
            &host.repo,
            &["rev-parse", "refs/agentkit/sessions/s-9/base"]
        ),
        accepted.commit.as_str()
    );
    assert_eq!(accepted.record.export_base_tree.as_str(), new_tree);
    assert_eq!(accepted.record.host_base_commit, accepted.commit);
    // The same proposal cannot be accepted twice: the base moved.
    let error = flow
        .accept_branch(&binding, "owner-run", &proposal, 2, 1_700_000_300)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "patch_tree_mismatch");

    // A turn that changed nothing proposes nothing.
    world.fake.script(
        &export_command("export-2", &new_tree),
        Program::exit(0).append(".sandbox/export/export-2.tree", format!("{new_tree}\n")),
    );
    let (produce, pin) = (op("export-2", &agent), op("export-2-pin", &agent));
    let outcome = flow
        .export(
            ExportIn {
                binding: &binding,
                session: &s,
                produce: &produce,
                pin: &pin,
            },
            &sink,
        )
        .await
        .unwrap();
    assert_eq!(outcome, ExportOutcome::NoChanges);
    assert_eq!(git(&host.repo, &["rev-parse", "HEAD"]), host.head);
    assert_eq!(host.markers(), Vec::<String>::new());
}

#[tokio::test]
async fn a_guest_tree_other_than_the_listing_is_clone_tree_mismatch() {
    let host = HostRepo::with_link("guest-mismatch", "sha1", false);
    let world = support::World::new(None);
    let (binding, agent) = code_binding();
    let flow = flow(&world, &host);
    world.fake.script(
        &clone_command("clone-1-commit"),
        Program::exit(0).append(
            ".sandbox/clone/clone-1-commit.ids",
            format!("{}\n{}\n", "c".repeat(40), "d".repeat(40)),
        ),
    );
    let error = flow
        .clone_in(CloneIn {
            binding: &binding,
            session: &session("s-1"),
            base: &RepoBase::Head,
            unpack: &op("clone-1-unpack", &agent),
            commit: &op("clone-1-commit", &agent),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "clone_tree_mismatch", "{error:?}");
    assert_eq!(
        world.service.clone_record(&binding, &agent).await.unwrap(),
        None
    );
    assert!(git(&host.repo, &["for-each-ref", "refs/agentkit"]).is_empty());
}

#[tokio::test]
async fn a_crafted_git_directory_is_refused_before_anything_enters_the_guest() {
    let host = HostRepo::with_link("driver-crafted", "sha1", false);
    let world = support::World::new(None);
    let (binding, agent) = code_binding();
    let flow = flow(&world, &host);
    let commit = crafted_dot_git_commit(&host);
    let error = flow
        .clone_in(CloneIn {
            binding: &binding,
            session: &session("s-1"),
            base: &RepoBase::Commit(host.id(&commit)),
            unpack: &op("clone-1-unpack", &agent),
            commit: &op("clone-1-commit", &agent),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "clone_refused", "{error:?}");
    assert!(world.service.lookup(&binding).await.unwrap().is_none());
}

#[tokio::test]
async fn a_link_leaving_the_clone_is_refused_at_copy_in() {
    let host = HostRepo::with_link("driver-link", "sha1", false);
    let target = hash_blob(&host.repo, b"/home/user/.ssh");
    git(
        &host.repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{target},ssh"),
        ],
    );
    git(&host.repo, &["commit", "-q", "-m", "link"]);
    let world = support::World::new(None);
    let (binding, agent) = code_binding();
    let error = flow(&world, &host)
        .clone_in(CloneIn {
            binding: &binding,
            session: &session("s-1"),
            base: &RepoBase::Head,
            unpack: &op("clone-1-unpack", &agent),
            commit: &op("clone-1-commit", &agent),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "clone_refused", "{error:?}");
    assert!(std::fs::read_dir(&host.scratch).unwrap().next().is_none());
}
