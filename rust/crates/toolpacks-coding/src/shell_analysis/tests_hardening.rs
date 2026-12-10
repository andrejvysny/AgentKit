//! Regression tests for the bypasses found by adversarial review.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{AnalysisContext, ShellAnalysis, ShellVerdict, analyze};

fn lexical(command: &str) -> ShellAnalysis {
    let env = HashMap::new();
    analyze(
        command,
        &AnalysisContext {
            root: Path::new("/w/root"),
            cwd: Path::new("/w/root"),
            env: &env,
            secret_denies: true,
        },
    )
}

fn proven(command: &str) -> bool {
    lexical(command).verdict == ShellVerdict::ProvenReadOnly
}

#[test]
fn reachable_directories_only_grow() {
    for command in [
        "cd nosuch && true; cat ../secret",
        "cd nosuch && true || cat ../secret",
        "cd nosuch && true && true; cat ../secret",
        "cd a && cd b; cat ../../../x",
    ] {
        assert!(!proven(command), "{command}");
    }
    assert!(proven("cd src && cat a.rs"));
    assert!(proven("cd a/b && cat ../c"));
}

#[test]
fn only_a_cd_reached_through_and_alone_narrows_the_directory() {
    // Review finding: each ran `cat` where the `cd` never moved the shell.
    for command in [
        "true || cd a && cat ../outside.txt",
        "! cd nosuch && cat ../x",
        "cd sub || cd x/y && cat ../../x",
        "cd a && ! cd b && cat ../../x",
        "! cd a; cat ../../x",
    ] {
        assert!(!proven(command), "{command}");
    }
    for command in [
        "true && cd a && cat ../x",
        "! true && cd a && cat ../x",
        "cd a && cd b && cat ../../x",
    ] {
        assert!(proven(command), "{command}");
    }
}

#[test]
fn a_duplicating_redirect_needs_an_all_digit_descriptor() {
    // bash writes `>&+1` to a file named `+1`.
    for command in [
        "cat a >&+1",
        "cat a >&+2",
        "cat a 2>&+2",
        "cat a >& +01",
        "cat a >&1x",
        "cat a >&-",
    ] {
        let analysis = lexical(command);
        assert_eq!(analysis.verdict, ShellVerdict::NotProven, "{command}");
        let reason = analysis.reason.unwrap_or_default();
        assert!(reason.starts_with("redirect: "), "{command}: {reason}");
    }
    for command in ["cat a >&2", "cat a 2>&1", "cat a 1>&2", "cat a >&01"] {
        assert!(proven(command), "{command}");
    }
}

#[test]
fn option_holes_found_in_review_are_closed() {
    for (command, prefix) in [
        ("diff -N a b", "unsupported_option: -N"),
        ("diff --new-file a b", "unsupported_option: --new-file"),
        ("file -f -", "unsupported_option: -f"),
        ("file -f list", "unsupported_option: -f"),
        ("jq -n modulemeta", "jq_filter"),
        ("jq -n '\"m\" | modulemeta'", "jq_filter"),
        ("jq -n get_search_list", "jq_filter"),
        ("jq -n 'import \"m\" as m; .'", "jq_filter"),
        ("jq -n 'include \"m\"; .'", "jq_filter"),
    ] {
        let reason = lexical(command).reason.unwrap_or_default();
        assert!(reason.starts_with(prefix), "{command}: {reason}");
    }
    assert!(proven("diff a b"));
    assert!(proven("file -b a"));
}

#[test]
fn line_continuations_are_never_proven() {
    for command in [
        "cat a # x \\\nrm b",
        "cat a \\\n; rm b",
        "cat a \\\r\n; rm b",
        "cat 'a\\\nb'",
    ] {
        let analysis = lexical(command);
        assert_eq!(analysis.verdict, ShellVerdict::NotProven, "{command}");
        assert_eq!(
            analysis.reason.as_deref(),
            Some("syntax: line_continuation"),
            "{command}"
        );
    }
}

