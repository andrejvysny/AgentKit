//! `git` rules. Git accepts unique abbreviations of long options and merges
//! short flags into clusters, so a denylist by prefix cannot be complete.
//! Each subcommand therefore has an allowlist: exact long names and listed
//! short characters; any other option, abbreviation included, is refused.

use super::rules::{Fail, Outcome};
use super::word::{Word, literal};

/// Short options that read a file, write a file or run a program.
const DENIED_SHORT: &str = "OfXoS";

/// Long options that write a file, run a program or read outside the
/// workspace. An argument that equals, extends or abbreviates one is denied.
const DENIED_LONG: &[&str] = &[
    "--output",
    "--ext-diff",
    "--textconv",
    "--exec",
    "--no-index",
    "--contents",
    "--exclude-from",
    "--exclude-per-directory",
    "--open-files-in-pager",
    "--filters",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--ignore-revs-file",
    "--file",
    "--config",
    "--paginate",
    "--pager",
    "--show-signature",
];

struct GitSpec {
    /// Short flags without a value.
    flags: &'static str,
    /// Short options whose value is the rest of the cluster or the next word.
    value: &'static str,
    /// Short options with an optional value attached in the same word.
    attached: &'static str,
    long_flags: &'static [&'static [&'static str]],
    /// `--name` or `--name=value`.
    long_values: &'static [&'static [&'static str]],
}

const DIFF_FLAGS: &[&str] = &[
    "--patch",
    "--no-patch",
    "--raw",
    "--numstat",
    "--shortstat",
    "--name-only",
    "--name-status",
    "--summary",
    "--minimal",
    "--patience",
    "--histogram",
    "--no-color",
    "--full-index",
    "--check",
    "--ignore-all-space",
    "--ignore-space-change",
    "--ignore-space-at-eol",
    "--ignore-blank-lines",
    "--no-renames",
    "--text",
];

const DIFF_VALUES: &[&str] = &[
    "--stat",
    "--color",
    "--word-diff",
    "--abbrev",
    "--unified",
    "--diff-filter",
    "--find-renames",
    "--dirstat",
];

const WALK_FLAGS: &[&str] = &[
    "--oneline",
    "--graph",
    "--no-decorate",
    "--all",
    "--branches",
    "--tags",
    "--remotes",
    "--merges",
    "--no-merges",
    "--first-parent",
    "--reverse",
    "--topo-order",
    "--date-order",
    "--author-date-order",
    "--abbrev-commit",
    "--no-abbrev-commit",
    "--follow",
    "--source",
    "--left-right",
    "--cherry-pick",
    "--cherry-mark",
    "--cherry",
    "--boundary",
    "--full-history",
    "--simplify-by-decoration",
    "--ancestry-path",
    "--parents",
    "--children",
    "--regexp-ignore-case",
    "--extended-regexp",
    "--fixed-strings",
    "--perl-regexp",
    "--invert-grep",
    "--all-match",
    "--sparse",
    "--dense",
];

const WALK_VALUES: &[&str] = &[
    "--max-count",
    "--skip",
    "--since",
    "--until",
    "--after",
    "--before",
    "--author",
    "--committer",
    "--grep",
    "--format",
    "--pretty",
    "--date",
    "--min-parents",
    "--max-parents",
    "--decorate",
    "--no-walk",
];

const STATUS: GitSpec = GitSpec {
    flags: "sbvz",
    value: "",
    attached: "u",
    long_flags: &[&[
        "--short",
        "--branch",
        "--long",
        "--verbose",
        "--show-stash",
        "--ahead-behind",
        "--no-ahead-behind",
        "--renames",
        "--no-renames",
    ]],
    long_values: &[&[
        "--porcelain",
        "--untracked-files",
        "--ignored",
        "--ignore-submodules",
    ]],
};

const LOG: GitSpec = GitSpec {
    flags: "pusczrtmwabiEFPR",
    value: "n",
    attached: "MCUl",
    long_flags: &[WALK_FLAGS, DIFF_FLAGS],
    long_values: &[WALK_VALUES, DIFF_VALUES],
};

const DIFF: GitSpec = GitSpec {
    flags: "pusczrtmwabR",
    value: "",
    attached: "MCUl",
    long_flags: &[
        DIFF_FLAGS,
        &["--cached", "--staged", "--exit-code", "--quiet"],
    ],
    long_values: &[DIFF_VALUES],
};

const BLAME: GitSpec = GitSpec {
    flags: "ewpsltnb",
    value: "L",
    attached: "MC",
    long_flags: &[&[
        "--porcelain",
        "--line-porcelain",
        "--incremental",
        "--show-email",
        "--show-name",
        "--show-number",
        "--root",
        "--reverse",
        "--first-parent",
        "--minimal",
    ]],
    long_values: &[&["--abbrev", "--date"]],
};

const LS_FILES: GitSpec = GitSpec {
    flags: "cdmskzutv",
    value: "",
    attached: "",
    long_flags: &[&[
        "--cached",
        "--deleted",
        "--modified",
        "--stage",
        "--unmerged",
        "--killed",
        "--full-name",
        "--deduplicate",
        "--eol",
    ]],
    long_values: &[&["--abbrev"]],
};

const REV_PARSE: GitSpec = GitSpec {
    flags: "q",
    value: "",
    attached: "",
    long_flags: &[&[
        "--show-toplevel",
        "--show-prefix",
        "--show-cdup",
        "--is-inside-work-tree",
        "--is-inside-git-dir",
        "--is-bare-repository",
        "--verify",
        "--quiet",
        "--symbolic",
        "--symbolic-full-name",
        "--full",
    ]],
    long_values: &[&["--abbrev-ref", "--short"]],
};

const DESCRIBE: GitSpec = GitSpec {
    flags: "",
    value: "",
    attached: "",
    long_flags: &[&[
        "--tags",
        "--all",
        "--long",
        "--always",
        "--first-parent",
        "--exact-match",
        "--contains",
    ]],
    long_values: &[&[
        "--abbrev",
        "--dirty",
        "--broken",
        "--match",
        "--exclude",
        "--candidates",
    ]],
};

const SHORTLOG: GitSpec = GitSpec {
    flags: "snec",
    value: "",
    attached: "w",
    long_flags: &[&[
        "--summary",
        "--numbered",
        "--email",
        "--committer",
        "--all",
        "--merges",
        "--no-merges",
        "--first-parent",
    ]],
    long_values: &[&[
        "--group", "--since", "--until", "--after", "--before", "--author", "--format",
    ]],
};

/// `git grep` searches tracked files only: `--untracked`, `--no-index`,
/// `-f` and `-O` are not listed.
const GREP: GitSpec = GitSpec {
    flags: "aEFGPiIvwhHnlLcqzpWb",
    value: "eABCm",
    attached: "",
    long_flags: &[&[
        "--cached",
        "--text",
        "--ignore-case",
        "--word-regexp",
        "--invert-match",
        "--line-number",
        "--column",
        "--count",
        "--files-with-matches",
        "--name-only",
        "--files-without-match",
        "--full-name",
        "--extended-regexp",
        "--basic-regexp",
        "--fixed-strings",
        "--perl-regexp",
        "--null",
        "--break",
        "--heading",
        "--show-function",
        "--function-context",
        "--quiet",
        "--and",
        "--or",
        "--not",
        "--all-match",
        "--no-color",
    ]],
    long_values: &[&[
        "--color",
        "--max-depth",
        "--threads",
        "--max-count",
        "--after-context",
        "--before-context",
        "--context",
    ]],
};

const CAT_FILE: GitSpec = GitSpec {
    flags: "ptse",
    value: "",
    attached: "",
    long_flags: &[],
    long_values: &[],
};

fn spec_for(sub: &str) -> Option<&'static GitSpec> {
    Some(match sub {
        "status" => &STATUS,
        "log" | "show" => &LOG,
        "diff" => &DIFF,
        "blame" => &BLAME,
        "ls-files" => &LS_FILES,
        "rev-parse" => &REV_PARSE,
        "describe" => &DESCRIBE,
        "shortlog" => &SHORTLOG,
        "grep" => &GREP,
        "cat-file" => &CAT_FILE,
        _ => return None,
    })
}

/// Pathspec magic (`:(top)`, `:/`, `:!x`) and `:path` index revisions can
/// name files the lexical path checks never see.
fn refuse_magic(word: &Word) -> Result<(), Fail> {
    if word.text.starts_with(':') || word.text.contains(":(") {
        return Err(format!("git_pathspec_magic: {}", word.text));
    }
    Ok(())
}

/// A revision or pathspec word must not name a secret, nor leave the root
/// (outside a repository `git diff a b` compares plain files).
fn plain_arg(word: &Word, out: &mut Outcome) -> Result<(), Fail> {
    let text = literal(word)?;
    if text
        .split(['/', ':'])
        .any(crate::paths::is_sensitive_segment)
    {
        return Err(format!("sensitive_path: {text}"));
    }
    if text.starts_with('/') || text.split('/').any(|s| s == ".." || s == ".") {
        out.paths.push(word.clone());
    }
    Ok(())
}

fn denied_long(key: &str) -> bool {
    DENIED_LONG
        .iter()
        .any(|denied| key.starts_with(denied) || denied.starts_with(key))
}

fn long_option(sub: &str, spec: &GitSpec, text: &str) -> Result<(), Fail> {
    let body = &text[2..];
    let (name, value) = match body.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (body, None),
    };
    let key = format!("--{name}");
    let has = |groups: &[&[&str]]| groups.iter().any(|g| g.contains(&key.as_str()));
    if has(spec.long_flags) && value.is_none() {
        return Ok(());
    }
    if has(spec.long_values) {
        // `%G?` and friends (also `%+G?`, `%-G?`, `% G?`) make git run gpg to
        // verify a signature. Without `=`, `shortlog` takes the next word as
        // the format, which the plain-argument path never inspects.
        if matches!(name, "format" | "pretty") && value.is_none_or(runs_gpg) {
            return Err(format!("denied_option: git {sub} {text}"));
        }
        return Ok(());
    }
    if denied_long(&key) {
        return Err(format!("denied_option: git {sub} {text}"));
    }
    Err(format!("unsupported_git_option: git {sub} {text}"))
}

