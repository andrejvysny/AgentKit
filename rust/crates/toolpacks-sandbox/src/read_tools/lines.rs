//! `sandbox_read_file` in line mode (ADR 0050 §2): numbered lines from a
//! start line, composed on the host from text chunks of a file of at most
//! `READ_FILE_MAX_BYTES`. It shows at most `MODEL_MAX_LINES` lines or
//! `READ_MAX_BYTES` of output; a single line longer than that is cut, so
//! every read moves on by at least one line.

use agentkit_core::{ToolLimits, ToolResult};
use agentkit_workspaces::{FileChunk, FileRef, READ_TEXT_CHUNK_MAX_BYTES};
use serde_json::{Map, json};

use crate::defs::READ_MAX_BYTES;
use crate::envelope::{failed, ok};
use crate::ports::SandboxBinding;
use crate::tool::Staged;

/// Bytes a shown line costs beyond its text: the number column and a tab
/// (`{:>6}\t`) and the newline.
const LINE_OVERHEAD: usize = 8;

/// The lines a read by lines shows, collected over chunks.
struct Lines {
    start: u64,
    count: usize,
    /// Number of the line the next byte belongs to.
    line: u64,
    /// Bytes of the current line, when it is shown.
    current: Vec<u8>,
    /// The current line was cut at the output limit.
    cut: bool,
    /// The current line has at least one byte.
    started: bool,
    shown: Vec<(u64, String, bool)>,
    bytes: usize,
    /// A line after the first shown one did not fit; it is left for the
    /// next read rather than cut.
    deferred: bool,
}

impl Lines {
    fn new(start: u64, count: usize) -> Self {
        Self {
            start,
            count,
            line: 1,
            current: Vec::new(),
            cut: false,
            started: false,
            shown: Vec::new(),
            bytes: 0,
            deferred: false,
        }
    }

    fn full(&self) -> bool {
        self.deferred || self.shown.len() >= self.count || self.bytes >= READ_MAX_BYTES as usize
    }

    /// Room for the current line's text.
    fn room(&self) -> usize {
        (READ_MAX_BYTES as usize).saturating_sub(self.bytes + LINE_OVERHEAD)
    }

    /// End the current line.
    fn finish(&mut self) {
        if self.line >= self.start {
            let bytes = std::mem::take(&mut self.current);
            let text = match String::from_utf8(bytes) {
                Ok(text) => text,
                // A cut may split a character; keep the whole ones.
                Err(error) if self.cut => {
                    let valid = error.utf8_error().valid_up_to();
                    let mut bytes = error.into_bytes();
                    bytes.truncate(valid);
                    String::from_utf8_lossy(&bytes).into_owned()
                }
                Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
            };
            self.bytes += text.len() + LINE_OVERHEAD;
            self.shown.push((self.line, text, self.cut));
        }
        self.line += 1;
        self.cut = false;
        self.started = false;
    }

    /// Take `bytes`; answers how many were consumed (all, unless the read
    /// is full).
    fn take(&mut self, bytes: &[u8]) -> usize {
        for (index, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                self.finish();
                if self.full() {
                    return index + 1;
                }
                continue;
            }
            self.started = true;
            if self.line >= self.start {
                if self.current.len() < self.room() {
                    self.current.push(*byte);
                } else if self.shown.is_empty() {
                    self.cut = true;
                } else {
                    self.deferred = true;
                    return index;
                }
            }
        }
        bytes.len()
    }
}

