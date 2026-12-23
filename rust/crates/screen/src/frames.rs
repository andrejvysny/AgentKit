//! Preview ingress on an already authenticated, dedicated transport. Never
//! use this queue for control or model disclosures. The decoder must run in
//! isolation and enforce the same limits against the actual image metadata.

use crate::Epochs;
use std::{
    collections::VecDeque,
    io::{self, Read},
};

const MAX_ENCODED: u32 = 4 * 1024 * 1024;
const MAX_RGBA: u32 = 8 * 1024 * 1024;
const MAX_QUEUED: usize = 2;

/// The transport supplies a fresh, unpredictable channel ID on each attach.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FrameStream {
    pub channel: u128,
    pub epochs: Epochs,
}

/// Independent full frames only. Media bytes are intentionally opaque.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Jpeg,
    Png,
}

/// Authenticated metadata received before reading any image payload.
#[derive(Clone, Copy)]
pub struct Header {
    pub stream: FrameStream,
    pub sequence: u64,
    pub captured_ms: u64,
    pub width: u32,
    pub height: u32,
    pub codec: Codec,
    pub encoded_bytes: u32,
}

impl Header {
    /// Check the decoder's reported dimensions *before* allocating RGBA.
    pub fn rgba_len(&self, width: u32, height: u32) -> Option<usize> {
        if width != self.width
            || height != self.height
            || !(1..=1920).contains(&width)
            || !(1..=1080).contains(&height)
        {
            return None;
        }
        let bytes = width.checked_mul(height)?.checked_mul(4)?;
        (bytes <= MAX_RGBA).then_some(bytes as usize)
    }
}

/// Do not log guest bytes or forward this raw payload to a viewer.
pub struct EncodedFrame {
    pub header: Header,
    pub payload: Box<[u8]>,
}

/// One queue per authenticated connection. Drop the whole queue on detach.
pub struct PreviewQueue {
    stream: FrameStream,
    last: Option<(u64, u64)>,
    pending: VecDeque<EncodedFrame>,
    closed: bool,
}

impl PreviewQueue {
    pub fn new(stream: FrameStream) -> Self {
        Self {
            stream,
            last: None,
            pending: VecDeque::new(),
            closed: false,
        }
    }

    /// The caller sets a bounded transport read deadline and closes the
    /// connection on any error. Never drain an untrusted claimed length.
    pub fn receive(&mut self, header: Header, mut input: impl Read) -> io::Result<()> {
        if self.closed
            || header.stream != self.stream
            || !(1..=MAX_ENCODED).contains(&header.encoded_bytes)
            || header.rgba_len(header.width, header.height).is_none()
            || self
                .last
                .is_some_and(|(seq, time)| header.sequence <= seq || header.captured_ms < time)
        {
            self.close();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid preview frame",
            ));
        }
        if self.pending.len() == MAX_QUEUED {
            self.pending.pop_front();
        }
        let mut payload = vec![0; header.encoded_bytes as usize].into_boxed_slice();
        if let Err(error) = input.read_exact(&mut payload) {
            self.close();
            return Err(error);
        }
        self.last = Some((header.sequence, header.captured_ms));
        self.pending.push_back(EncodedFrame { header, payload });
        Ok(())
    }

    /// Return the latest preview, dropping obsolete frames.
    pub fn latest(&mut self) -> Option<EncodedFrame> {
        let newest = self.pending.pop_back();
        self.pending.clear();
        newest
    }

    /// Revocation invalidates all buffered data immediately.
    pub fn close(&mut self) {
        self.closed = true;
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn header() -> Header {
        Header {
            stream: FrameStream {
                channel: 11,
                epochs: Epochs {
                    generation: 1,
                    fence: 1,
                    controller: 1,
                    geometry: 1,
                },
            },
            sequence: 1,
            captured_ms: 200,
            width: 1920,
            height: 1080,
            codec: Codec::Jpeg,
            encoded_bytes: 1,
        }
    }
    #[test]
    fn rejects_before_payload_read() {
        let h = header();
        assert_eq!(h.rgba_len(1920, 1080), Some(8_294_400));
        assert_eq!(h.rgba_len(1, 1), None);
        let mut stale = h;
        stale.stream.epochs.geometry += 1;
        let mut swapped = h;
        swapped.stream.channel += 1;
        for bad in [
            swapped,
            stale,
            Header {
                encoded_bytes: 0,
                ..h
            },
            Header {
                encoded_bytes: MAX_ENCODED + 1,
                ..h
            },
            Header {
                width: u32::MAX,
                ..h
            },
            Header { height: 0, ..h },
        ] {
            let mut queue = PreviewQueue::new(h.stream);
            let mut input = &[7u8][..];
            assert!(queue.receive(bad, &mut input).is_err());
            assert_eq!(input.len(), 1);
            assert!(queue.receive(h, input).is_err());
        }
    }
    #[test]
    fn slow_viewer_sees_only_freshest_frame() {
        let h = header();
        let mut queue = PreviewQueue::new(h.stream);
        for sequence in 1..=100 {
            queue.receive(Header { sequence, ..h }, &[1][..]).unwrap();
            assert!(queue.pending.len() <= 2);
        }
        assert_eq!(queue.latest().unwrap().header.sequence, 100);
        assert!(queue.latest().is_none());
        assert!(queue.receive(h, &[2][..]).is_err());
    }
    #[test]
    fn revoke_truncation_or_replay_drops_pending_frames() {
        let h = header();
        for case in 0..4 {
            let mut queue = PreviewQueue::new(h.stream);
            queue.receive(h, &[1][..]).unwrap();
            match case {
                0 => queue.close(),
                1 => assert!(
                    queue
                        .receive(Header { sequence: 2, ..h }, io::empty())
                        .is_err()
                ),
                2 => assert!(queue.receive(h, &[1][..]).is_err()),
                _ => assert!(
                    queue
                        .receive(
                            Header {
                                sequence: 2,
                                captured_ms: 199,
                                ..h
                            },
                            &[1][..]
                        )
                        .is_err()
                ),
            }
            assert!(queue.latest().is_none());
        }
    }
}