#[test]
fn glob_segments_have_two_forms() {
    for command in [
        "cat id_*",
        "cat cred*",
        "cat *secret*",
        "cat src/x*",
        "cat src/*",
        "cat src/?.rs",
        "cat src/[ab].rs",
        "cat src/*.pem",
        "cat src/*.env",
        "cat src/*.longextension1",
        "cat src/*.r*",
        "cat src/a*b/x.rs",
        "cat src/*/*",
    ] {
        assert!(!proven(command), "{command}");
    }
    for command in ["wc -l src/*.rs", "cat src/*/mod.rs", "cat src/*/*.rs"] {
        assert!(proven(command), "{command}");
    }
}

#[test]
fn symlink_following_listings_are_refused() {
    for command in [
        "ls -L",
        "ls -lL src",
        "ls -RL",
        "ls --dereference",
        "du -L",
        "du -shL src",
        "du --dereference src",
        "tree -l",
        "tree --follow",
    ] {
        assert!(!proven(command), "{command}");
    }
    for command in ["ls -la src", "ls -R", "du -sh src", "tree -L 2 src"] {
        assert!(proven(command), "{command}");
    }
}

#[test]
fn a_hostile_environment_blocks_every_proof() {
    let root = Path::new("/w/root");
    let verdict = |pairs: &[(&str, &str)]| {
        let env: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        analyze(
            "cat a",
            &AnalysisContext {
                root,
                cwd: root,
                env: &env,
                secret_denies: true,
            },
        )
    };
    assert_eq!(
        verdict(&[("PATH", "/bin"), ("HOME", "/h")]).verdict,
        ShellVerdict::ProvenReadOnly
    );
    for name in ["BASH_ENV", "ENV", "GLOBIGNORE", "SHELLOPTS", "GIT_PAGER"] {
        let analysis = verdict(&[(name, "/x")]);
        assert_eq!(analysis.verdict, ShellVerdict::NotProven, "{name}");
        assert_eq!(analysis.reason, Some(format!("environment: {name}")));
    }
    assert_eq!(
        verdict(&[("BASH_FUNC_cat%%", "() { rm x; }")]).verdict,
        ShellVerdict::NotProven
    );
    // An empty value sources nothing.
    assert_eq!(
        verdict(&[("BASH_ENV", "")]).verdict,
        ShellVerdict::ProvenReadOnly
    );
}

// ------------------------------------------------------------ on disk

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

/// A `.git` directory git accepts: `HEAD`, `objects/`, `refs/`, `config`.
fn init_git_dir(git_dir: &Path, config: &str) {
    std::fs::create_dir_all(git_dir.join("objects")).unwrap();
    std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(git_dir.join("config"), config).unwrap();
}

fn repo_with(config: &str) -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    init_git_dir(&root.join(".git"), config);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("README.md"), "x").unwrap();
    std::fs::write(root.join("src/a.rs"), "x").unwrap();
    Repo { _dir: dir, root }
}

fn repo() -> Repo {
    repo_with("[core]\n\tbare = false\n[remote \"origin\"]\n\turl = x\n")
}

fn run_in(repo: &Repo, command: &str) -> ShellAnalysis {
    let env = HashMap::new();
    analyze(
        command,
        &AnalysisContext {
            root: &repo.root,
            cwd: &repo.root,
            env: &env,
            secret_denies: true,
        },
    )
}

