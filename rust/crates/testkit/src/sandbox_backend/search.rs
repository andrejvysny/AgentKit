//! `find` and `search` of the fake guest, over its file map. They follow
//! the guest's shapes (paths below the root, `path:line:text`, sorted by
//! path for `search`, newest first for `find`, `.git` left out) with a
//! smaller language:
//!
//! - globs know `*` and `?` (not across `/`), `**` (across `/`) and
//!   `[...]` classes; a glob without `/` matches the file name, one with
//!   `/` the path below the searched directory; an unclosed `[` is an
//!   invalid pattern;
//! - a search pattern is matched literally (a real guest reads it as a
//!   regular expression; the conformance suite uses plain words), and an
//!   unbalanced `(` or `[` is an invalid pattern, as ripgrep says;
//! - types are `rust`, `py`, `js`, `ts`, `md`, `txt` and `json`; other
//!   names are invalid;
//! - context lines and multiline matches are not modelled, nor are
//!   ignore files (the fake has none).

use agentkit_workspaces::{
    FIND_MAX_RESULTS, FindFiles, FoundFiles, RelPath, SEARCH_MAX_BYTES, SearchFiles, SearchMode,
    SearchOutput, SearchStatus,
};

use super::volume::{File, Volume};

/// The files below `dir`, as (path below the root, path below `dir`).
fn below<'a>(tree: &'a Volume, dir: &RelPath) -> Vec<(&'a str, &'a str, &'a File)> {
    tree.files()
        .filter_map(|(path, file)| {
            let rest = if dir.is_root() {
                Some(path)
            } else {
                path.strip_prefix(dir.as_str())
                    .and_then(|rest| rest.strip_prefix('/'))
            }?;
            let in_git = path.split('/').any(|part| part == ".git");
            (!in_git).then_some((path, rest, file))
        })
        .collect()
}

/// `find` over `tree`.
pub(super) fn find(tree: &Volume, req: &FindFiles) -> FoundFiles {
    let Some(glob) = Glob::parse(&req.pattern) else {
        return FoundFiles {
            status: SearchStatus::InvalidPattern,
            paths: Vec::new(),
            truncated: false,
        };
    };
    let mut hits: Vec<(&str, &File)> = below(tree, &req.path)
        .into_iter()
        .filter(|(_, rest, _)| glob.matches_path(rest))
        .map(|(path, _, file)| (path, file))
        .collect();
    hits.sort_by(|a, b| b.1.mtime_ms.cmp(&a.1.mtime_ms).then(a.0.cmp(b.0)));
    let max = req.max_results.min(FIND_MAX_RESULTS) as usize;
    let truncated = hits.len() > max;
    let paths: Vec<RelPath> = hits
        .into_iter()
        .take(max)
        .map(|(path, _)| RelPath::parse(path).expect("stored paths are valid"))
        .collect();
    FoundFiles {
        status: if paths.is_empty() && !truncated {
            SearchStatus::NoMatch
        } else {
            SearchStatus::Matched
        },
        paths,
        truncated,
    }
}

fn invalid(message: &str) -> SearchOutput {
    SearchOutput {
        status: SearchStatus::InvalidPattern,
        output: message.as_bytes().to_vec(),
        truncated: false,
    }
}

fn type_globs(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "rust" => &["*.rs"],
        "py" => &["*.py", "*.pyi"],
        "js" => &["*.js", "*.mjs", "*.cjs", "*.jsx"],
        "ts" => &["*.ts", "*.tsx", "*.mts", "*.cts"],
        "md" => &["*.md", "*.markdown"],
        "txt" => &["*.txt"],
        "json" => &["*.json"],
        _ => return None,
    })
}

fn balanced(pattern: &str) -> bool {
    let (mut parens, mut brackets) = (0i64, 0i64);
    let mut escaped = false;
    for c in pattern.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '(' => parens += 1,
            ')' => parens -= 1,
            '[' => brackets += 1,
            ']' if brackets > 0 => brackets -= 1,
            _ => {}
        }
        if parens < 0 {
            return false;
        }
    }
    parens == 0 && brackets == 0 && !escaped
}

