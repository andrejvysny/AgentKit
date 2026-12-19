//! Fail-closed proof that a shell command is read-only (ADR 0044).
//!
//! The command is parsed with the bash grammar and walked over a small
//! allowlist of syntax and of commands. Anything not understood is
//! [`ShellVerdict::NotProven`], never an error: the caller then falls back to
//! the permission mode. The analysis is lexical and needs no filesystem, with
//! four exceptions when the workspace exists: symlinks are followed so a
//! link inside it cannot lead out, globs are expanded and every match is
//! checked, a `diff` operand must not be a directory, and a git command needs
//! a repository inside the root whose config runs nothing.

mod env;
mod extract;
mod git_config;
mod git_repo;
mod git_store;
mod glob;
mod rules;
mod rules_git;
mod rules_special;
mod specs;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_hardening;
mod word;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use word::Word;

/// Where a command runs: the workspace root and the call's working directory.
pub(crate) struct AnalysisContext<'a> {
    pub root: &'a Path,
    pub cwd: &'a Path,
    /// The environment the command will receive (after sanitizing). A
    /// variable that changes what bash runs blocks every proof.
    pub env: &'a HashMap<String, String>,
    /// The sandbox in force denies sensitive names (`.env`, keys) inside
    /// the root (Seatbelt). Without that, a command that walks a folder
    /// (`rg`, `find`, `ls -R`, `tree`, `du`, `git`) could read or list them,
    /// so it is not proven; commands whose every path is checked here are.
    pub secret_denies: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShellVerdict {
    ProvenReadOnly,
    NotProven,
}

#[derive(Debug)]
pub(crate) struct ShellAnalysis {
    pub verdict: ShellVerdict,
    /// Paths the proven command may read (resolved, inside the root).
    // Audit data of the specified result type; only the verdict is read in
    // production code so far, the unit tests read the rest.
    #[allow(dead_code)]
    pub reads: Vec<PathBuf>,
    /// Resolved command names, in order of appearance.
    #[allow(dead_code)]
    pub commands: Vec<String>,
    /// First blocking cause: a stable snake_case prefix, then detail.
    #[allow(dead_code)]
    pub reason: Option<String>,
}

impl ShellAnalysis {
    fn not_proven(reason: String) -> Self {
        Self {
            verdict: ShellVerdict::NotProven,
            reads: Vec::new(),
            commands: Vec::new(),
            reason: Some(reason),
        }
    }
}

/// Proves `command` read-only for a run in `ctx`, or says why it cannot.
pub(crate) fn analyze(command: &str, ctx: &AnalysisContext<'_>) -> ShellAnalysis {
    if let Some(name) = env::blocking_variable(ctx.env) {
        return ShellAnalysis::not_proven(format!("environment: {name}"));
    }
    // brush-parser and bash disagree on where a continuation ends a comment
    // or a word, so a command that uses one is never proven.
    if command.contains("\\\n") || command.contains("\\\r\n") {
        return ShellAnalysis::not_proven("syntax: line_continuation".to_owned());
    }
    let jail = match Jail::new(ctx.root) {
        Ok(jail) => jail,
        Err(reason) => return ShellAnalysis::not_proven(reason),
    };
    let cwd = match jail.resolve(ctx.root, &ctx.cwd.to_string_lossy()) {
        Ok(cwd) => cwd,
        Err(reason) => return ShellAnalysis::not_proven(reason),
    };
    if let Err(reason) = jail.check_inside(&cwd, &ctx.cwd.to_string_lossy()) {
        return ShellAnalysis::not_proven(reason);
    }
    let program = match parse(command) {
        Ok(program) => program,
        Err(reason) => return ShellAnalysis::not_proven(reason),
    };
    match extract::run(&program, &jail, cwd, ctx.secret_denies) {
        Ok((reads, commands)) => ShellAnalysis {
            verdict: ShellVerdict::ProvenReadOnly,
            reads,
            commands,
            reason: None,
        },
        Err(reason) => ShellAnalysis::not_proven(reason),
    }
}

fn parse(command: &str) -> Result<brush_parser::ast::Program, String> {
    let options = brush_parser::ParserOptions::default();
    brush_parser::Parser::new(std::io::Cursor::new(command.as_bytes()), &options)
        .parse_program()
        .map_err(|_| "parse_error".to_owned())
}