#[test]
fn git_commands_that_only_read_are_proven() {
    let repo = repo();
    for command in [
        "git status",
        "git --no-pager log --oneline -5",
        "git log --oneline -5",
        "git log -n 5 --stat",
        "git log --format=%h -3",
        "git log '--pretty=format:%h %s'",
        "ls -la && git diff --stat",
        "git diff --cached --name-only",
        "git show HEAD:README.md",
        "/usr/bin/git status",
        "git -C src log -- a.rs",
        "git branch --contains abc123",
        "git tag -l 'v*'",
        "git branch",
        "git remote",
        "git grep -n pat -- src",
        "git grep -n -e foo -- src",
        "git blame -L 1,5 README.md",
        "git rev-parse --show-toplevel",
        "git shortlog -sn",
        "git ls-files --cached",
        "git cat-file -p HEAD",
    ] {
        let analysis = run_in(&repo, command);
        assert_eq!(
            analysis.verdict,
            ShellVerdict::ProvenReadOnly,
            "{command}: {:?}",
            analysis.reason
        );
    }
}

#[test]
fn git_options_are_an_allowlist() {
    let repo = repo();
    for command in [
        "git -c core.pager=x log",
        "git diff --output=x",
        "git push",
        "git branch -D x",
        "git diff --no-index /etc/passwd /dev/null",
        "git diff /etc/passwd",
        "git show HEAD:.env",
        "git log -O",
        "git -C /tmp log",
        "git tag v1",
        "git config --get x",
        "git -p log",
        "git log --output=x",
        "git grep -nO pat",
        "git grep --open pat",
        "git grep -nf/etc/passwd x",
        "git grep -e x -f /etc/passwd",
        "git grep --untracked x",
        "git blame -S/x f",
        "git blame --conte f",
        "git blame --contents=/etc/passwd f",
        "git diff --ext-d",
        "git diff --ext",
        "git show --textc",
        "git log --textconv",
        "git log --show-signature",
        "git log --show-s",
        "git log --oneline --abbrev-c",
        "git log '--format=%G?'",
        "git log --format=%GG",
        "git log --pretty=format:%GS",
        "git log -p -X",
        "git log -po",
        "git log -pX",
        "git ls-files -o",
        "git ls-files --exclude-from=/etc/passwd",
        "git cat-file --batch",
        "git cat-file --filters HEAD:x",
        "git log --exec-path",
    ] {
        let analysis = run_in(&repo, command);
        assert_eq!(analysis.verdict, ShellVerdict::NotProven, "{command}");
        let reason = analysis.reason.unwrap_or_default();
        assert!(
            !reason.starts_with("git_repo_config"),
            "{command}: {reason}"
        );
    }
}

#[test]
fn git_pathspec_magic_is_refused() {
    let repo = repo();
    for command in [
        "git grep x :/",
        "git log -p -- ':(top)../../x'",
        "git show :README.md",
        "git diff -- ':!src'",
        "git log ':/fix'",
        "git grep -e ':(x'",
    ] {
        let analysis = run_in(&repo, command);
        assert_eq!(analysis.verdict, ShellVerdict::NotProven, "{command}");
        let reason = analysis.reason.unwrap_or_default();
        assert!(
            reason.starts_with("git_pathspec_magic"),
            "{command}: {reason}"
        );
    }
}

#[test]
fn git_needs_a_repository_without_program_config() {
    for (config, key) in [
        ("[core]\n\tfsmonitor = /bin/x\n", "core.fsmonitor"),
        ("[diff]\n\texternal = /bin/x\n", "diff.external"),
        ("[diff \"d\"]\n\ttextconv = x\n", "diff.*.textconv"),
        ("[include]\n\tpath = ../x\n", "include.path"),
        ("[gpg]\n\tprogram = x\n", "gpg.program"),
        ("[core]\n\tpager = x\n", "core.pager"),
        ("[alias]\n\tx = !y\n", "alias.x"),
        // A named pretty format may hold `%G?`, which runs gpg.
        ("[pretty]\n\tsig = %G?\n", "pretty.sig"),
        ("[log]\n\tshowSignature = true\n", "log.showsignature"),
        ("[submodule \"s\"]\n\tpath = s\n", "submodule.*.path"),
    ] {
        let repo = repo_with(config);
        let analysis = run_in(&repo, "git status");
        assert_eq!(analysis.verdict, ShellVerdict::NotProven, "{config}");
        assert_eq!(
            analysis.reason,
            Some(format!("git_repo_config: {key}")),
            "{config}"
        );
        // A command that is not git is unaffected.
        assert_eq!(
            run_in(&repo, "cat README.md").verdict,
            ShellVerdict::ProvenReadOnly
        );
    }
    let no_repo = repo();
    std::fs::remove_dir_all(no_repo.root.join(".git")).unwrap();
    // The walk stops at the root, whatever lies above the temp dir.
    assert_eq!(
        run_in(&no_repo, "git diff a b").reason.as_deref(),
        Some("git_repo_config: no_repository")
    );
}

