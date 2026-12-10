//! Git's C-style path quoting: `"a/caf\303\251"` with `\a \b \t \n \v \f
//! \r \" \\` and three-digit octal escapes. Paths are unquoted before any
//! rule runs, so an escape cannot hide a refused name.

/// The quoted string at the start of `text` (which starts with `"`):
/// its bytes, and what follows the closing quote. `None` for a malformed
/// quote.
pub(super) fn unquote_prefix(text: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut rest = text.strip_prefix(b"\"")?;
    let mut out = Vec::new();
    loop {
        let (&byte, tail) = rest.split_first()?;
        rest = tail;
        match byte {
            b'"' => return Some((out, rest)),
            b'\\' => {
                let (&escape, tail) = rest.split_first()?;
                rest = tail;
                let decoded = match escape {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'0'..=b'3' => {
                        let digits = [escape, *rest.first()?, *rest.get(1)?];
                        if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                            return None;
                        }
                        rest = &rest[2..];
                        digits
                            .iter()
                            .fold(0u8, |value, digit| (value << 3) | (digit - b'0'))
                    }
                    _ => return None,
                };
                out.push(decoded);
            }
            other => out.push(other),
        }
    }
}

/// `text` when it is wholly one quoted string.
pub(super) fn unquote_whole(text: &[u8]) -> Option<Vec<u8>> {
    match unquote_prefix(text)? {
        (bytes, []) => Some(bytes),
        _ => None,
    }
}

/// A path for a refusal message: control, bidirectional and invisible
/// characters escaped, so the message shows what the bytes are.
pub fn escape_path(path: &str) -> String {
    path.chars()
        .flat_map(|c| {
            let visible = !c.is_control()
                && !matches!(c,
                    '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2060}'..='\u{206F}'
                        | '\u{FEFF}');
            if visible && c != '\\' {
                vec![c]
            } else {
                c.escape_unicode().collect()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn octal_and_named_escapes_decode() {
        let (bytes, rest) = unquote_prefix(br#""a/caf\303\251 x\t\"q\\" tail"#).unwrap();
        assert_eq!(bytes, "a/caf\u{e9} x\t\"q\\".as_bytes());
        assert_eq!(rest, b" tail");
        assert_eq!(
            unquote_whole(br#""\056git/config""#).unwrap(),
            b".git/config"
        );
        assert_eq!(unquote_whole(br#""a\000b""#).unwrap(), b"a\0b");
    }

    #[test]
    fn malformed_quotes_are_none() {
        assert!(unquote_prefix(br#""open"#).is_none());
        assert!(unquote_prefix(br#""\q""#).is_none());
        assert!(unquote_prefix(br#""\48""#).is_none());
        assert!(unquote_whole(br#""a" b"#).is_none());
    }

    #[test]
    fn escaping_shows_hidden_characters() {
        assert_eq!(escape_path(".g\u{200C}it"), ".g\\u{200c}it");
        assert_eq!(escape_path("a\nb"), "a\\u{a}b");
        assert_eq!(escape_path("ok/path"), "ok/path");
    }
}
