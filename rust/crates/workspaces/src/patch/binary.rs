//! The `GIT binary patch` block grammar: `literal <n>` or `delta <n>`, then
//! base85 data lines, then an empty line; a forward block and an optional
//! reverse block.
//!
//! A `literal` block's `n` is its result size (git refuses a block that
//! does not inflate to exactly `n` bytes). A `delta` block's `n` is only
//! the size of the inflated delta: the result size is the second varint of
//! the delta header, inside the zlib data, and git allocates and writes a
//! result of that size before it checks anything else. So for a delta the
//! validator inflates just the header (at most [`DELTA_HEADER_MAX_BYTES`]
//! bytes of output, whatever the input) and bounds the result there, before
//! any git runs (ADR 0050 §5: "a binary block whose stated result exceeds
//! 64 MiB").

use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use super::lines::Lines;
use super::{PATCH_BINARY_MAX_BYTES, Refuse, grammar, too_large};

/// Two varints of at most ten bytes each: the source and the result size.
const DELTA_HEADER_MAX_BYTES: usize = 20;
/// Most bytes one delta header varint may take (a `u64`).
const VARINT_MAX_BYTES: usize = 10;

/// One block's kind and result size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Block {
    /// The whole result, `n` bytes once inflated.
    Literal(u64),
    /// A delta against the other side; the result size its header states.
    Delta(u64),
}

/// The forward block and, when present, the reverse block.
pub(super) fn parse(lines: &mut Lines<'_>, path: &str) -> Result<(Block, Option<Block>), Refuse> {
    let forward =
        block(lines, path)?.ok_or_else(|| grammar(path, "a binary patch without data"))?;
    let reverse = block(lines, path)?;
    Ok((forward, reverse))
}

fn block(lines: &mut Lines<'_>, path: &str) -> Result<Option<Block>, Refuse> {
    let Some(line) = lines.peek() else {
        return Ok(None);
    };
    let (kind, size) = if let Some(size) = line.strip_prefix(b"literal ") {
        (true, size)
    } else if let Some(size) = line.strip_prefix(b"delta ") {
        (false, size)
    } else {
        return Ok(None);
    };
    let size = decimal(size).ok_or_else(|| grammar(path, "a binary block size is not a number"))?;
    if size > PATCH_BINARY_MAX_BYTES {
        return Err(too_large(path, "a binary block states more than 64 MiB"));
    }
    lines.next();
    let mut header = (!kind).then(DeltaHeader::new);
    let mut data_lines = 0usize;
    loop {
        let line = lines
            .next()
            .ok_or_else(|| grammar(path, "a binary block does not end with an empty line"))?;
        if line.is_empty() {
            break;
        }
        let bytes =
            base85_line(line).ok_or_else(|| grammar(path, "a binary data line is not base85"))?;
        if let Some(header) = header.as_mut() {
            header
                .feed(&bytes)
                .map_err(|()| grammar(path, "a binary delta does not inflate"))?;
        }
        data_lines += 1;
    }
    if data_lines == 0 {
        return Err(grammar(path, "a binary block has no data"));
    }
    let Some(header) = header else {
        return Ok(Some(Block::Literal(size)));
    };
    let result = header
        .result_size()
        .ok_or_else(|| grammar(path, "a binary delta has no complete header"))?;
    if result > PATCH_BINARY_MAX_BYTES {
        return Err(too_large(
            path,
            "a binary delta states a result of more than 64 MiB",
        ));
    }
    Ok(Some(Block::Delta(result)))
}

/// The first bytes of an inflated delta, inflated line by line and never
/// past [`DELTA_HEADER_MAX_BYTES`] of output.
struct DeltaHeader {
    state: Box<InflateState>,
    out: [u8; DELTA_HEADER_MAX_BYTES],
    len: usize,
    ended: bool,
}

impl DeltaHeader {
    fn new() -> Self {
        Self {
            state: InflateState::new_boxed(DataFormat::Zlib),
            out: [0; DELTA_HEADER_MAX_BYTES],
            len: 0,
            ended: false,
        }
    }