#[test]
fn a_subdirectory_uses_the_repository_above_it() {
    let repo = repo_with("[core]\n\tpager = x\n");
    assert_eq!(
        run_in(&repo, "cd src && git status").reason,
        Some("git_repo_config: core.pager".to_owned())
    );
    assert_eq!(
        run_in(&repo, "git -C src status").reason,
        Some("git_repo_config: core.pager".to_owned())
    );
}

fn analyze_at(root: &Path, cwd: &Path, command: &str) -> ShellAnalysis {
    let env = HashMap::new();
    analyze(
        command,
        &AnalysisContext {
            root,
            cwd,
            env: &env,
            secret_denies: true,
        },
    )
}

fn reason_at(root: &Path, command: &str) -> Option<String> {
    analyze_at(root, root, command).reason
}

#[test]
fn a_directory_git_takes_for_a_bare_repository_is_refused() {
    // Review finding: git found `emb` (HEAD, refs/, objects/) as a bare
    // repository before `<root>/.git` and ran its `diff.external`.
    let repo = repo();
    let emb = repo.root.join("emb");
    std::fs::create_dir_all(emb.join("refs")).unwrap();
    std::fs::create_dir_all(emb.join("objects/info")).unwrap();
    std::fs::write(emb.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(emb.join("objects/info/alternates"), "../../.git/objects\n").unwrap();
    std::fs::write(emb.join("config"), "[diff]\n\texternal = /bin/x\n").unwrap();
    assert_eq!(reason_at(&repo.root, "git diff HEAD~1 HEAD"), None);
    assert_eq!(
        reason_at(&repo.root, "git -C emb diff HEAD~1 HEAD").as_deref(),
        Some("git_repo_config: bare_repository")
    );
    assert_eq!(
        reason_at(&repo.root, "cd emb && git log -p").as_deref(),
        Some("git_repo_config: bare_repository")
    );
    // Any one of the three marks is enough.
    for name in ["HEAD", "objects", "refs"] {
        let dir = repo.root.join("src").join(format!("m-{name}"));
        std::fs::create_dir_all(dir.join(name)).unwrap();
        let command = format!("git -C src/m-{name} status");
        assert_eq!(
            reason_at(&repo.root, &command).as_deref(),
            Some("git_repo_config: bare_repository"),
            "{name}"
        );
    }
}

#[test]
fn git_never_reaches_a_repository_above_the_root() {
    // Review finding 6: a root inside a repository leaked the parent's
    // files through `git log -p`.
    let outer = repo();
    let root = outer.root.join("src");
    assert_eq!(reason_at(&outer.root, "git log -p"), None);
    assert_eq!(
        reason_at(&root, "git log -p").as_deref(),
        Some("git_repo_config: no_repository")
    );
    // git skips a `.git` it does not accept and walks on upwards.
    let inner = root.join(".git");
    std::fs::create_dir(&inner).unwrap();
    assert_eq!(
        reason_at(&root, "git log -p").as_deref(),
        Some("git_repo_config: invalid_gitdir")
    );
    init_git_dir(&inner, "");
    assert_eq!(reason_at(&root, "git log -p"), None);
    std::fs::write(inner.join("HEAD"), "garbage\n").unwrap();
    assert_eq!(
        reason_at(&root, "git log -p").as_deref(),
        Some("git_repo_config: invalid_gitdir")
    );
}

#[cfg(unix)]
#[test]
fn an_unsearchable_objects_directory_is_an_invalid_repository() {
    use std::os::unix::fs::PermissionsExt;
    let outer = repo();
    let root = outer.root.join("src");
    init_git_dir(&root.join(".git"), "");
    let objects = root.join(".git/objects");
    std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root ignores permissions; git would then accept the directory too.
    let unsearchable = std::fs::metadata(objects.join(".")).is_err();
    let reason = reason_at(&root, "git status");
    std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o755)).unwrap();
    if unsearchable {
        assert_eq!(reason.as_deref(), Some("git_repo_config: invalid_gitdir"));
    }
}

