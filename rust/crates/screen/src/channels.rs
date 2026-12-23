//! Per-attachment authenticated record layer for independent ordered byte
//! streams. Each direction gets new random key material, even on reconnect.
//! Provision endpoints only through a trusted host/guest bootstrap. A caller
//! must put each lane on its own transport and bound reads before allocation.
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Lane {
    Control = 1,
    Frame = 2,
    Transfer = 3,
}

impl Lane {
    pub fn payload_limit(self) -> usize {
        match self {
            Self::Control => 16 * 1024,
            Self::Frame => 4 * 1024 * 1024 + 128,
            Self::Transfer => 64 * 1024,
        }
    }

    /// The length prefix belongs to the outer transport. Check before reading.
    pub fn accepts_record(self, len: usize) -> bool {
        (17..=self.payload_limit() + 16).contains(&len)
    }
}

#[derive(thiserror::Error, Debug, PartialEq, Eq)]
pub enum ChannelError {
    #[error("channel initialization failed")]
    Init,
    #[error("invalid record size")]
    Size,
    #[error("channel closed or record failed authentication")]
    Closed,
}

struct Stream {
    key: LessSafeKey,
    lane: Lane,
    next: Option<u64>,
}

impl Stream {
    fn advance(&mut self) -> Result<(Nonce, Aad<[u8; 2]>), ChannelError> {
        let n = self.next.ok_or(ChannelError::Closed)?;
        self.next = n.checked_add(1);
        let mut bytes = [0; 12];
        bytes[4..].copy_from_slice(&n.to_be_bytes());
        Ok((
            Nonce::assume_unique_for_key(bytes),
            Aad::from([1, self.lane as u8]),
        ))
    }
}

/// A send endpoint cannot be cloned, rewound, or restored after a crash.
pub struct Sender(Stream);
pub struct Receiver(Stream);

/// Create one independent unidirectional authenticated channel. The key
/// never appears in a message, diagnostic, replay log, or serialized state.
pub fn pair(lane: Lane) -> Result<(Sender, Receiver), ChannelError> {
    let mut secret = Zeroizing::new([0u8; 32]);
    SystemRandom::new()
        .fill(secret.as_mut())
        .map_err(|_| ChannelError::Init)?;
    let endpoint = || {
        let key = UnboundKey::new(&AES_256_GCM, secret.as_ref()).map_err(|_| ChannelError::Init)?;
        Ok(Stream {
            key: LessSafeKey::new(key),
            lane,
            next: Some(0),
        })
    };
    Ok((Sender(endpoint()?), Receiver(endpoint()?)))
}

impl Sender {
    /// A failed or partial transport write requires a fresh pair. Sequence
    /// numbers are implicit and may never be reused.
    pub fn seal(&mut self, payload: &[u8]) -> Result<Vec<u8>, ChannelError> {
        if payload.is_empty() || payload.len() > self.0.lane.payload_limit() {
            return Err(ChannelError::Size);
        }
        let (nonce, aad) = self.0.advance()?;
        let mut bytes = payload.to_vec();
        self.0
            .key
            .seal_in_place_append_tag(nonce, aad, &mut bytes)
            .map_err(|_| {
                self.0.next = None;
                ChannelError::Closed
            })?;
        Ok(bytes)
    }
}

impl Receiver {
    /// Authentication failure, replay, gaps, and framing violations permanently
    /// close this endpoint without obstructing another lane's stop request.
    pub fn open<'a>(&mut self, record: &'a mut [u8]) -> Result<&'a [u8], ChannelError> {
        if !self.0.lane.accepts_record(record.len()) {
            self.0.next = None;
            return Err(ChannelError::Size);
        }
        let (nonce, aad) = self.0.advance()?;
        match self.0.key.open_in_place(nonce, aad, record) {
            Ok(plain) => Ok(plain),
            Err(_) => {
                self.0.next = None;
                Err(ChannelError::Closed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_or_gap_closes_only_the_affected_lane() {
        let (mut control, mut host) = pair(Lane::Control).unwrap();
        for lane in [Lane::Frame, Lane::Transfer] {
            let (mut tx, mut rx) = pair(lane).unwrap();
            let first = tx.seal(b"one").unwrap();
            assert_eq!(rx.open(&mut first.clone()).unwrap(), b"one");
            assert_eq!(rx.open(&mut first.clone()), Err(ChannelError::Closed));
            assert!(rx.open(&mut tx.seal(b"two").unwrap()).is_err());
            let (mut tx, mut rx) = pair(lane).unwrap();
            let mut lost = tx.seal(b"lost").unwrap();
            assert!(rx.open(&mut tx.seal(b"gap").unwrap()).is_err());
            assert!(rx.open(&mut lost).is_err());
        }
        assert_eq!(
            host.open(&mut control.seal(b"stop").unwrap()).unwrap(),
            b"stop"
        );
    }

    #[test]
    fn old_boot_cross_lane_and_corrupt_records_never_open() {
        let (mut tx, mut original) = pair(Lane::Frame).unwrap();
        let mut bytes = tx.seal(b"private pixels").unwrap();
        for lane in [Lane::Control, Lane::Frame, Lane::Transfer] {
            let (_, mut rx) = pair(lane).unwrap();
            assert!(rx.open(&mut bytes.clone()).is_err());
        }
        bytes[0] ^= 1;
        assert!(original.open(&mut bytes).is_err());
    }

    #[test]
    fn sizes_and_nonce_exhaustion_are_bounded() {
        let (mut tx, mut rx) = pair(Lane::Control).unwrap();
        assert!(!Lane::Control.accepts_record(usize::MAX));
        assert!(tx.seal(&[]).is_err());
        assert!(
            tx.seal(&vec![0; Lane::Control.payload_limit() + 1])
                .is_err()
        );
        tx.0.next = Some(u64::MAX);
        rx.0.next = Some(u64::MAX);
        assert_eq!(rx.open(&mut tx.seal(b"last").unwrap()).unwrap(), b"last");
        assert_eq!(tx.seal(b"again"), Err(ChannelError::Closed));
    }
}