    /// Inflate `input` until the header buffer is full or the stream ends;
    /// later input is ignored (git checks the rest). `Err` when the data is
    /// not zlib.
    fn feed(&mut self, mut input: &[u8]) -> Result<(), ()> {
        while !self.ended && self.len < DELTA_HEADER_MAX_BYTES && !input.is_empty() {
            let result = inflate(
                &mut self.state,
                input,
                &mut self.out[self.len..],
                MZFlush::None,
            );
            input = &input[result.bytes_consumed..];
            self.len += result.bytes_written;
            match result.status {
                Ok(MZStatus::StreamEnd) => self.ended = true,
                Ok(_) if result.bytes_consumed == 0 && result.bytes_written == 0 => break,
                Ok(_) => {}
                // No progress without more input: the next line carries it.
                Err(MZError::Buf) => break,
                Err(_) => return Err(()),
            }
        }
        Ok(())
    }

    /// The result size: the second of the header's two varints (git's
    /// `get_delta_hdr_size`), when both are complete in the bytes seen.
    fn result_size(&self) -> Option<u64> {
        let bytes = &self.out[..self.len];
        let (_, used) = varint(bytes)?;
        let (result, _) = varint(&bytes[used..])?;
        Some(result)
    }
}

/// A little-endian base-128 varint of at most ten bytes; its value and
/// length. `None` when it does not end in `bytes` or overflows a `u64`.
fn varint(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (index, byte) in bytes.iter().take(VARINT_MAX_BYTES).enumerate() {
        let part = u64::from(byte & 0x7f);
        let shift = 7 * u32::try_from(index).ok()?;
        if shift == 63 && part > 1 {
            return None;
        }
        value |= part << shift;
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

/// Strict decimal: digits only, no sign, no leading zero but `0` itself.
pub(super) fn decimal(text: &[u8]) -> Option<u64> {
    if text.is_empty() || (text.len() > 1 && text[0] == b'0') {
        return None;
    }
    if !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

/// git's base85 alphabet, in digit order.
const BASE85: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

/// A length character (`A`-`Z` for 1-26 bytes, `a`-`z` for 27-52) and
/// exactly the base85 characters that many bytes need, decoded the way
/// git's `decode_85` does (a group over `u32::MAX` is refused).
fn base85_line(line: &[u8]) -> Option<Vec<u8>> {
    let (&len, data) = line.split_first()?;
    let bytes = match len {
        b'A'..=b'Z' => usize::from(len - b'A') + 1,
        b'a'..=b'z' => usize::from(len - b'a') + 27,
        _ => return None,
    };
    if data.len() != bytes.div_ceil(4) * 5 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.div_ceil(4) * 4);
    for group in data.chunks(5) {
        let mut acc = 0u32;
        for c in group {
            let digit = BASE85.iter().position(|d| d == c)?;
            acc = acc
                .checked_mul(85)?
                .checked_add(u32::try_from(digit).ok()?)?;
        }
        out.extend_from_slice(&acc.to_be_bytes());
    }
    out.truncate(bytes);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_lines_need_their_exact_length() {
        assert!(base85_line(b"LcmZQzWM%;X01*HQ").is_some());
        assert!(base85_line(b"KcmZQzWC8#H2LJ>B").is_some());
        assert!(base85_line(b"LcmZQzWM%;X01*H").is_none());
        assert!(base85_line(b"1cmZQz").is_none());
        assert!(base85_line(b"Lcm ZQzWM%;X01*H").is_none());
    }

    #[test]
    fn base85_decodes_like_git() {
        assert_eq!(base85_line(b"LcmZQzWM%;X01*HQ").map(|b| b.len()), Some(12));
        assert_eq!(base85_line(b"A00000"), Some(vec![0]));
        assert_eq!(base85_line(b"D|NsC0"), Some(vec![0xff; 4]));
        // One past u32::MAX.
        assert_eq!(base85_line(b"D|NsC1"), None);
    }

    #[test]
    fn varints_follow_git() {
        assert_eq!(varint(&[0x05]), Some((5, 1)));
        assert_eq!(varint(&[0x80, 0x01]), Some((128, 2)));
        assert_eq!(varint(&[0x80]), None);
        assert_eq!(varint(&[0xff; 11]), None);
        let max = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        assert_eq!(varint(&max), Some((u64::MAX, 10)));
        let over = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02];
        assert_eq!(varint(&over), None);
    }

    #[test]
    fn decimals_are_strict() {
        assert_eq!(decimal(b"0"), Some(0));
        assert_eq!(decimal(b"1234"), Some(1234));
        assert_eq!(decimal(b"01"), None);
        assert_eq!(decimal(b"+1"), None);
        assert_eq!(decimal(b""), None);
        assert_eq!(decimal(b"99999999999999999999999"), None);
    }
}
