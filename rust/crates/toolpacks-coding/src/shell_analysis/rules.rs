//! Per-command rules. A command is accepted only when every option it is
//! given is listed here; when it is unclear whether an option takes a value
//! or writes somewhere, the option is simply not listed.

use super::specs::{JQ, SED, spec_for};
use super::word::{Word, literal};
use super::{rules_git, rules_special};

/// What a rule found: the words to confine as paths, and an optional
/// directory (`git -C`) that relative paths are resolved against.
#[derive(Default)]
pub(super) struct Outcome {
    pub paths: Vec<Word>,
    pub base: Option<Word>,
    /// The command reads the working directory when it is given no path.
    pub implicit_cwd: bool,
    /// No path may be a directory or a glob (`diff` would read every file).
    pub files_only: bool,
}

pub(super) type Fail = String;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Lead {
    /// Positionals are all paths.
    None,
    /// The first positional is a pattern, script or filter, not a path,
    /// unless one of the `unless` options supplied it.
    Pattern(&'static [&'static str]),
    /// Every positional is a literal; there are no paths.
    Literal,
}

pub(super) struct Spec {
    pub(super) short_flags: &'static str,
    pub(super) short_value: &'static str,
    pub(super) short_path: &'static str,
    pub(super) long_flags: &'static [&'static str],
    /// `--name value` or `--name=value`.
    pub(super) long_value: &'static [&'static str],
    pub(super) long_path: &'static [&'static str],
    /// `--name` or `--name=value`; never takes the next word.
    pub(super) long_opt: &'static [&'static str],
    /// `--name first second`: a literal name, then a literal value / a path.
    pub(super) long_pair_value: &'static [&'static str],
    pub(super) long_pair_path: &'static [&'static str],
    pub(super) digits: bool,
    pub(super) lead: Lead,
    pub(super) max_positional: Option<usize>,
    pub(super) implicit_cwd: bool,
    pub(super) files_only: bool,
}

pub(super) const NONE: Spec = Spec {
    short_flags: "",
    short_value: "",
    short_path: "",
    long_flags: &[],
    long_value: &[],
    long_path: &[],
    long_opt: &[],
    long_pair_value: &[],
    long_pair_path: &[],
    digits: false,
    lead: Lead::None,
    max_positional: None,
    implicit_cwd: false,
    files_only: false,
};

/// What `parse` collected from the argument list.
pub(super) struct Parsed {
    pub positionals: Vec<Word>,
    pub paths: Vec<Word>,
    /// `(option, value)` for every option that took a literal value.
    pub values: Vec<(String, Word)>,
    pub seen: Vec<String>,
}

impl Parsed {
    pub fn has(&self, names: &[&str]) -> bool {
        names.iter().any(|name| self.seen.iter().any(|s| s == name))
    }
}

fn next_word<'a>(args: &'a [Word], i: &mut usize, opt: &str) -> Result<&'a Word, Fail> {
    let word = args
        .get(*i)
        .ok_or_else(|| format!("missing_option_value: {opt}"))?;
    *i += 1;
    Ok(word)
}

fn parse(spec: &Spec, args: &[Word]) -> Result<Parsed, Fail> {
    let mut parsed = Parsed {
        positionals: Vec::new(),
        paths: Vec::new(),
        values: Vec::new(),
        seen: Vec::new(),
    };
    let (mut i, mut ended) = (0, false);
    while i < args.len() {
        let word = &args[i];
        i += 1;
        let text = word.text.as_str();
        if ended || !text.starts_with('-') || text == "-" {
            parsed.positionals.push(word.clone());
        } else if text == "--" {
            ended = true;
        } else if word.glob.is_some() {
            return Err(format!("glob_in_non_path: {text}"));
        } else if let Some(long) = text.strip_prefix("--") {
            parse_long(spec, long, args, &mut i, &mut parsed)?;
        } else if !(spec.digits && text[1..].chars().all(|c| c.is_ascii_digit())) {
            parse_short(spec, &text[1..], args, &mut i, &mut parsed)?;
        }
    }
    Ok(parsed)
}

fn parse_long(
    spec: &Spec,
    long: &str,
    args: &[Word],
    i: &mut usize,
    parsed: &mut Parsed,
) -> Result<(), Fail> {
    let (name, inline) = match long.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (long, None),
    };
    let key = format!("--{name}");
    let has = |list: &[&str]| list.contains(&key.as_str());
    if has(spec.long_flags) && inline.is_none() {
        // plain flag
    } else if has(spec.long_opt) {
        if let Some(value) = inline {
            parsed.values.push((key.clone(), Word::literal(value)));
        }
    } else if has(spec.long_value) || has(spec.long_path) {
        let value = match inline {
            Some(value) => Word::literal(value),
            None => next_word(args, i, &key)?.clone(),
        };
        if has(spec.long_path) {
            parsed.paths.push(value);
        } else {
            literal(&value)?;
            parsed.values.push((key.clone(), value));
        }
    } else if (has(spec.long_pair_value) || has(spec.long_pair_path)) && inline.is_none() {
        literal(next_word(args, i, &key)?)?;
        let second = next_word(args, i, &key)?.clone();
        if has(spec.long_pair_path) {
            parsed.paths.push(second);
        } else {
            literal(&second)?;
        }
    } else {
        return Err(format!("unsupported_option: --{long}"));
    }
    parsed.seen.push(key);
    Ok(())
}