/// A pretty format with a signature placeholder: `%G`, optionally after one
/// of git's `+`, `-` or space modifiers.
fn runs_gpg(format: &str) -> bool {
    format.match_indices('%').any(|(at, _)| {
        let rest = &format.as_bytes()[at + 1..];
        matches!(rest, [b'G', ..] | [b'+' | b'-' | b' ', b'G', ..])
    })
}

fn short_cluster(
    sub: &str,
    spec: &GitSpec,
    cluster: &str,
    rest: &[Word],
    i: &mut usize,
) -> Result<(), Fail> {
    for (at, c) in cluster.char_indices() {
        if DENIED_SHORT.contains(c) {
            return Err(format!("denied_option: git {sub} -{c}"));
        }
        if c.is_ascii_digit() || spec.flags.contains(c) {
            continue;
        }
        if spec.attached.contains(c) {
            return Ok(());
        }
        if spec.value.contains(c) {
            if cluster[at + c.len_utf8()..].is_empty() {
                let value = rest
                    .get(*i)
                    .ok_or_else(|| format!("missing_option_value: -{c}"))?;
                refuse_magic(value)?;
                literal(value)?;
                *i += 1;
            }
            return Ok(());
        }
        return Err(format!("unsupported_git_option: git {sub} -{c}"));
    }
    Ok(())
}

