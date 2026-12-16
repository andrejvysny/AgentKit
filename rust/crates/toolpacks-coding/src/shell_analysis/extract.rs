//! The AST walk: syntax allowlist, redirects, `cd`, and path collection.
//!
//! Directory tracking is a set. A `cd` that fails leaves the shell where it
//! was, so after `cd x; cmd` or `cd x || cmd` the command may run in either
//! directory, and every path is confined under every possible directory. Only
//! the right side of `&&` after an unnegated `cd` that is reached through
//! `&&` alone is known to run in the new one.

use std::path::PathBuf;

use brush_parser::ast::{
    AndOrList, Command, CommandPrefixOrSuffixItem, IoFileRedirectKind, IoFileRedirectTarget,
    IoRedirect, Pipeline, PipelineOperator, Program, SeparatorOperator, SimpleCommand,
};

use super::Jail;
use super::rules::{self, Fail};
use super::word::{Word, lex, literal};

const MAX_CWDS: usize = 8;

struct Walker<'a> {
    jail: &'a Jail,
    secret_denies: bool,
    reads: Vec<PathBuf>,
    commands: Vec<String>,
}

type Dirs = Vec<PathBuf>;

/// Walks `program` starting in `cwd`; returns the paths read and the
/// commands used, or the first reason the program is not provably read-only.
pub(super) fn run(
    program: &Program,
    jail: &Jail,
    cwd: PathBuf,
    secret_denies: bool,
) -> Result<(Vec<PathBuf>, Vec<String>), Fail> {
    let mut walker = Walker {
        jail,
        secret_denies,
        reads: Vec::new(),
        commands: Vec::new(),
    };
    let mut dirs = vec![cwd];
    for list in &program.complete_commands {
        for item in &list.0 {
            if matches!(item.1, SeparatorOperator::Async) {
                return Err("syntax: background".to_owned());
            }
            dirs = walker.and_or(&item.0, dirs)?;
        }
    }
    walker.reads.sort();
    walker.reads.dedup();
    Ok((walker.reads, walker.commands))
}

fn union(mut a: Dirs, b: &[PathBuf]) -> Result<Dirs, Fail> {
    for dir in b {
        if !a.contains(dir) {
            a.push(dir.clone());
        }
    }
    if a.len() > MAX_CWDS {
        return Err("syntax: too_many_directories".to_owned());
    }
    Ok(a)
}