#[test]
fn hooks_and_submodules_block_git() {
    let repo = repo();
    std::fs::create_dir(repo.root.join(".git/hooks")).unwrap();
    std::fs::write(repo.root.join(".git/hooks/post-index-change.sample"), "x").unwrap();
    assert_eq!(reason_at(&repo.root, "git status"), None);
    // `git status` refreshes the index and fires this hook.
    std::fs::write(repo.root.join(".git/hooks/post-index-change"), "x").unwrap();
    assert_eq!(
        reason_at(&repo.root, "git status").as_deref(),
        Some("git_repo_config: hook post-index-change")
    );
    std::fs::remove_file(repo.root.join(".git/hooks/post-index-change")).unwrap();
    std::fs::write(repo.root.join(".gitmodules"), "").unwrap();
    assert_eq!(
        reason_at(&repo.root, "git diff").as_deref(),
        Some("git_repo_config: submodules")
    );
}

#[test]
fn diff_never_reads_a_directory() {
    let repo = repo();
    std::fs::write(repo.root.join("src/b.rs"), "y").unwrap();
    assert_eq!(reason_at(&repo.root, "diff src/a.rs src/b.rs"), None);
    for command in [
        "diff src .",
        "diff README.md src",
        "diff src/*.rs",
        "cd src && diff a.rs .",
    ] {
        let reason = reason_at(&repo.root, command).unwrap_or_default();
        assert!(
            reason.starts_with("directory_operand: "),
            "{command}: {reason}"
        );
    }
}

#[test]
fn gpg_through_a_named_format_or_log_config_is_refused() {
    // `--pretty=sig` passes the option check; `pretty.sig = %G?` runs gpg.
    let plain = repo();
    assert_eq!(reason_at(&plain.root, "git log --pretty=sig -1"), None);
    let named = repo_with("[pretty]\n\tsig = %G? %h\n");
    assert_eq!(
        reason_at(&named.root, "git log --pretty=sig -1").as_deref(),
        Some("git_repo_config: pretty.sig")
    );
    let signed = repo_with("[log]\n\tshowSignature = true\n");
    assert_eq!(
        reason_at(&signed.root, "git log -1").as_deref(),
        Some("git_repo_config: log.showsignature")
    );
}

#[test]
fn a_continued_value_cannot_hide_a_section() {
    // git reads `[core]` as part of `name`, so `external` is `user.external`
    // to git; either way the config is refused.
    let repo = repo_with("[user]\n\tname = a \\\n[core]\n\texternal = x\n");
    assert_eq!(
        reason_at(&repo.root, "git status").as_deref(),
        Some("git_repo_config: continuation")
    );
}

