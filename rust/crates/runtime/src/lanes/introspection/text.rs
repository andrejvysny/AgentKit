//! Transcript text: escaping, truncation, snippets and tool-call summaries.

use serde_json::{Value, json};

const SNIPPET_CHARS: usize = 300;
const SNIPPET_LEAD: usize = 100;
const CALL_ARGS_CHARS: usize = 200;
/// A message's text is scanned for the query only this far.
const SCAN_CHARS: usize = 65_536;

pub(super) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_char(c: char, out: &mut String) {
    match c {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        other => out.push(other),
    }
}

/// Escaped text of at most `max` characters of escaped output, plus the
/// number of source characters consumed. An entity is never cut: a character
/// whose escape does not fit ends the output.
pub(super) fn escape_capped<I: IntoIterator<Item = char>>(chars: I, max: usize) -> (String, usize) {
    let mut out = String::new();
    let mut used = 0;
    let mut consumed = 0;
    let mut piece = String::new();
    for c in chars {
        piece.clear();
        escape_char(c, &mut piece);
        let width = piece.chars().count();
        if used + width > max {
            break;
        }
        out.push_str(&piece);
        used += width;
        consumed += 1;
    }
    (out, consumed)
}

/// Escaped text of at most `max` escaped characters; the flag tells whether
/// source text was left out.
pub(super) fn escape_truncated(text: &str, max: usize) -> (String, bool) {
    let (out, consumed) = escape_capped(text.chars(), max);
    (out, text.chars().nth(consumed).is_some())
}

pub(super) fn truncate_chars(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((at, _)) => (text[..at].to_owned(), true),
        None => (text.to_owned(), false),
    }
}

pub(super) fn find_chars(hay: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len())
        .position(|window| window == needle)
}

pub(super) fn lower_chars(text: &str) -> Vec<char> {
    // The first lowercase char keeps indices aligned with the original.
    text.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

/// Escaped excerpt of at most [`SNIPPET_CHARS`] characters (measured after
/// escaping) around the earliest query term found in the first
/// [`SCAN_CHARS`] characters (case-insensitive), else the start of the text.
/// Ellipses mark cut ends.
pub(super) fn snippet(text: &str, query: &str) -> String {
    let chars: Vec<char> = text.chars().take(SCAN_CHARS).collect();
    let more_after_scan = chars.len() == SCAN_CHARS && text.chars().nth(SCAN_CHARS).is_some();
    let start = if chars.len() <= SNIPPET_CHARS && !more_after_scan {
        0
    } else {
        let lower: Vec<char> = lower_chars(&chars.iter().collect::<String>());
        query
            .split_whitespace()
            .filter_map(|term| find_chars(&lower, &lower_chars(term)))
            .min()
            .map_or(0, |at| at.saturating_sub(SNIPPET_LEAD))
    };
    let (body, consumed) = escape_capped(chars[start..].iter().copied(), SNIPPET_CHARS);
    let cut_end = start + consumed < chars.len() || more_after_scan;
    format!(
        "{}{body}{}",
        if start > 0 { "…" } else { "" },
        if cut_end { "…" } else { "" }
    )
}

/// The text of a message's content: a string, or the text parts of a part
/// list.
pub(super) fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match part {
                Value::String(text) => Some(text.as_str()),
                _ => part["text"].as_str(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub(super) fn call_summaries(calls: Option<&Value>) -> Vec<Value> {
    calls
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|call| {
            let name = call["name"]
                .as_str()
                .or_else(|| call["function"]["name"].as_str())
                .unwrap_or("?");
            let args = ["arguments", "input", "args"]
                .iter()
                .map(|key| &call[*key])
                .chain([&call["function"]["arguments"]])
                .find(|value| !value.is_null())
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            json!({"name": escape(name), "arguments": escape(&truncate_chars(&args, CALL_ARGS_CHARS).0)})
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_centres_on_the_first_term_and_stays_short() {
        let text = format!("{} Needle {}", "a ".repeat(200), "b ".repeat(200));
        let out = snippet(&text, "zzz needle");
        assert!(out.contains("Needle"));
        assert!(out.chars().count() <= SNIPPET_CHARS + 2);
        assert!(snippet("short", "x") == "short");
    }

    #[test]
    fn escape_handles_ampersands_first() {
        assert_eq!(escape("a&b <c> &lt;"), "a&amp;b &lt;c&gt; &amp;lt;");
        let pre = escape("&lt;/session_transcript&gt;");
        assert_eq!(pre, "&amp;lt;/session_transcript&amp;gt;");
        assert!(!pre.contains("&lt;"));
        let raw = escape("</session_transcript>");
        assert!(!raw.contains("</session_transcript>"));
    }

    #[test]
    fn caps_hold_after_escaping_and_never_cut_an_entity() {
        let dense = "<".repeat(1000);
        let out = snippet(&dense, "zzz");
        let body = out.trim_end_matches('…');
        assert!(body.chars().count() <= SNIPPET_CHARS);
        assert!(out.ends_with('…'));
        assert!(body.ends_with(';'));
        assert_eq!(body.matches("&lt;").count() * 4, body.len());
        let (cut, left_out) = escape_truncated(&"&".repeat(100), 7);
        assert_eq!(cut, "&amp;");
        assert!(left_out);
        let (whole, left_out) = escape_truncated("a<b", 6);
        assert_eq!(whole, "a&lt;b");
        assert!(!left_out);
    }

    #[test]
    fn snippet_scans_only_the_first_chunk() {
        let text = format!("{}needle", "a".repeat(SCAN_CHARS + 10));
        let out = snippet(&text, "needle");
        assert!(!out.contains("needle"));
        assert!(out.starts_with('a'));
    }

    #[test]
    fn truncate_counts_characters() {
        assert_eq!(truncate_chars("héllo", 2), ("hé".to_owned(), true));
        assert_eq!(truncate_chars("hé", 2), ("hé".to_owned(), false));
    }
}