/// Path confinement: lexical resolution plus the symlink checks.
pub(super) struct Jail {
    root: PathBuf,
    /// The root as the filesystem sees it; `None` when it does not exist
    /// (unit tests), in which case only the lexical rules apply.
    canonical_root: Option<PathBuf>,
}

impl Jail {
    fn new(root: &Path) -> Result<Self, String> {
        if !root.is_absolute() {
            return Err(format!("root_not_absolute: {}", root.display()));
        }
        let root = lexical(Path::new("/"), &root.to_string_lossy(), false)?;
        let canonical_root = root.canonicalize().ok();
        Ok(Self {
            root,
            canonical_root,
        })
    }

    /// `text` joined to `base` and normalized; refuses a `..` that would
    /// step over a symlink, whose real parent differs from the lexical one.
    pub(super) fn resolve(&self, base: &Path, text: &str) -> Result<PathBuf, String> {
        lexical(base, text, true)
    }

    /// `path` must be the root or below it, hold no sensitive segment, and
    /// (when it exists) really live under the root after symlinks.
    pub(super) fn check_inside(&self, path: &Path, shown: &str) -> Result<(), String> {
        if path == Path::new("/dev/null") {
            return Ok(());
        }
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return Err(format!("path_outside_root: {shown}"));
        };
        if rel
            .components()
            .any(|c| crate::paths::is_sensitive_segment(&c.as_os_str().to_string_lossy()))
        {
            return Err(format!("sensitive_path: {shown}"));
        }
        let Some(canonical_root) = &self.canonical_root else {
            return Ok(());
        };
        let mut probe = path.to_path_buf();
        while probe.starts_with(&self.root) && !probe.exists() {
            if !probe.pop() {
                break;
            }
        }
        match probe.canonicalize() {
            Ok(real) => match real.strip_prefix(canonical_root) {
                // A link inside the root may point at a sensitive file.
                Ok(rel) if rel.components().any(is_sensitive_component) => {
                    Err(format!("sensitive_path: {shown} (symlink)"))
                }
                Ok(_) => Ok(()),
                Err(_) => Err(format!("path_outside_root: {shown} (symlink)")),
            },
            Err(_) => Err(format!("path_outside_root: {shown} (symlink)")),
        }
    }

    /// Resolves and checks one path word. A glob word is judged by its
    /// literal directory prefix, by the two segment forms it may use, and,
    /// when the root exists, by every file the glob really expands to.
    pub(super) fn check_word(&self, base: &Path, word: &Word) -> Result<PathBuf, String> {
        let text = word.text.as_str();
        let Some(glob) = word.glob else {
            let path = self.resolve(base, text)?;
            self.check_inside(&path, text)?;
            return Ok(path);
        };
        // A glob that opens the word may expand to a file named like an
        // option (`-delete`), which the command would then obey.
        if glob == 0 {
            return Err(format!("glob_leading: {text}"));
        }
        let dir_len = text[..glob].rfind('/').map_or(0, |i| i + 1);
        let dir = &text[..dir_len];
        let dir_path = self.resolve(base, if dir.is_empty() { "." } else { dir })?;
        self.check_inside(&dir_path, text)?;
        let segments: Vec<&str> = text[dir_len..].split('/').collect();
        for (index, segment) in segments.iter().enumerate() {
            let has_glob = segment.contains(['*', '?', '[']);
            let last = index + 1 == segments.len();
            if has_glob && !glob::segment_form_ok(segment, last) {
                return Err(format!("glob_form: {text}"));
            }
            if !has_glob && (*segment == ".." || crate::paths::is_sensitive_segment(segment)) {
                return Err(format!("sensitive_path: {text}"));
            }
        }
        self.expand_glob(&dir_path, &segments, text)?;
        Ok(dir_path)
    }
}

fn is_sensitive_component(component: Component<'_>) -> bool {
    crate::paths::is_sensitive_segment(&component.as_os_str().to_string_lossy())
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

fn lexical(base: &Path, text: &str, guard_symlinks: bool) -> Result<PathBuf, String> {
    let joined = if text.starts_with('/') {
        PathBuf::from(text)
    } else {
        base.join(text)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::Prefix(_) => return Err(format!("path_outside_root: {text}")),
            Component::CurDir => {}
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                if guard_symlinks && is_symlink(&out) {
                    return Err(format!("symlink_parent: {text}"));
                }
                if !out.pop() {
                    return Err(format!("path_outside_root: {text}"));
                }
            }
        }
    }
    Ok(out)
}