impl Walker<'_> {
    /// Returns every directory the shell may be in afterwards.
    fn and_or(&mut self, list: &AndOrList, start: Dirs) -> Result<Dirs, Fail> {
        // `reachable`: every directory the shell may be in at this point. It
        // only grows: a `cd` that fails, or an `||` that skips it, leaves the
        // shell where an earlier step put it.
        let mut reachable = start.clone();
        // Where the next pipeline runs when it follows a `cd` through `&&`.
        // Only when every operator so far is `&&` does the next pipeline run
        // just if that `cd` ran and succeeded: `true || cd a && x` and
        // `cd a || cd b && x` run `x` where `cd` never moved, and `! cd a`
        // succeeds when `cd` fails.
        let mut narrowed: Option<Dirs> = None;
        let mut only_and = true;
        for (index, (op, pipeline)) in list.iter().enumerate() {
            only_and &= matches!(op, PipelineOperator::And);
            let here = match (index, narrowed.take()) {
                (0, _) => start.clone(),
                (_, Some(moved)) if only_and => moved,
                _ => reachable.clone(),
            };
            let moved = self.pipeline(pipeline, &here)?;
            reachable = union(reachable, &here)?;
            if let Some(moved) = &moved {
                reachable = union(reachable, moved)?;
            }
            narrowed = moved.filter(|_| only_and && !pipeline.bang);
        }
        Ok(reachable)
    }

    fn pipeline(&mut self, pipeline: &Pipeline, dirs: &[PathBuf]) -> Result<Option<Dirs>, Fail> {
        if pipeline.timed.is_some() {
            return Err("syntax: time".to_owned());
        }
        let stages = pipeline.seq.len();
        let mut moved = None;
        for command in &pipeline.seq {
            let Command::Simple(simple) = command else {
                return Err(match command {
                    Command::Function(_) => "syntax: function_definition".to_owned(),
                    _ => "syntax: compound_command".to_owned(),
                });
            };
            moved = self.simple(simple, dirs)?;
        }
        // A `cd` in a pipeline of several stages runs in a subshell.
        Ok(if stages == 1 { moved } else { None })
    }

    fn simple(&mut self, command: &SimpleCommand, dirs: &[PathBuf]) -> Result<Option<Dirs>, Fail> {
        let mut args = Vec::new();
        let items = command
            .prefix
            .iter()
            .flat_map(|p| p.0.iter())
            .chain(command.suffix.iter().flat_map(|s| s.0.iter()));
        for (position, item) in items.enumerate() {
            let in_prefix = command
                .prefix
                .as_ref()
                .is_some_and(|p| position < p.0.len());
            match item {
                CommandPrefixOrSuffixItem::IoRedirect(redirect) => self.redirect(redirect, dirs)?,
                CommandPrefixOrSuffixItem::Word(word) if !in_prefix => args.push(lex(&word.value)?),
                CommandPrefixOrSuffixItem::Word(_) => return Err("syntax: prefix_word".into()),
                CommandPrefixOrSuffixItem::AssignmentWord(..) => {
                    return Err("syntax: assignment".to_owned());
                }
                CommandPrefixOrSuffixItem::ProcessSubstitution(..) => {
                    return Err("syntax: process_substitution".to_owned());
                }
            }
        }
        let name = command
            .word_or_name
            .as_ref()
            .ok_or_else(|| "syntax: no_command".to_owned())?;
        let name = command_name(&lex(&name.value)?)?;
        self.commands.push(name.clone());
        if name == "cd" {
            return self.cd(&args, dirs).map(Some);
        }
        if !self.secret_denies && rules::walks_folders(&name, &args) {
            return Err(format!("needs_secret_denies: {name}"));
        }
        let outcome = rules::apply(&name, &args)?;
        for dir in dirs {
            let base = match &outcome.base {
                Some(word) => {
                    literal(word)?;
                    self.confine(dir, word)?
                }
                None => dir.clone(),
            };
            for word in &outcome.paths {
                let path = self.confine(&base, word)?;
                // `diff` compares every file of a directory, hidden ones too.
                if outcome.files_only && (word.glob.is_some() || path.is_dir()) {
                    return Err(format!("directory_operand: {}", word.text));
                }
            }
            if name == "git" {
                super::git_repo::check(&base, self.jail.canonical_root.as_deref())?;
            }
            if outcome.implicit_cwd {
                self.reads.push(base);
            }
        }
        Ok(None)
    }

    fn confine(&mut self, base: &std::path::Path, word: &Word) -> Result<PathBuf, Fail> {
        let path = self.jail.check_word(base, word)?;
        if path != std::path::Path::new("/dev/null") {
            self.reads.push(path.clone());
        }
        Ok(path)
    }

    fn cd(&mut self, args: &[Word], dirs: &[PathBuf]) -> Result<Dirs, Fail> {
        let [target] = args else {
            return Err("cd_arguments".to_owned());
        };
        if target.text.starts_with('-') || target.text.is_empty() {
            return Err(format!("cd_arguments: {}", target.text));
        }
        literal(target)?;
        let mut moved = Vec::new();
        for dir in dirs {
            let path = self.jail.check_word(dir, target)?;
            if !moved.contains(&path) {
                moved.push(path);
            }
        }
        Ok(moved)
    }

    fn redirect(&mut self, redirect: &IoRedirect, dirs: &[PathBuf]) -> Result<(), Fail> {
        let refuse = || Err(format!("redirect: {redirect}"));
        match redirect {
            IoRedirect::OutputAndError(target, false) => {
                if lex(&target.value)?.text == "/dev/null" {
                    return Ok(());
                }
                refuse()
            }
            IoRedirect::File(fd, kind, target) => match (kind, target) {
                (IoFileRedirectKind::Write, IoFileRedirectTarget::Filename(word))
                    if matches!(fd, None | Some(1 | 2)) =>
                {
                    let word = lex(&word.value)?;
                    if word.text == "/dev/null" && word.glob.is_none() {
                        return Ok(());
                    }
                    refuse()
                }
                (IoFileRedirectKind::DuplicateOutput, target)
                    if matches!(fd, None | Some(1 | 2)) =>
                {
                    let to = match target {
                        IoFileRedirectTarget::Fd(n) => Some(*n),
                        IoFileRedirectTarget::Duplicate(word) => dup_fd(&word.value),
                        _ => None,
                    };
                    if matches!(to, Some(1 | 2)) {
                        return Ok(());
                    }
                    refuse()
                }
                (IoFileRedirectKind::Read, IoFileRedirectTarget::Filename(word))
                    if matches!(fd, None | Some(0)) =>
                {
                    let word = lex(&word.value)?;
                    literal(&word)?;
                    for dir in dirs {
                        self.confine(dir, &word)?;
                    }
                    Ok(())
                }
                _ => refuse(),
            },
            _ => refuse(),
        }
    }
}

/// bash duplicates a descriptor only for an all-digit word; `>&+1` and
/// `>& +01` write to a file of that name.
fn dup_fd(text: &str) -> Option<i32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// `cat`, `/bin/cat` and `/usr/bin/cat` are the same command. Only the bare
/// word `cd` is the builtin: macOS `/usr/bin/cd` runs `cd` in its own process,
/// so the shell stays where it was while the narrowing would assume it moved.
fn command_name(word: &Word) -> Result<String, Fail> {
    let text = literal(word)?;
    if text != "cd" && text.ends_with("/cd") {
        return Err(format!("unknown_command: {text}"));
    }
    let bare = text
        .strip_prefix("/bin/")
        .or_else(|| text.strip_prefix("/usr/bin/"))
        .unwrap_or(text);
    if bare.is_empty() || bare.contains('/') || !(rules::known(bare) || bare == "cd") {
        return Err(format!("unknown_command: {text}"));
    }
    Ok(bare.to_owned())
}