/// `search` over `tree`.
pub(super) fn search(tree: &Volume, req: &SearchFiles) -> SearchOutput {
    if !balanced(&req.pattern) {
        return invalid("regex parse error");
    }
    let glob = match req.glob.as_deref().map(Glob::parse) {
        Some(None) => return invalid("error parsing glob"),
        Some(Some(glob)) => Some(glob),
        None => None,
    };
    let types: Option<Vec<Glob>> = match req.file_type.as_deref() {
        Some(name) => match type_globs(name) {
            Some(globs) => Some(globs.iter().filter_map(|g| Glob::parse(g)).collect()),
            None => return invalid("unrecognized file type"),
        },
        None => None,
    };
    let fold = |text: &str| {
        if req.case_insensitive {
            text.to_lowercase()
        } else {
            text.to_owned()
        }
    };
    let needle = fold(&req.pattern);
    let mut lines: Vec<String> = Vec::new();
    for (path, rest, file) in below(tree, &req.path) {
        if glob.as_ref().is_some_and(|glob| !glob.matches_path(rest)) {
            continue;
        }
        if types
            .as_ref()
            .is_some_and(|types| !types.iter().any(|glob| glob.matches_path(rest)))
        {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&file.bytes) else {
            continue;
        };
        let hits: Vec<(usize, &str)> = text
            .lines()
            .enumerate()
            .filter(|(_, line)| fold(line).contains(&needle))
            .collect();
        if hits.is_empty() {
            continue;
        }
        match req.mode {
            SearchMode::FilesWithMatches => lines.push(path.to_owned()),
            SearchMode::Count => lines.push(format!("{path}:{}", hits.len())),
            SearchMode::Content => {
                for (index, line) in hits {
                    lines.push(if req.line_numbers {
                        format!("{path}:{}:{line}", index + 1)
                    } else {
                        format!("{path}:{line}")
                    });
                }
            }
        }
    }
    let status = if lines.is_empty() {
        SearchStatus::NoMatch
    } else {
        SearchStatus::Matched
    };
    let max_bytes = req.max_bytes.min(SEARCH_MAX_BYTES);
    let mut output = Vec::new();
    let mut truncated = false;
    let skip = usize::try_from(req.offset).unwrap_or(usize::MAX);
    for (kept, line) in lines.into_iter().skip(skip).enumerate() {
        if req.head_limit.is_some_and(|limit| kept as u64 >= limit)
            || (output.len() + line.len() + 1) as u64 > max_bytes
        {
            truncated = true;
            break;
        }
        output.extend_from_slice(line.as_bytes());
        output.push(b'\n');
    }
    SearchOutput {
        status,
        output,
        truncated,
    }
}

/// A small glob: `*`, `?`, `**`, `[...]`.
pub(super) struct Glob {
    parts: Vec<Part>,
    /// The glob has a `/`: match the whole path, not the file name.
    anchored: bool,
}

enum Part {
    Literal(char),
    Any,
    Star,
    DoubleStar,
    Class { negated: bool, chars: Vec<char> },
}

impl Glob {
    /// `None` for an unclosed `[`.
    pub(super) fn parse(text: &str) -> Option<Glob> {
        let mut parts = Vec::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '*' if chars.peek() == Some(&'*') => {
                    chars.next();
                    if chars.peek() == Some(&'/') {
                        chars.next();
                    }
                    parts.push(Part::DoubleStar);
                }
                '*' => parts.push(Part::Star),
                '?' => parts.push(Part::Any),
                '[' => {
                    let negated = matches!(chars.peek(), Some('!' | '^'));
                    if negated {
                        chars.next();
                    }
                    let mut set = Vec::new();
                    loop {
                        match chars.next()? {
                            ']' if !set.is_empty() => break,
                            c => set.push(c),
                        }
                    }
                    parts.push(Part::Class {
                        negated,
                        chars: set,
                    });
                }
                '\\' => parts.push(Part::Literal(chars.next()?)),
                c => parts.push(Part::Literal(c)),
            }
        }
        Some(Glob {
            parts,
            anchored: text.contains('/'),
        })
    }

    /// Match `path` (below the searched directory).
    pub(super) fn matches_path(&self, path: &str) -> bool {
        let subject = if self.anchored {
            path
        } else {
            path.rsplit('/').next().unwrap_or(path)
        };
        let text: Vec<char> = subject.chars().collect();
        matches(&self.parts, &text)
    }
}

fn matches(parts: &[Part], text: &[char]) -> bool {
    let Some((first, rest)) = parts.split_first() else {
        return text.is_empty();
    };
    match first {
        Part::DoubleStar => (0..=text.len()).any(|at| matches(rest, &text[at..])),
        Part::Star => {
            let end = text.iter().position(|c| *c == '/').unwrap_or(text.len());
            (0..=end).any(|at| matches(rest, &text[at..]))
        }
        Part::Any => text
            .split_first()
            .is_some_and(|(c, tail)| *c != '/' && matches(rest, tail)),
        Part::Literal(want) => text
            .split_first()
            .is_some_and(|(c, tail)| c == want && matches(rest, tail)),
        Part::Class { negated, chars } => text.split_first().is_some_and(|(c, tail)| {
            *c != '/' && class_has(chars, *c) != *negated && matches(rest, tail)
        }),
    }
}

fn class_has(set: &[char], c: char) -> bool {
    let mut index = 0;
    while index < set.len() {
        if index + 2 < set.len() && set[index + 1] == '-' {
            if (set[index]..=set[index + 2]).contains(&c) {
                return true;
            }
            index += 3;
        } else {
            if set[index] == c {
                return true;
            }
            index += 1;
        }
    }
    false
}
