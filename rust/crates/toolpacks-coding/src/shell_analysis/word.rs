//! Literal-word extraction. A shell word is accepted only when its value is
//! known without running the shell: plain characters, single quotes, double
//! quotes with no `$` or backtick, and backslash escapes. Every expansion
//! (variable, command substitution, arithmetic, brace, tilde) is refused.

/// A word after quote removal. `glob` is the byte index in `text` of the
/// first unquoted glob character (`*`, `?`, `[`); quoted ones are literal.
#[derive(Clone, Debug)]
pub(crate) struct Word {
    pub text: String,
    pub glob: Option<usize>,
}

impl Word {
    pub fn literal(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            glob: None,
        }
    }
}

fn syntax(kind: &str) -> String {
    format!("syntax: {kind}")
}

/// Value of the double-quoted part that starts after the opening quote.
fn double_quoted(chars: &mut std::str::Chars<'_>, out: &mut String) -> Result<(), String> {
    loop {
        match chars.next() {
            Some('"') => return Ok(()),
            Some('$') => return Err(syntax("expansion")),
            Some('`') => return Err(syntax("command_substitution")),
            Some('\\') => match chars.next() {
                Some('\n') | None => return Err(syntax("line_continuation")),
                Some(c @ ('$' | '`' | '"' | '\\')) => out.push(c),
                Some(c) => {
                    out.push('\\');
                    out.push(c);
                }
            },
            Some(c) => out.push(c),
            None => return Err(syntax("unterminated_quote")),
        }
    }
}

/// Extracts the literal value of one raw word, or the reason it is not one.
pub(super) fn lex(raw: &str) -> Result<Word, String> {
    let mut out = String::new();
    let mut glob = None;
    let mut chars = raw.chars();
    // Last character read outside quotes; a `~` after `=` or `:` is expanded
    // by bash in some contexts, so it counts like a leading one.
    let mut prev: Option<char> = None;
    let mut first = true;
    while let Some(c) = chars.next() {
        let at_start = first;
        first = false;
        let mut unquoted = None;
        match c {
            '\'' => loop {
                match chars.next() {
                    Some('\'') => break,
                    Some(c) => out.push(c),
                    None => return Err(syntax("unterminated_quote")),
                }
            },
            '"' => double_quoted(&mut chars, &mut out)?,
            '\\' => match chars.next() {
                Some('\n') | None => return Err(syntax("line_continuation")),
                Some(c) => out.push(c),
            },
            '$' => return Err(syntax("expansion")),
            '`' => return Err(syntax("command_substitution")),
            '{' => return Err(syntax("brace_expansion")),
            '~' if at_start || matches!(prev, Some('=' | ':')) => return Err(syntax("tilde")),
            '*' | '?' | '[' => {
                glob.get_or_insert(out.len());
                out.push(c);
                unquoted = Some(c);
            }
            '(' | ')' | '|' | '&' | ';' | '<' | '>' | ' ' | '\t' | '\n' => {
                return Err(syntax("operator_in_word"));
            }
            c => {
                out.push(c);
                unquoted = Some(c);
            }
        }
        prev = unquoted;
    }
    Ok(Word { text: out, glob })
}

/// A word that must not be a glob (patterns, option values, names).
pub(super) fn literal(word: &Word) -> Result<&str, String> {
    match word.glob {
        Some(_) => Err(format!("glob_in_non_path: {}", word.text)),
        None => Ok(&word.text),
    }
}