#[cfg(unix)]
#[test]
fn globs_are_expanded_and_every_match_is_confined() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("root");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "x").unwrap();
    std::fs::write(root.join("src/a.rs"), "x").unwrap();
    let env = HashMap::new();
    let ctx = AnalysisContext {
        root: &root,
        cwd: &root,
        env: &env,
        secret_denies: true,
    };
    let verdict = |command: &str| analyze(command, &ctx).verdict == ShellVerdict::ProvenReadOnly;
    assert!(verdict("cat src/*.rs"));
    // A link to a file outside the root.
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("src/x.rs")).unwrap();
    assert!(!verdict("cat src/*.rs"));
    std::fs::remove_file(root.join("src/x.rs")).unwrap();
    assert!(verdict("cat src/*.rs"));
    // A link to a sensitive file inside the root.
    std::fs::write(root.join(".env"), "x").unwrap();
    std::os::unix::fs::symlink(root.join(".env"), root.join("src/y.rs")).unwrap();
    assert!(!verdict("cat src/*.rs"));
    std::fs::remove_file(root.join("src/y.rs")).unwrap();
    // A directory link that leaves the root.
    std::os::unix::fs::symlink(&outside, root.join("src/out")).unwrap();
    std::fs::write(outside.join("m.rs"), "x").unwrap();
    assert!(!verdict("cat src/*/m.rs"));
    assert!(!verdict("cat src/*/secret.txt"));
    std::fs::remove_file(root.join("src/out")).unwrap();
    // Hidden files never match; too many matches are refused.
    for n in 0..1001 {
        std::fs::write(root.join("src").join(format!("f{n}.rs")), "x").unwrap();
    }
    assert!(!verdict("cat src/*.rs"));
}

#[test]
fn only_the_bare_cd_word_narrows_the_directory() {
    // Review round 4: macOS `/usr/bin/cd` runs in its own process, so the
    // shell never moved and `..` climbed out of the root.
    for command in [
        "/usr/bin/cd a && cat ../outside.txt",
        "/bin/cd a && cat ../outside.txt",
        "/usr/bin/cd d0/d1 && head -2 ../../../etc/passwd",
    ] {
        assert!(!proven(command), "{command}");
    }
    assert!(proven("cd a && cat ../x"));
}

#[test]
fn a_form_feed_in_head_is_not_a_valid_ref() {
    // Review round 4: `ref:\frefs/heads/main` passed here, git rejected the
    // nested `.git` and walked up to the outer repository.
    let repo = repo();
    let sub = repo.root.join("sub");
    init_git_dir(&sub.join(".git"), "[core]\n");
    std::fs::write(sub.join(".git/HEAD"), "ref:\x0crefs/heads/main\n").unwrap();
    assert_eq!(
        reason_at(&repo.root, "git -C sub log -p").as_deref(),
        Some("git_repo_config: invalid_gitdir")
    );
}

#[test]
fn a_gitlink_in_the_index_is_refused() {
    // Review round 4: `git status` ran a gitlink's fsmonitor and hooks
    // with no `.gitmodules` present.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    // `git init` writes sample hooks only; the config keys are allowed.
    std::fs::write(root.join("a.txt"), "a").unwrap();
    git(&["add", "a.txt"]);
    assert_eq!(reason_at(&root, "git status"), None);
    let oid = "0123456789abcdef0123456789abcdef01234567";
    git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{oid},sub"),
    ]);
    for command in ["git status", "git diff"] {
        assert_eq!(
            reason_at(&root, command).as_deref(),
            Some("git_repo_config: gitlink"),
            "{command}"
        );
    }
}

#[test]
fn signature_placeholders_with_modifiers_are_refused() {
    let repo = repo();
    for command in [
        "git log -1 '--format=%+G?'",
        "git log -1 '--format=%-G?'",
        "git log -1 '--format=% G?'",
        "git log -1 --pretty=format:%GS",
        "git shortlog --format '%G?'",
        "git log -1 --format",
    ] {
        let reason = reason_at(&repo.root, command).unwrap_or_default();
        assert!(reason.starts_with("denied_option: "), "{command}: {reason}");
    }
    assert_eq!(reason_at(&repo.root, "git log -1 --format=%h%+s"), None);
}

