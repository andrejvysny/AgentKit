//! Repository checks for a git command. `git status` and `git diff` run
//! programs that the repository names (config keys, hooks, submodules), and
//! git finds that repository by walking up from its working directory. A git
//! command is therefore proven only when the walk ends at a repository inside
//! the workspace root whose config keys are all allowed (`git_config`), with
//! no hook and no submodule. Outside a repository `git diff a b` compares
//! plain files, so that is refused too. The user's and the system's git
//! config are an ADR 0044 assumption.

use std::io::Read;
use std::path::{Path, PathBuf};

use super::rules::Fail;
use super::{git_config, git_store};

const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_GITFILE_BYTES: u64 = 4096;
/// A fresh `hooks` directory holds about a dozen `*.sample` files.
const MAX_HOOK_ENTRIES: usize = 64;

fn fail(detail: &str) -> Fail {
    format!("git_repo_config: {detail}")
}

/// Opens without blocking, so a FIFO named like a git file cannot hang the
/// guard; `read_capped` then refuses anything but a regular file.
#[cfg(unix)]
fn open_nonblocking(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_nonblocking(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

pub(super) fn read_capped(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    let file = open_nonblocking(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > cap {
        return Err(std::io::Error::other("not a small regular file"));
    }
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_text(path: &Path, cap: u64) -> std::io::Result<String> {
    String::from_utf8(read_capped(path, cap)?).map_err(std::io::Error::other)
}

/// Whether anything is at `path`. An answer the filesystem refuses to give
/// counts as yes.
fn present(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// The one-line `<path>` of a `gitdir: <path>` file or a `commondir` file,
/// exactly as git reads it (trailing line ends dropped). Padding, a second
/// line or an empty path is refused rather than interpreted.
fn path_line(text: &str) -> Option<&str> {
    let path = text.trim_end_matches(['\n', '\r']);
    (!path.is_empty() && path == path.trim() && !path.contains(['\n', '\r', '\0'])).then_some(path)
}

/// git's `validate_headref`: a symlink into `refs/`, `ref: refs/...`, or
/// an object id.
pub(super) fn valid_head(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return std::fs::read_link(path).is_ok_and(|target| {
            let target = target.to_string_lossy();
            target.starts_with("refs/") && !target.split('/').any(|s| s == "..")
        });
    }
    let Ok(bytes) = read_capped(path, MAX_GITFILE_BYTES) else {
        return false;
    };
    let head = &bytes[..bytes.len().min(255)];
    match head.strip_prefix(b"ref:") {
        // git's `isspace`: space, tab, LF and CR only (no form feed).
        Some(rest) => {
            let start = rest
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
                .unwrap_or(rest.len());
            rest[start..].starts_with(b"refs/")
        }
        None => head.len() >= 40 && head[..40].iter().all(u8::is_ascii_hexdigit),
    }
}

/// git checks `objects` and `refs` with `access(X_OK)`; `stat("dir/.")`
/// needs the same search permission and also fails on a non-directory.
fn searchable_dir(path: &Path) -> bool {
    std::fs::metadata(path.join(".")).is_ok_and(|meta| meta.is_dir())
}

/// git's `get_common_dir`: `commondir` names the directory that holds the
/// objects, the refs and the shared config of a linked worktree.
fn common_dir(git_dir: &Path) -> Result<PathBuf, Fail> {
    match read_text(&git_dir.join("commondir"), MAX_GITFILE_BYTES) {
        Ok(text) => path_line(&text)
            .map(|path| git_dir.join(path))
            .ok_or_else(|| fail("bad_commondir")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(git_dir.to_path_buf()),
        Err(_) => Err(fail("unreadable_commondir")),
    }
}

/// git's `is_git_directory`. It must never say yes where git says no: git
/// would then walk on to a parent this check never saw.
fn is_git_dir(dir: &Path) -> Result<bool, Fail> {
    if !valid_head(&dir.join("HEAD")) {
        return Ok(false);
    }
    let common = common_dir(dir)?;
    Ok(searchable_dir(&common.join("objects")) && searchable_dir(&common.join("refs")))
}

/// git's `read_gitfile`: `gitdir: <path>`, relative to the file's directory.
/// git refuses to run when the target is not a repository.
fn gitfile_target(dir: &Path, dot: &Path) -> Result<PathBuf, Fail> {
    let text = read_text(dot, MAX_GITFILE_BYTES).map_err(|_| fail("unreadable_gitfile"))?;
    text.strip_prefix("gitdir: ")
        .and_then(path_line)
        .map(|target| dir.join(target))
        .ok_or_else(|| fail("bad_gitfile"))
}

/// Where git's discovery ends for the canonical `cwd`: the worktree top and
/// its git directory. The walk stops at the canonical root: a repository
/// found only above it would show files outside the root (`git log -p`).
fn locate(cwd: &Path, root: &Path) -> Result<(PathBuf, PathBuf), Fail> {
    for dir in cwd.ancestors().take_while(|dir| dir.starts_with(root)) {
        // git takes a directory with these for a bare repository, and may
        // do so before it looks at `dir/.git`.
        if ["HEAD", "objects", "refs"]
            .iter()
            .any(|name| present(&dir.join(name)))
        {
            return Err(fail("bare_repository"));
        }
        let dot = dir.join(".git");
        let meta = match std::fs::metadata(&dot) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(fail("unreadable_gitdir")),
        };
        if meta.is_file() {
            // git's `read_gitfile` refuses a target that is not a repository.
            let target = gitfile_target(dir, &dot)?;
            if !is_git_dir(&target)? {
                return Err(fail("invalid_gitdir"));
            }
            return Ok((dir.to_path_buf(), target));
        }
        // An invalid `.git` directory (or a FIFO) is skipped by git, which
        // then walks on upwards.
        if !(meta.is_dir() && is_git_dir(&dot)?) {
            return Err(fail("invalid_gitdir"));
        }
        return Ok((dir.to_path_buf(), dot));
    }
    Err(fail("no_repository"))
}

/// Checks one config file; returns its `extensions.objectformat`, if set.
fn scan(path: &Path, required: bool) -> Result<Option<String>, Fail> {
    let text = match read_text(path, MAX_CONFIG_BYTES) {
        Ok(text) => text,
        Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(_) => return Err(fail("unreadable")),
    };
    git_config::scan(&text).map_err(|detail| fail(&detail))
}

/// git runs `hooks/<name>` on some reads (`post-index-change` after
/// `git status` refreshes the index). Only `*.sample` files, which git never
/// runs, may be there.
fn check_hooks(dir: &Path) -> Result<(), Fail> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(fail("unreadable_hooks")),
    };
    for (index, entry) in entries.enumerate() {
        let name = entry.map_err(|_| fail("unreadable_hooks"))?.file_name();
        let name = name.to_string_lossy();
        if index >= MAX_HOOK_ENTRIES || !name.ends_with(".sample") {
            return Err(fail(&format!("hook {name}")));
        }
    }
    Ok(())
}

/// Proves the repository that governs `cwd` lies inside `root` (the
/// canonical workspace root) and makes no read-only git command run a
/// program.
pub(super) fn check(cwd: &Path, root: Option<&Path>) -> Result<(), Fail> {
    let root = root.ok_or_else(|| fail("no_repository"))?;
    let cwd = cwd.canonicalize().map_err(|_| fail("no_repository"))?;
    let (top, git_dir) = locate(&cwd, root)?;
    if present(&top.join(".gitmodules")) {
        return Err(fail("submodules"));
    }
    let common = common_dir(&git_dir)?;
    let mut homes = vec![git_dir];
    if common != homes[0] {
        homes.push(common);
    }
    let common = homes[homes.len() - 1].clone();
    let mut object_format = None;
    for home in &homes {
        git_store::confine_home(home, root)?;
        // git takes the object format from the common dir's config only.
        let format = scan(&home.join("config"), true)?;
        if *home == common {
            object_format = format;
        } else if format.is_some() {
            return Err(fail("object_format"));
        }
        if scan(&home.join("config.worktree"), false)?.is_some() {
            return Err(fail("object_format"));
        }
        if present(&home.join("modules")) {
            return Err(fail("submodules"));
        }
        // Objects from another store, possibly outside the root.
        if present(&home.join("objects/info/alternates")) {
            return Err(fail("alternates"));
        }
        check_hooks(&home.join("hooks"))?;
    }
    let oid = git_store::oid_width(object_format.as_deref())?;
    git_store::refuse_gitlinks(&homes[0], oid)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory git accepts as a repository, with `config`.
    fn init_git_dir(git_dir: &Path, config: &str) {
        std::fs::create_dir_all(git_dir.join("objects")).unwrap();
        std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git_dir.join("config"), config).unwrap();
    }

    fn repo(config: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        init_git_dir(&root.join(".git"), config);
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        (dir, root)
    }

    fn at(root: &Path, cwd: &Path) -> Result<(), Fail> {
        check(cwd, Some(root))
    }

    #[test]
    fn plain_config_passes_from_any_depth() {
        let (_dir, root) = repo("[core]\n\tbare = false\n[remote \"origin\"]\n\turl = x\n");
        assert_eq!(at(&root, &root), Ok(()));
        assert_eq!(at(&root, &root.join("src/deep")), Ok(()));
        assert_eq!(check(&root, None), Err(fail("no_repository")));
    }

    #[test]
    fn unlisted_keys_are_refused() {
        for (config, key) in [
            ("[core]\n\tfsmonitor = /bin/x\n", "core.fsmonitor"),
            ("[Include]\n\tpath = ../x\n", "include.path"),
            ("[includeIf \"gitdir:/\"]\n\tpath = x\n", "includeif.*.path"),
            ("[core]\n\tworktree = /\n", "core.worktree"),
        ] {
            let (_dir, root) = repo(config);
            assert_eq!(at(&root, &root), Err(fail(key)), "{config}");
        }
    }

    #[test]
    fn missing_repository_or_config_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert_eq!(at(&root, &root), Err(fail("no_repository")));
        std::fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(at(&root, &root), Err(fail("invalid_gitdir")));
        init_git_dir(&root.join(".git"), "");
        std::fs::remove_file(root.join(".git/config")).unwrap();
        assert_eq!(at(&root, &root), Err(fail("unreadable")));
    }

    #[test]
    fn oversized_config_is_refused() {
        let (_dir, root) = repo(&"#".repeat(300 * 1024));
        assert_eq!(at(&root, &root), Err(fail("unreadable")));
    }

    #[test]
    fn head_is_validated_like_git_does() {
        let (_dir, root) = repo("");
        for (head, valid) in [
            ("ref: refs/heads/main\n", true),
            ("ref:\trefs/heads/x", true),
            ("0123456789abcdef0123456789ABCDEF01234567\n", true),
            ("ref: heads/main\n", false),
            ("0123456789abcdef\n", false),
            ("garbage\n", false),
            // git's `isspace` has no form feed: git walks on upwards.
            ("ref:\x0crefs/heads/main\n", false),
        ] {
            std::fs::write(root.join(".git/HEAD"), head).unwrap();
            let expected = if valid {
                Ok(())
            } else {
                Err(fail("invalid_gitdir"))
            };
            assert_eq!(at(&root, &root), expected, "{head:?}");
        }
    }

    #[test]
    fn gitfile_and_worktree_configs_are_followed() {
        let (_dir, base) = repo("");
        let real = base.join("real");
        init_git_dir(&real, "[core]\n\tpager = x\n");
        std::fs::create_dir_all(real.join("wt")).unwrap();
        std::fs::write(real.join("wt/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(real.join("wt/commondir"), "..\n").unwrap();
        std::fs::write(real.join("wt/config"), "[core]\n").unwrap();
        let work = base.join("work");
        std::fs::create_dir(&work).unwrap();
        let gitfile = format!("gitdir: {}\n", real.join("wt").display());
        std::fs::write(work.join(".git"), &gitfile).unwrap();
        // With `work` as the root, the git dir the gitfile names is outside.
        assert_eq!(at(&work, &work), Err(fail("git_dir_outside_root")));
        assert_eq!(at(&base, &work), Err(fail("core.pager")));
        std::fs::write(real.join("config"), "[core]\n").unwrap();
        assert_eq!(at(&base, &work), Ok(()));
        std::fs::write(real.join("wt/config.worktree"), "[core]\n\tfsmonitor = x\n").unwrap();
        assert_eq!(at(&base, &work), Err(fail("core.fsmonitor")));
        std::fs::remove_file(real.join("wt/config.worktree")).unwrap();
        // git reads the whole file after `gitdir: `; padding or a second line
        // would name another directory than a trimmed first line.
        for bad in [
            format!("gitdir:  {}\n", real.join("wt").display()),
            format!("gitdir: {}\nx\n", real.join("wt").display()),
            format!("gitdir:{}\n", real.join("wt").display()),
            "gitdir: \n".to_owned(),
        ] {
            std::fs::write(work.join(".git"), &bad).unwrap();
            assert_eq!(at(&base, &work), Err(fail("bad_gitfile")), "{bad:?}");
        }
        std::fs::write(work.join(".git"), &gitfile).unwrap();
        std::fs::write(real.join("wt/commondir"), " ..\n").unwrap();
        assert_eq!(at(&base, &work), Err(fail("bad_commondir")));
    }

    #[test]
    fn hooks_submodules_and_alternates_are_refused() {
        let (_dir, root) = repo("");
        std::fs::create_dir(root.join(".git/hooks")).unwrap();
        std::fs::write(root.join(".git/hooks/pre-commit.sample"), "x").unwrap();
        assert_eq!(at(&root, &root), Ok(()));
        std::fs::write(root.join(".git/hooks/post-index-change"), "x").unwrap();
        assert_eq!(at(&root, &root), Err(fail("hook post-index-change")));
        std::fs::remove_file(root.join(".git/hooks/post-index-change")).unwrap();
        for path in [".gitmodules", ".git/modules"] {
            std::fs::create_dir(root.join(path)).unwrap();
            assert_eq!(at(&root, &root), Err(fail("submodules")), "{path}");
            std::fs::remove_dir(root.join(path)).unwrap();
        }
        std::fs::create_dir_all(root.join(".git/objects/info")).unwrap();
        std::fs::write(root.join(".git/objects/info/alternates"), "/x\n").unwrap();
        assert_eq!(at(&root, &root), Err(fail("alternates")));
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_never_blocks_the_check() {
        let (_dir, root) = repo("");
        std::fs::remove_file(root.join(".git/config")).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(root.join(".git/config"))
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(at(&root, &root), Err(fail("unreadable")));
    }
}
