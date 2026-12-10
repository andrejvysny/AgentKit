//! The patch as lines: split on `\n` only, so a `\r` stays part of its
//! line (a header with one does not match). Every line, the last included,
//! must end with `\n`.

/// A cursor over the patch's lines.
pub(super) struct Lines<'a> {
    lines: Vec<&'a [u8]>,
    at: usize,
}

impl<'a> Lines<'a> {
    /// The lines of `bytes`; `None` when the last line has no `\n`.
    pub(super) fn split(bytes: &'a [u8]) -> Option<Self> {
        if bytes.is_empty() {
            return Some(Self {
                lines: Vec::new(),
                at: 0,
            });
        }
        let body = bytes.strip_suffix(b"\n")?;
        Some(Self {
            lines: body.split(|b| *b == b'\n').collect(),
            at: 0,
        })
    }

    /// The next line without taking it.
    pub(super) fn peek(&self) -> Option<&'a [u8]> {
        self.lines.get(self.at).copied()
    }

    /// Take the next line.
    pub(super) fn next(&mut self) -> Option<&'a [u8]> {
        let line = self.peek()?;
        self.at += 1;
        Some(line)
    }

    /// True when every line was taken.
    pub(super) fn done(&self) -> bool {
        self.at >= self.lines.len()
    }
}