/// Judges the words after an inspecting subcommand.
fn inspect(sub: &str, spec: &GitSpec, rest: &[Word], out: &mut Outcome) -> Result<(), Fail> {
    let mut after_dashes = false;
    let mut i = 0;
    while let Some(word) = rest.get(i) {
        i += 1;
        refuse_magic(word)?;
        let text = word.text.as_str();
        if after_dashes {
            out.paths.push(word.clone());
        } else if text == "--" {
            after_dashes = true;
        } else if text.starts_with("--") {
            literal(word)?;
            long_option(sub, spec, text)?;
        } else if text.len() > 1 && text.starts_with('-') {
            literal(word)?;
            short_cluster(sub, spec, &text[1..], rest, &mut i)?;
        } else {
            plain_arg(word, out)?;
        }
    }
    Ok(())
}

pub(super) fn git(args: &[Word]) -> Result<Outcome, Fail> {
    // A signature placeholder anywhere: formats also come as separate words
    // (`shortlog --format X`) and through other options
    // (`shortlog --group=format:%GS`).
    if let Some(word) = args.iter().find(|word| runs_gpg(&word.text)) {
        return Err(format!("denied_option: git {}", word.text));
    }
    let mut out = Outcome::default();
    let mut i = 0;
    while let Some(word) = args.get(i) {
        match word.text.as_str() {
            "--no-pager" => i += 1,
            "-C" if out.base.is_none() => {
                let dir = args.get(i + 1).ok_or("missing_option_value: -C")?;
                out.base = Some(dir.clone());
                i += 2;
            }
            text if text.starts_with('-') => return Err(format!("unsupported_git_global: {text}")),
            _ => break,
        }
    }
    let sub = args.get(i).ok_or("git_no_subcommand")?;
    let rest = &args[i + 1..];
    let sub = literal(sub)?;
    if let Some(spec) = spec_for(sub) {
        inspect(sub, spec, rest, &mut out)?;
        return Ok(out);
    }
    for word in rest {
        refuse_magic(word)?;
    }
    match sub {
        "branch" => branch(rest, &mut out)?,
        "tag" => tag(rest, &mut out)?,
        // `-v` prints remote URLs, which may embed credentials.
        "remote" if rest.is_empty() => {}
        "remote" => return Err("unsupported_option: git remote".to_owned()),
        _ => return Err(format!("unknown_git_subcommand: {sub}")),
    }
    Ok(out)
}

fn branch(rest: &[Word], out: &mut Outcome) -> Result<(), Fail> {
    let mut i = 0;
    while let Some(word) = rest.get(i) {
        i += 1;
        match word.text.as_str() {
            "--list" | "-a" | "-r" | "-v" | "-vv" | "--show-current" => {}
            "--contains" => {
                let rev = rest.get(i).ok_or("missing_option_value: --contains")?;
                plain_arg(rev, out)?;
                i += 1;
            }
            other => return Err(format!("unsupported_option: git branch {other}")),
        }
    }
    Ok(())
}

fn tag(rest: &[Word], out: &mut Outcome) -> Result<(), Fail> {
    let Some((first, patterns)) = rest.split_first() else {
        return Ok(());
    };
    if !matches!(first.text.as_str(), "-l" | "--list") {
        return Err(format!("unsupported_option: git tag {}", first.text));
    }
    for pattern in patterns {
        if pattern.text.starts_with('-') {
            return Err(format!("unsupported_option: git tag {}", pattern.text));
        }
        plain_arg(pattern, out)?;
    }
    Ok(())
}