/// `sandbox_read_file` with `start_line` or `line_count`.
pub(crate) async fn read_lines(
    staged: &Staged,
    binding: &SandboxBinding,
    file: &FileRef,
    path: &str,
    start: u64,
    count: usize,
    limits: &ToolLimits,
) -> ToolResult {
    let service = &staged.shared.service;
    let mut lines = Lines::new(start, count);
    let mut offset = 0u64;
    let (size, mtime_ms, more) = loop {
        let chunk = match service
            .read_text(
                &binding.binding,
                &binding.agent_id,
                file,
                offset,
                READ_TEXT_CHUNK_MAX_BYTES,
            )
            .await
        {
            Ok(chunk) => chunk,
            Err(error) => {
                return failed(
                    error.code(),
                    &error.to_string(),
                    json!({"path": path}),
                    limits,
                );
            }
        };
        if chunk.binary {
            return super::binary_result(path, &chunk, limits);
        }
        let taken = lines.take(&chunk.bytes);
        offset += taken as u64;
        let FileChunk {
            size,
            mtime_ms,
            eof,
            ..
        } = chunk;
        if lines.full() {
            break (size, mtime_ms, lines.deferred || offset < size);
        }
        if eof || taken == 0 {
            if lines.started {
                lines.finish();
            }
            break (size, mtime_ms, false);
        }
    };
    lines_result(path, size, mtime_ms, start, &lines, more, limits)
}

fn lines_result(
    path: &str,
    size: u64,
    mtime_ms: i64,
    start: u64,
    lines: &Lines,
    more: bool,
    limits: &ToolLimits,
) -> ToolResult {
    let mut data = Map::new();
    data.insert("path".into(), json!(path));
    data.insert("size".into(), json!(size));
    data.insert("mtimeMs".into(), json!(mtime_ms));
    data.insert("binary".into(), json!(false));
    data.insert("startLine".into(), json!(start));
    data.insert("lines".into(), json!(lines.shown.len()));
    let Some((last, _, _)) = lines.shown.last() else {
        let total = lines.line - 1;
        let text = format!("[end of file: {path} has {total} lines]");
        data.insert("totalLines".into(), json!(total));
        return ok(text, data, limits);
    };
    let mut out: Vec<String> = lines
        .shown
        .iter()
        .map(|(number, text, cut)| {
            if *cut {
                format!("{number:>6}\t{text} [line cut at {} bytes]", text.len())
            } else {
                format!("{number:>6}\t{text}")
            }
        })
        .collect();
    let any_cut = lines.shown.iter().any(|(_, _, cut)| *cut);
    if more {
        let next = last + 1;
        data.insert("nextStartLine".into(), json!(next));
        out.push(format!(
            "[lines {start} to {last}; continue with start_line {next}]"
        ));
    } else {
        data.insert("totalLines".into(), json!(last));
    }
    let mut done = ok(out.join("\n"), data, limits);
    done.truncated = more || any_cut;
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_numbered_from_the_start_line_and_stop_at_the_count() {
        let mut lines = Lines::new(2, 2);
        let text = b"one\ntwo\nthree\nfour\n";
        let taken = lines.take(text);
        assert!(lines.full());
        assert_eq!(taken, "one\ntwo\nthree\n".len());
        let shown: Vec<_> = lines
            .shown
            .iter()
            .map(|(n, t, _)| (*n, t.as_str()))
            .collect();
        assert_eq!(shown, [(2, "two"), (3, "three")]);
    }

    #[test]
    fn a_line_longer_than_the_output_is_cut_and_still_shown() {
        let mut lines = Lines::new(1, 10);
        let long = vec![b'x'; READ_MAX_BYTES as usize * 2];
        lines.take(&long);
        lines.take(b"\nnext\n");
        let (number, text, cut) = &lines.shown[0];
        assert_eq!((*number, *cut), (1, true));
        assert!(text.len() < READ_MAX_BYTES as usize);
        assert!(lines.full(), "the cut line fills the output");
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        let mut lines = Lines::new(1, 1);
        let mut long = "é".repeat(READ_MAX_BYTES as usize).into_bytes();
        long.push(b'\n');
        lines.take(&long);
        let (_, text, cut) = &lines.shown[0];
        assert!(cut);
        assert!(text.chars().all(|c| c == 'é'));
    }

    #[test]
    fn a_long_line_after_shown_ones_waits_for_the_next_read() {
        let mut lines = Lines::new(1, 10);
        let mut text = b"short\n".to_vec();
        text.extend(vec![b'y'; READ_MAX_BYTES as usize]);
        lines.take(&text);
        assert!(lines.deferred);
        assert_eq!(lines.shown.len(), 1, "only the line that fits");
        assert!(!lines.shown[0].2);
    }
}
