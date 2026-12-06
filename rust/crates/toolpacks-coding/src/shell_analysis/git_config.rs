//! The repository config allowlist (ADR 0044 rule 10). Git runs programs
//! that many config keys name (`core.fsmonitor`, `diff.external`, `pager.*`,
//! `alias.*`, driver commands, `core.hooksPath`) or loads more config
//! (`include.path`), and new ones come with new releases, so a config is
//! accepted only when every key in it is listed here.
//!
//! The grammar is a strict subset of git's (`config.c`): a line is blank, a
//! comment, a section header alone, or one `key` or `key = value`. Anything
//! else is refused, a line ending in `\` (git joins the next line to the
//! value) included, so this parser never sees fewer keys than git does.

/// `section.key` names that only tune how git reads, prints and names
/// things; none names a program, a path or more config.
const ALLOWED: &[&str] = &[
    "core.repositoryformatversion",
    "core.filemode",
    "core.bare",
    "core.logallrefupdates",
    "core.ignorecase",
    "core.precomposeunicode",
    "core.symlinks",
    "core.autocrlf",
    "core.eol",
    "core.safecrlf",
    "core.quotepath",
    "core.abbrev",
    "user.name",
    "user.email",
    "init.defaultbranch",
    "pull.rebase",
    "pull.ff",
    "push.default",
    "push.autosetupremote",
    "fetch.prune",
    "merge.ff",
    "rebase.autostash",
    "color.ui",
    "color.diff",
    "color.status",
    "color.branch",
    "extensions.objectformat",
    "gc.auto",
    "index.version",
    "feature.manyfiles",
    "protocol.version",
];

/// Sections whose subsection (`[remote "origin"]`) is a free name.
const NAMED: &[(&str, &[&str])] = &[
    (
        "remote",
        &["url", "fetch", "pushurl", "push", "tagopt", "prune"],
    ),
    ("branch", &["remote", "merge", "rebase", "pushremote"]),
];

struct Section {
    name: String,
    /// `[name "sub"]` or the dotted `[name.sub]`.
    has_subsection: bool,
}

const SYNTAX: &str = "syntax";

/// Accepts `text` when every key in it is allowed; otherwise returns the
/// first refused key (`diff.external`, `diff.*.textconv`) or `syntax`.
#[cfg(test)]
pub(super) fn check(text: &str) -> Result<(), String> {
    scan(text).map(|_| ())
}

/// `check`, returning the raw value of the last `extensions.objectformat`
/// as this same tokenizer read it (what follows `=`, or empty without one).
pub(super) fn scan(text: &str) -> Result<Option<String>, String> {
    if text.contains('\0') {
        return Err(SYNTAX.to_owned());
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut section = None;
    let mut object_format = None;
    // git ends a line at `\n` only; `\r\n` is read as `\n`.
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.ends_with('\\') {
            return Err("continuation".to_owned());
        }
        let line = line.trim_start_matches([' ', '\t']);
        match line.bytes().next() {
            None | Some(b'#' | b';') => {}
            Some(b'[') => section = Some(header(&line[1..])?),
            Some(c) if c.is_ascii_alphabetic() => {
                if let Some(value) = key(section.as_ref(), line)? {
                    object_format = Some(value);
                }
            }
            Some(_) => return Err(SYNTAX.to_owned()),
        }
    }
    Ok(object_format)
}

fn blank_or_comment(rest: &str) -> bool {
    let rest = rest.trim_start_matches([' ', '\t']);
    rest.is_empty() || rest.starts_with(['#', ';'])
}

/// `name]` or `name "sub"]` after the `[`, then nothing but a comment.
fn header(text: &str) -> Result<Section, String> {
    let syntax = || SYNTAX.to_owned();
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.'))
        .ok_or_else(syntax)?;
    let (name, rest) = text.split_at(end);
    let (quoted, rest) = match rest.strip_prefix(']') {
        Some(rest) => (false, rest),
        None => {
            let body = rest.trim_start_matches([' ', '\t']);
            if body.len() == rest.len() {
                return Err(syntax());
            }
            let body = body.strip_prefix('"').ok_or_else(syntax)?;
            let close = closing_quote(body).ok_or_else(syntax)?;
            (
                true,
                body[close + 1..].strip_prefix(']').ok_or_else(syntax)?,
            )
        }
    };
    if name.is_empty() || !blank_or_comment(rest) {
        return Err(syntax());
    }
    let name = name.to_ascii_lowercase();
    let (base, dotted) = match name.split_once('.') {
        Some((base, _)) => (base.to_owned(), true),
        None => (name, false),
    };
    Ok(Section {
        name: base,
        has_subsection: quoted || dotted,
    })
}