fn parse_short(
    spec: &Spec,
    cluster: &str,
    args: &[Word],
    i: &mut usize,
    parsed: &mut Parsed,
) -> Result<(), Fail> {
    for (at, c) in cluster.char_indices() {
        parsed.seen.push(format!("-{c}"));
        if spec.short_flags.contains(c) {
            continue;
        }
        let is_path = spec.short_path.contains(c);
        if !is_path && !spec.short_value.contains(c) {
            return Err(format!("unsupported_option: -{c}"));
        }
        let rest = &cluster[at + c.len_utf8()..];
        let value = if rest.is_empty() {
            next_word(args, i, &format!("-{c}"))?.clone()
        } else {
            Word::literal(rest)
        };
        if is_path {
            parsed.paths.push(value);
        } else {
            literal(&value)?;
            parsed.values.push((format!("-{c}"), value));
        }
        return Ok(());
    }
    Ok(())
}

/// Applies the generic engine to `args` under `spec`.
fn run(spec: &Spec, args: &[Word]) -> Result<Outcome, Fail> {
    let mut parsed = parse(spec, args)?;
    let mut positionals = std::mem::take(&mut parsed.positionals);
    if let Lead::Pattern(unless) = spec.lead
        && !parsed.has(unless)
        && !positionals.is_empty()
    {
        literal(&positionals.remove(0))?;
    }
    if spec
        .max_positional
        .is_some_and(|max| positionals.len() > max)
    {
        return Err("too_many_arguments".to_owned());
    }
    if spec.lead == Lead::Literal {
        for word in &positionals {
            literal(word)?;
        }
        positionals.clear();
    }
    let mut paths = parsed.paths;
    paths.append(&mut positionals);
    Ok(Outcome {
        implicit_cwd: spec.implicit_cwd && paths.is_empty(),
        paths,
        base: None,
        files_only: spec.files_only,
    })
}

/// True for the names this module has a rule for.
pub(super) fn known(name: &str) -> bool {
    matches!(
        name,
        "echo" | "true" | "false" | "find" | "git" | "sed" | "jq"
    ) || spec_for(name).is_some()
}

/// True when `name args...` reads or lists below a folder operand (or the
/// working directory) rather than only the paths it names: what such a
/// command touches is not checked here, so only a sandbox that denies
/// sensitive names itself backs its proof. `ls` counts only when it
/// recurses; listing one folder shows names the root's listing shows too.
pub(super) fn walks_folders(name: &str, args: &[Word]) -> bool {
    match name {
        "rg" | "find" | "tree" | "du" | "git" => true,
        "ls" => args.iter().any(|word| {
            let text = word.text.as_str();
            text == "--recursive"
                || (text.starts_with('-') && !text.starts_with("--") && text.contains('R'))
        }),
        _ => false,
    }
}

/// `rg` honours `!` whitelist rules in `.ignore`, `.rgignore` and
/// `.gitignore` files, and a whitelisted path is searched even when hidden
/// (`!.git/` prints `.git/config`). Only `--no-ignore` turns them all off.
fn rg(args: &[Word]) -> Result<Outcome, Fail> {
    let spec = spec_for("rg").ok_or_else(|| "unknown_command: rg".to_owned())?;
    if !parse(&spec, args)?.has(&["--no-ignore"]) {
        return Err("rg_without_no_ignore".to_owned());
    }
    run(&spec, args)
}

/// Judges `name args...`: the confined words on success, the reason if the
/// invocation is not provably read-only.
pub(super) fn apply(name: &str, args: &[Word]) -> Result<Outcome, Fail> {
    match name {
        "echo" | "true" | "false" => {
            for word in args {
                literal(word)?;
            }
            Ok(Outcome::default())
        }
        "find" => rules_special::find(args),
        "git" => rules_git::git(args),
        "sed" => rules_special::sed(parse(&SED, args)?),
        "jq" => rules_special::jq(parse(&JQ, args)?),
        "rg" => rg(args),
        _ => match spec_for(name) {
            Some(spec) => run(&spec, args),
            None => Err(format!("unknown_command: {name}")),
        },
    }
}