#[cfg(unix)]
#[test]
fn a_git_dir_that_leads_outside_the_root_is_refused() {
    // Review round 4: a `.git` symlink, a gitfile and a symlinked `objects`
    // each made `git log -p` print another repository's files.
    let base = tempfile::tempdir().unwrap();
    let base = base.path().canonicalize().unwrap();
    let outside = base.join("outside/.git");
    init_git_dir(&outside, "[core]\n");
    let root = base.join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".git")).unwrap();
    assert_eq!(
        reason_at(&root, "git log -p").as_deref(),
        Some("git_repo_config: git_dir_outside_root")
    );
    std::fs::remove_file(root.join(".git")).unwrap();
    std::fs::write(
        root.join(".git"),
        format!("gitdir: {}\n", outside.display()),
    )
    .unwrap();
    assert_eq!(
        reason_at(&root, "git log -p").as_deref(),
        Some("git_repo_config: git_dir_outside_root")
    );
    std::fs::remove_file(root.join(".git")).unwrap();
    init_git_dir(&root.join(".git"), "[core]\n");
    assert_eq!(reason_at(&root, "git log -p"), None);
    std::fs::remove_dir(root.join(".git/objects")).unwrap();
    std::os::unix::fs::symlink(outside.join("objects"), root.join(".git/objects")).unwrap();
    assert!(reason_at(&root, "git log -p").is_some());
}

#[test]
fn override_globs_and_remote_urls_are_not_proven() {
    for command in [
        "rg --no-ignore -g '**' TOKEN",
        "rg --no-ignore --glob '*' TOKEN",
        "rg --no-ignore --iglob '*' TOKEN",
        "rg --no-ignore -ig '*' TOKEN",
        // Review round 5: a type, an ignore file or a `!` rule in a
        // workspace `.ignore` whitelists hidden files too.
        "rg --no-ignore -t sh TOKEN",
        "rg --no-ignore --type=sh TOKEN",
        "rg --no-ignore --ignore-file wl.txt TOKEN",
        "rg -n TOKEN",
        "rg -e --no-ignore TOKEN",
        "rg -- --no-ignore TOKEN",
    ] {
        assert!(!proven(command), "{command}");
    }
    assert!(proven("rg --no-ignore -n TOKEN src"));
    assert!(proven("rg -n --no-ignore TOKEN"));
    let repo = repo();
    assert!(reason_at(&repo.root, "git remote -v").is_some());
    assert_eq!(reason_at(&repo.root, "git remote"), None);
}

#[test]
fn a_signature_placeholder_in_any_git_argument_is_refused() {
    // Review round 5: `shortlog --group=format:%GS` ran gpg.
    let repo = repo();
    for command in [
        "git shortlog -s --group=format:%GS HEAD",
        "git shortlog -s '--group=format:%G?' HEAD",
        "git shortlog -s --group format:%GK HEAD",
    ] {
        let reason = reason_at(&repo.root, command).unwrap_or_default();
        assert!(reason.starts_with("denied_option: "), "{command}: {reason}");
    }
    assert_eq!(
        reason_at(&repo.root, "git shortlog -s --group=author HEAD"),
        None
    );
}

#[cfg(unix)]
#[test]
fn only_the_top_level_head_may_be_a_symlink() {
    // Review round 5: `refs/remotes/origin/HEAD` linked outside the root.
    let base = tempfile::tempdir().unwrap();
    let base = base.path().canonicalize().unwrap();
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("master"), "0".repeat(40)).unwrap();
    let root = base.join("root");
    init_git_dir(&root.join(".git"), "[core]\n");
    assert_eq!(reason_at(&root, "git log -1 --oneline"), None);
    let remote = root.join(".git/refs/remotes/origin");
    std::fs::create_dir_all(&remote).unwrap();
    std::os::unix::fs::symlink(outside.join("master"), remote.join("HEAD")).unwrap();
    let reason = reason_at(&root, "git log -1 --oneline").unwrap_or_default();
    assert!(reason.starts_with("git_repo_config: symlink "), "{reason}");
}

