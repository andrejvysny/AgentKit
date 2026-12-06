//! Rules that need more than the option table: `find`, `sed`, `jq`.

use std::sync::LazyLock;

use regex::Regex;

use super::rules::{Fail, Outcome, Parsed};
use super::word::{Word, literal};

fn compiled(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static pattern compiles")
}

// ---------------------------------------------------------------- find

const FIND_FLAGS: &[&str] = &[
    "-print",
    "-print0",
    "-prune",
    "-depth",
    "-true",
    "-false",
    "-empty",
    "-readable",
    "-writable",
    "-executable",
    "-xdev",
    "-mount",
    "-nogroup",
    "-nouser",
    "-a",
    "-o",
    "-and",
    "-or",
    "-not",
    "!",
    "(",
    ")",
    ",",
];

const FIND_VALUES: &[&str] = &[
    "-name",
    "-iname",
    "-path",
    "-ipath",
    "-wholename",
    "-iwholename",
    "-regex",
    "-iregex",
    "-regextype",
    "-type",
    "-xtype",
    "-size",
    "-perm",
    "-user",
    "-group",
    "-uid",
    "-gid",
    "-links",
    "-inum",
    "-mtime",
    "-atime",
    "-ctime",
    "-mmin",
    "-amin",
    "-cmin",
    "-maxdepth",
    "-mindepth",
    "-lname",
    "-ilname",
    "-printf",
];

const FIND_PATH_VALUES: &[&str] = &["-newer", "-anewer", "-cnewer", "-samefile"];

fn starts_expression(text: &str) -> bool {
    text.starts_with('-') || matches!(text, "(" | "!" | "," | ")")
}

/// `find` with only tests and printing actions. `-exec`, `-delete`, `-fprint*`,
/// `-fls`, `-ok*` and anything unlisted (`-L`, `-follow`) are refused.
pub(super) fn find(args: &[Word]) -> Result<Outcome, Fail> {
    let mut i = 0;
    while args
        .get(i)
        .is_some_and(|w| matches!(w.text.as_str(), "-H" | "-P"))
    {
        i += 1;
    }
    let mut paths = Vec::new();
    while let Some(word) = args.get(i).filter(|w| !starts_expression(&w.text)) {
        paths.push(word.clone());
        i += 1;
    }
    while let Some(word) = args.get(i) {
        let text = literal(word)?;
        i += 1;
        if FIND_FLAGS.contains(&text) {
            continue;
        }
        let Some(value) = args.get(i) else {
            return Err(format!("unsupported_option: {text}"));
        };
        if FIND_VALUES.contains(&text) {
            literal(value)?;
        } else if FIND_PATH_VALUES.contains(&text) {
            paths.push(value.clone());
        } else {
            return Err(format!("unsupported_option: {text}"));
        }
        i += 1;
    }
    Ok(Outcome {
        implicit_cwd: paths.is_empty(),
        paths,
        ..Outcome::default()
    })
}

// ----------------------------------------------------------------- sed

/// Print-only scripts: a line, a range, a `/regex/`, or a block of `p`.
fn sed_script_ok(script: &str) -> bool {
    static PRINT: LazyLock<Regex> = LazyLock::new(|| {
        compiled(r"\A(?:(?:[0-9]+(?:,[0-9]+)?|\$)?p|/[^/\n\r]*/p|[0-9]+(?:,[0-9]+)?\{p\})\z")
    });
    PRINT.is_match(script)
}

/// `sed` limited to `-n -E -r -e` and print-only scripts: no `w`, `e` or `s`.
pub(super) fn sed(parsed: Parsed) -> Result<Outcome, Fail> {
    let mut positionals = parsed.positionals;
    let mut scripts: Vec<String> = parsed
        .values
        .iter()
        .filter(|(opt, _)| opt == "-e")
        .map(|(_, w)| w.text.clone())
        .collect();
    if scripts.is_empty() {
        if positionals.is_empty() {
            return Err("sed_no_script".to_owned());
        }
        scripts.push(literal(&positionals.remove(0))?.to_owned());
    }
    if let Some(bad) = scripts.iter().find(|s| !sed_script_ok(s)) {
        return Err(format!("sed_script: {bad}"));
    }
    Ok(Outcome {
        paths: positionals,
        ..Outcome::default()
    })
}

// ------------------------------------------------------------------ jq

/// `jq` reads the environment and loads modules from its own search path;
/// neither is a read of the workspace, so a filter naming them is refused.
pub(super) fn jq(parsed: Parsed) -> Result<Outcome, Fail> {
    static FORBIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        compiled(r"\b(?:env|ENV|import|include|modulemeta|get_search_list|input_filename)\b")
    });
    if parsed.has(&["-f", "--from-file"]) {
        // The filter lives in a file; its text is not visible here.
        return Err("jq_filter_file".to_owned());
    }
    let mut positionals = parsed.positionals;
    if positionals.is_empty() {
        return Err("jq_no_filter".to_owned());
    }
    let filter = literal(&positionals.remove(0))?.to_owned();
    if FORBIDDEN.is_match(&filter) {
        return Err(format!("jq_filter: {filter}"));
    }
    let mut paths = parsed.paths;
    paths.append(&mut positionals);
    Ok(Outcome {
        paths,
        ..Outcome::default()
    })
}