/// Byte index of the quote that ends a subsection; `\` escapes any character.
fn closing_quote(body: &str) -> Option<usize> {
    let mut escaped = false;
    for (index, c) in body.char_indices() {
        match (escaped, c) {
            (true, _) => escaped = false,
            (false, '\\') => escaped = true,
            (false, '"') => return Some(index),
            _ => {}
        }
    }
    None
}

/// `key` or `key = value`; the value runs to the end of the line. Returns
/// the raw value of `extensions.objectformat`.
fn key(section: Option<&Section>, line: &str) -> Result<Option<String>, String> {
    let end = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(line.len());
    let (key, rest) = line.split_at(end);
    let rest = rest.trim_start_matches([' ', '\t']);
    let Some(section) = section.filter(|_| rest.is_empty() || rest.starts_with('=')) else {
        return Err(SYNTAX.to_owned());
    };
    let key = key.to_ascii_lowercase();
    let allowed = match NAMED.iter().find(|(name, _)| *name == section.name) {
        Some((_, keys)) => keys.contains(&key.as_str()),
        None => {
            !section.has_subsection && ALLOWED.contains(&format!("{}.{key}", section.name).as_str())
        }
    };
    if section.name == "extensions" && !section.has_subsection && key == "objectformat" {
        return Ok(Some(rest.strip_prefix('=').unwrap_or("").to_owned()));
    }
    match (allowed, section.has_subsection) {
        (true, _) => Ok(None),
        (false, true) => Err(format!("{}.*.{key}", section.name)),
        (false, false) => Err(format!("{}.{key}", section.name)),
    }
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn default_and_cloned_configs_pass() {
        for text in [
            "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\
             \tlogallrefupdates = true\n\tignorecase = true\n\tprecomposeunicode = true\n",
            "[remote \"origin\"]\n\turl = git@x:y.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\
             [branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n",
            "\u{feff}[Core]\r\n\tBare = false ; comment\r\n# only a comment\n\n[user]\n\tname = \"A; B\"\n",
            "[remote.origin]\n\turl = x\n[core]\n\tsymlinks\n",
        ] {
            assert_eq!(check(text), Ok(()), "{text}");
        }
    }

    #[test]
    fn every_unlisted_key_is_refused() {
        for (text, refused) in [
            ("[core]\n\tfsmonitor = /bin/x\n", "core.fsmonitor"),
            ("[core]\n\tpager = x\n", "core.pager"),
            ("[core]\n\thooksPath = h\n", "core.hookspath"),
            ("[core]\n\tworktree = /\n", "core.worktree"),
            ("[diff]\n\texternal = /bin/x\n", "diff.external"),
            ("[diff \"d\"]\n\ttextconv = x\n", "diff.*.textconv"),
            ("[include]\n\tpath = ../x\n", "include.path"),
            ("[includeIf \"gitdir:/\"]\n\tpath = x\n", "includeif.*.path"),
            ("[submodule \"s\"]\n\turl = x\n", "submodule.*.url"),
            ("[pretty]\n\tsig = %G?\n", "pretty.sig"),
            ("[log]\n\tshowSignature = true\n", "log.showsignature"),
            ("[alias]\n\tst = !x\n", "alias.st"),
            ("[core \"x\"]\n\tbare = false\n", "core.*.bare"),
            ("[core.x]\n\tbare = false\n", "core.*.bare"),
            ("[remote \"o\"]\n\tuploadpack = x\n", "remote.*.uploadpack"),
            ("[color \"diff\"]\n\tmeta = red\n", "color.*.meta"),
        ] {
            assert_eq!(check(text), Err(refused.to_owned()), "{text}");
        }
    }

    #[test]
    fn lines_git_reads_differently_are_refused() {
        for (text, reason) in [
            // git joins `[core]` to the value: `pager` lands in `[diff]`.
            (
                "[user]\n\tname = a \\\n[core]\n\tbare = x\n",
                "continuation",
            ),
            ("[user]\n\tname = a \\\r\n[core]\n", "continuation"),
            ("[core] pager = x\n", "syntax"),
            ("[core]bare = false\n", "syntax"),
            ("[remote\"o\"]\n", "syntax"),
            ("[remote \"o\"x]\n", "syntax"),
            ("[remote \"o]\n", "syntax"),
            ("[]\n", "syntax"),
            ("[ core]\n", "syntax"),
            ("bare = false\n", "syntax"),
            ("[core]\n\tbare # c\n", "syntax"),
            ("[core]\n\t-bare = x\n", "syntax"),
            ("[core]\n\x0bbare = x\n", "syntax"),
            ("[core]\n\tbare\r\r\n", "syntax"),
            ("[core]\n\tbare = a\0\n", "syntax"),
        ] {
            assert_eq!(check(text), Err(reason.to_owned()), "{text:?}");
        }
    }
}