#[cfg(unix)]
#[test]
fn a_fifo_index_never_blocks_the_check() {
    let repo = repo();
    let fifo = repo.root.join(".git/index");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        reason_at(&repo.root, "git status").as_deref(),
        Some("git_repo_config: unreadable_index")
    );
}

#[test]
fn the_object_format_is_read_with_the_config_grammar() {
    // Review round 6: `[extensions] ; c` and a BOM hid `objectformat`
    // from a second, looser reader, which then parsed a SHA-256 index with
    // SHA-1 widths.
    for config in [
        "[core]\n\trepositoryformatversion = 1\n[extensions] ; c\n\tobjectformat = sha512\n",
        "\u{feff}[extensions]\n\tobjectformat = sha512\n",
    ] {
        let repo = repo_with(config);
        assert_eq!(
            reason_at(&repo.root, "git status").as_deref(),
            Some("git_repo_config: object_format"),
            "{config:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn no_symlink_anywhere_in_the_git_dir() {
    // Review round 6: `info/grafts` printed an outside file line by line;
    // `worktrees/x/HEAD` printed its first 40 hex characters.
    let base = tempfile::tempdir().unwrap();
    let base = base.path().canonicalize().unwrap();
    let secret = base.join("secret.txt");
    std::fs::write(&secret, "password: hunter2\n").unwrap();
    let root = base.join("root");
    init_git_dir(&root.join(".git"), "[core]\n");
    for link in ["info/grafts", "worktrees/x/HEAD", "logs/HEAD"] {
        let path = root.join(".git").join(link);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&secret, &path).unwrap();
        let reason = reason_at(&root, "git log --oneline").unwrap_or_default();
        assert!(
            reason.starts_with("git_repo_config: symlink "),
            "{link}: {reason}"
        );
        std::fs::remove_file(&path).unwrap();
    }
    assert_eq!(reason_at(&root, "git log --oneline"), None);
    // The top-level `HEAD` may link only into `refs/`, never upward.
    std::fs::remove_file(root.join(".git/HEAD")).unwrap();
    std::os::unix::fs::symlink("refs/heads/main", root.join(".git/HEAD")).unwrap();
    assert_eq!(reason_at(&root, "git log --oneline"), None);
    std::fs::remove_file(root.join(".git/HEAD")).unwrap();
    std::os::unix::fs::symlink("refs/../../../secret.txt", root.join(".git/HEAD")).unwrap();
    assert!(reason_at(&root, "git log --oneline").is_some());
}

#[cfg(unix)]
#[test]
fn a_gitfile_target_must_be_a_repository() {
    // Review round 6: a gitfile target skipped the `HEAD` validation.
    let base = tempfile::tempdir().unwrap();
    let base = base.path().canonicalize().unwrap();
    let target = base.join("g");
    std::fs::create_dir_all(target.join("objects")).unwrap();
    std::fs::create_dir_all(target.join("refs")).unwrap();
    std::fs::write(target.join("config"), "[core]\n").unwrap();
    std::os::unix::fs::symlink("refs/../../outside", target.join("HEAD")).unwrap();
    let work = base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join(".git"), format!("gitdir: {}\n", target.display())).unwrap();
    assert_eq!(
        analyze_at(&base, &work, "git rev-parse HEAD")
            .reason
            .as_deref(),
        Some("git_repo_config: invalid_gitdir")
    );
}

#[test]
fn rg_color_takes_the_next_word() {
    // `--color --no-ignore` gives `--no-ignore` to `--color`.
    assert!(!proven("rg --color --no-ignore TOKEN"));
    assert!(proven("rg --color never --no-ignore TOKEN"));
    assert!(proven("rg --color=never --no-ignore TOKEN"));
}
