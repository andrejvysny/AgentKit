//! Crash-safe action intents and receipt recovery.
//!
//! The intent is synchronously appended before the bridge can receive an action.
//! A restart can therefore only see either no dispatched action or an intent that
//! must be reconciled by receipt lookup. The file journal is append-only; a torn
//! final record is ignored and no action is dispatched unless its intent was
//! completely written and synced.
use crate::{
    Action, Delivery, Error, Receipt, Session, Tick, Transport, Verification,
    vision::{Attempt, VisionHost},
};
use ring::digest::{SHA256, digest};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};

const RECORD_DATA_LEN: usize = 1 + 16 + 16 + 16 + 8 * 5 + 1;
const CHECKSUM_LEN: usize = 32;
const RECORD_LEN: usize = RECORD_DATA_LEN + CHECKSUM_LEN;
const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Intent {
    pub action: Action,
    pub lease_deadline: Tick,
    pub delivery: Option<Delivery>,
    pub verification: Verification,
    pub correction: bool,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum JournalError {
    #[error("journal I/O failed: {0}")]
    Io(String),
    #[error("journal record is invalid")]
    Corrupt,
    #[error("journal already has an active controller")]
    AlreadyOpen,
    #[error("journal path is not a private, singly-linked regular file")]
    UnsafeFile,
    #[error("journal size limit exceeded")]
    TooLarge,
}

/// Storage contract for the controller. Implementations must make `put_intent`
/// durable before returning success and make `put_delivery` durable before ack.
pub trait IntentJournal {
    fn intents(&self) -> &BTreeMap<u128, Intent>;
    fn corrections_remaining(&self) -> Option<u8>;
    fn stop_pending(&self) -> bool;
    fn authority_pending(&self) -> bool;
    fn put_intent(&mut self, intent: Intent) -> Result<(), JournalError>;
    fn put_delivery(&mut self, operation: u128, delivery: Delivery) -> Result<(), JournalError>;
    fn put_verification(
        &mut self,
        operation: u128,
        verification: Verification,
    ) -> Result<(), JournalError>;
    fn put_corrections_remaining(&mut self, remaining: Option<u8>) -> Result<(), JournalError>;
    fn put_stop_pending(&mut self, pending: bool) -> Result<(), JournalError>;
    fn put_authority_pending(&mut self, pending: bool) -> Result<(), JournalError>;
}

/// A compact append-only file journal. Each fixed-size record is followed by
/// `sync_data`; records are replayed in order and the latest delivery wins.
pub struct FileJournal {
    file: File,
    intents: BTreeMap<u128, Intent>,
    poisoned: bool,
    corrections_remaining: Option<u8>,
    stop_pending: bool,
    authority_pending: bool,
}

impl FileJournal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        let path = path.as_ref();
        let existed = match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(JournalError::UnsafeFile);
                }
                true
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(io_error(error)),
        };
        let mut options = OpenOptions::new();
        options.create(true).read(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path).map_err(io_error)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(JournalError::AlreadyOpen),
            Err(std::fs::TryLockError::Error(error)) => return Err(io_error(error)),
        }
        let opened_metadata = file.metadata().map_err(io_error)?;
        let path_metadata = std::fs::symlink_metadata(path).map_err(io_error)?;
        if !opened_metadata.is_file()
            || !path_metadata.file_type().is_file()
            || !same_file(&opened_metadata, &path_metadata)
        {
            return Err(JournalError::UnsafeFile);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if opened_metadata.nlink() != 1 {
                return Err(JournalError::UnsafeFile);
            }
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(io_error)?;
        }
        let size = file.metadata().map_err(io_error)?.len();
        if size > MAX_JOURNAL_BYTES {
            return Err(JournalError::TooLarge);
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(MAX_JOURNAL_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        if bytes.len() as u64 > MAX_JOURNAL_BYTES {
            return Err(JournalError::TooLarge);
        }
        let complete = bytes.len() / RECORD_LEN * RECORD_LEN;
        let mut intents = BTreeMap::new();
        let mut corrections_remaining = None;
        let mut stop_pending = false;
        let mut authority_pending = false;
        for record in bytes[..complete].chunks_exact(RECORD_LEN) {
            apply_record(
                record,
                &mut intents,
                &mut corrections_remaining,
                &mut stop_pending,
                &mut authority_pending,
            )?;
        }
        // Discard a torn suffix before future appends, so subsequent records
        // remain aligned and replayable.
        if complete != bytes.len() {
            file.set_len(complete as u64).map_err(io_error)?;
            file.sync_data().map_err(io_error)?;
        }
        if !existed {
            sync_parent(path)?;
        }
        Ok(Self {
            file,
            intents,
            poisoned: false,
            corrections_remaining,
            stop_pending,
            authority_pending,
        })
    }

    fn append(&mut self, record: &[u8; RECORD_LEN]) -> Result<(), JournalError> {
        if self.poisoned {
            return Err(JournalError::Io(
                "journal must be reopened after a write failure".into(),
            ));
        }
        let current_len = self.file.metadata().map_err(io_error)?.len();
        if current_len
            .checked_add(RECORD_LEN as u64)
            .is_none_or(|size| size > MAX_JOURNAL_BYTES)
        {
            return Err(JournalError::TooLarge);
        }
        self.poisoned = true;
        let mut record = *record;
        let checksum = digest(&SHA256, &record[..RECORD_DATA_LEN]);
        record[RECORD_DATA_LEN..].copy_from_slice(checksum.as_ref());
        self.file.write_all(&record).map_err(io_error)?;
        self.file.sync_data().map_err(io_error)?;
        self.poisoned = false;
        Ok(())
    }
}

impl IntentJournal for FileJournal {
    fn intents(&self) -> &BTreeMap<u128, Intent> {
        &self.intents
    }

    fn corrections_remaining(&self) -> Option<u8> {
        self.corrections_remaining
    }

    fn stop_pending(&self) -> bool {
        self.stop_pending
    }

    fn authority_pending(&self) -> bool {
        self.authority_pending
    }

    fn put_intent(&mut self, intent: Intent) -> Result<(), JournalError> {
        if let Some(old) = self.intents.get(&intent.action.operation) {
            return if old.action == intent.action {
                Ok(())
            } else {
                Err(JournalError::Corrupt)
            };
        }
        let mut record = [0; RECORD_LEN];
        encode_intent(&intent, &mut record);
        self.append(&record)?;
        self.intents.insert(intent.action.operation, intent);
        Ok(())
    }

    fn put_delivery(&mut self, operation: u128, delivery: Delivery) -> Result<(), JournalError> {
        let intent = self.intents.get(&operation).ok_or(JournalError::Corrupt)?;
        let mut record = [0; RECORD_LEN];
        record[0] = 2;
        write_u128(&mut record, 1, operation);
        write_u128(&mut record, 17, intent.action.fingerprint);
        record[33] = delivery_code(delivery);
        self.append(&record)?;
        let intent = self.intents.get_mut(&operation).unwrap();
        intent.delivery = Some(delivery);
        if delivery == Delivery::NotDispatched {
            intent.verification = Verification::Unverified;
        }
        Ok(())
    }

    fn put_verification(
        &mut self,
        operation: u128,
        verification: Verification,
    ) -> Result<(), JournalError> {
        if verification == Verification::Pending {
            return Err(JournalError::Corrupt);
        }
        let intent = self.intents.get(&operation).ok_or(JournalError::Corrupt)?;
        if intent.delivery != Some(Delivery::Delivered)
            && !(intent.delivery == Some(Delivery::NotDispatched)
                && verification == Verification::Unverified)
        {
            return Err(JournalError::Corrupt);
        }
        let mut record = [0; RECORD_LEN];
        record[0] = 3;
        write_u128(&mut record, 1, operation);
        write_u128(&mut record, 17, intent.action.fingerprint);
        record[33] = verification_code(verification);
        self.append(&record)?;
        self.intents.get_mut(&operation).unwrap().verification = verification;
        Ok(())
    }

    fn put_corrections_remaining(&mut self, remaining: Option<u8>) -> Result<(), JournalError> {
        if remaining.is_some_and(|count| count > 2) {
            return Err(JournalError::Corrupt);
        }
        let mut record = [0; RECORD_LEN];
        record[0] = 4;
        record[1] = remaining.unwrap_or(u8::MAX);
        self.append(&record)?;
        self.corrections_remaining = remaining;
        Ok(())
    }

    fn put_stop_pending(&mut self, pending: bool) -> Result<(), JournalError> {
        let mut record = [0; RECORD_LEN];
        record[0] = 5;
        record[1] = u8::from(pending);
        self.append(&record)?;
        self.stop_pending = pending;
        Ok(())
    }

    fn put_authority_pending(&mut self, pending: bool) -> Result<(), JournalError> {
        let mut record = [0; RECORD_LEN];
        record[0] = 6;
        record[1] = u8::from(pending);
        self.append(&record)?;
        self.authority_pending = pending;
        Ok(())
    }
}

/// Session facade that enforces durable write-ahead and deduplicated recovery.
pub struct DurableController<J> {
    session: Session,
    journal: J,
}

impl<J: IntentJournal> DurableController<J> {
    pub fn new(session: Session, journal: J) -> Self {
        Self { session, journal }
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn journal(&self) -> &J {
        &self.journal
    }

    fn ensure_admission_clear(&self) -> Result<(), Error> {
        if self.journal.stop_pending() || self.journal.authority_pending() {
            return Err(Error::State);
        }
        if self.journal.intents().values().any(|intent| {
            matches!(
                intent.delivery,
                None | Some(Delivery::Uncertain | Delivery::Conflict)
            )
        }) {
            return Err(Error::Uncertain);
        }
        Ok(())
    }

    pub fn grant_agent(&mut self, explicitly_approved: bool) -> Result<(), Error> {
        self.ensure_admission_clear()?;
        self.session.grant_agent(explicitly_approved)
    }

    pub fn observe<T: Transport>(&mut self, transport: &T) -> Result<crate::Observation, Error> {
        self.ensure_admission_clear()?;
        self.session.observe(transport)
    }

    pub fn disclose<H: VisionHost>(
        &mut self,
        host: &mut H,
        attempt: Attempt,
    ) -> Result<crate::Observation, Error> {
        self.ensure_admission_clear()?;
        self.session.disclose(host, attempt)
    }

    pub fn take_over<T: Transport>(&mut self, transport: &mut T) -> Result<(), Error> {
        if !matches!(
            self.session.lifecycle(),
            crate::Lifecycle::Agent | crate::Lifecycle::Paused | crate::Lifecycle::Ready
        ) {
            return Err(Error::State);
        }
        self.journal
            .put_authority_pending(true)
            .map_err(|_| Error::Persistence)?;
        self.session.take_over(transport)?;
        self.journal
            .put_authority_pending(false)
            .map_err(|_| Error::Persistence)
    }

    pub fn return_to_agent<T: Transport>(
        &mut self,
        transport: &mut T,
    ) -> Result<crate::Observation, Error> {
        if self.session.lifecycle() != crate::Lifecycle::Human
            || self.session.holder() != crate::Holder::Human
            || self.session.has_uncertain_effect()
        {
            return Err(Error::State);
        }
        self.journal
            .put_authority_pending(true)
            .map_err(|_| Error::Persistence)?;
        let observation = self.session.return_to_agent(transport)?;
        self.journal
            .put_authority_pending(false)
            .map_err(|_| Error::Persistence)?;
        Ok(observation)
    }

    pub fn pause<T: Transport>(&mut self, transport: &mut T) -> Result<(), Error> {
        if !matches!(
            self.session.lifecycle(),
            crate::Lifecycle::Agent | crate::Lifecycle::Human
        ) {
            return Err(Error::State);
        }
        self.journal
            .put_authority_pending(true)
            .map_err(|_| Error::Persistence)?;
        self.session.pause(transport)?;
        self.journal
            .put_authority_pending(false)
            .map_err(|_| Error::Persistence)
    }

    /// The stop intent is durable before invoking the independent host stop.
    pub fn stop<T: Transport>(&mut self, transport: &mut T) -> Result<(), Error> {
        self.journal
            .put_stop_pending(true)
            .map_err(|_| Error::Persistence)?;
        self.session.stop(transport)?;
        self.journal
            .put_stop_pending(false)
            .map_err(|_| Error::Persistence)
    }

    /// Intent sync happens before `Session::act` can cross into transport.
    pub fn act<T: Transport>(
        &mut self,
        transport: &mut T,
        action: Action,
    ) -> Result<Receipt, Error> {
        if let Some(intent) = self.journal.intents().get(&action.operation) {
            if intent.action != action {
                return Ok(Receipt {
                    operation: action.operation,
                    fingerprint: action.fingerprint,
                    delivery: Delivery::Conflict,
                    verification: Verification::Unverified,
                });
            }
            return Ok(receipt(intent));
        }
        self.ensure_admission_clear()?;
        if self.journal.intents().values().any(|intent| {
            intent.delivery == Some(Delivery::Delivered)
                && matches!(
                    intent.verification,
                    Verification::Pending | Verification::Unverified
                )
        }) {
            return Err(Error::Uncertain);
        }
        self.session.validate_action(transport, action)?;
        let correction = match self.journal.corrections_remaining() {
            Some(0) => return Err(Error::CorrectionLimit),
            Some(remaining) => {
                self.journal
                    .put_corrections_remaining(Some(remaining - 1))
                    .map_err(|_| Error::Persistence)?;
                true
            }
            None => false,
        };
        self.journal
            .put_intent(Intent {
                action,
                lease_deadline: self.session.lease_deadline(),
                delivery: None,
                verification: Verification::Pending,
                correction,
            })
            .map_err(|_| Error::Persistence)?;
        let result = self.session.act(transport, action)?;
        self.journal
            .put_delivery(action.operation, result.delivery)
            .map_err(|_| Error::Persistence)?;
        if result.delivery == Delivery::NotDispatched {
            return self
                .session
                .verify(action.operation, Verification::Unverified);
        }
        Ok(result)
    }

    pub fn verify(&mut self, operation: u128, result: Verification) -> Result<Receipt, Error> {
        let intent = self
            .journal
            .intents()
            .get(&operation)
            .copied()
            .ok_or(Error::State)?;
        let receipt = self.session.verify(operation, result)?;
        if intent.verification == Verification::Pending {
            self.journal
                .put_verification(operation, result)
                .map_err(|_| Error::Persistence)?;
        }
        if result == Verification::Verified && self.journal.corrections_remaining().is_some() {
            self.journal
                .put_corrections_remaining(None)
                .map_err(|_| Error::Persistence)?;
        } else if result == Verification::Failed
            && !intent.correction
            && self.journal.corrections_remaining().is_none()
        {
            self.journal
                .put_corrections_remaining(Some(2))
                .map_err(|_| Error::Persistence)?;
        }
        Ok(receipt)
    }

    /// Resolves every outstanding intent through receipt lookup. It never retries
    /// injection. Any missing receipt remains parked and blocks new actions.
    pub fn recover<T: Transport>(&mut self, transport: &mut T) -> Result<(), Error> {
        if self.journal.stop_pending() || self.journal.authority_pending() {
            self.journal
                .put_stop_pending(true)
                .map_err(|_| Error::Persistence)?;
            self.session.stop(transport)?;
            self.journal
                .put_stop_pending(false)
                .map_err(|_| Error::Persistence)?;
            self.journal
                .put_authority_pending(false)
                .map_err(|_| Error::Persistence)?;
        }
        let pending: Vec<_> = self
            .journal
            .intents()
            .values()
            .filter(|intent| {
                matches!(
                    intent.delivery,
                    None | Some(Delivery::Uncertain | Delivery::Conflict)
                )
            })
            .copied()
            .collect();
        for intent in pending {
            let delivery = transport
                .lookup_receipt(intent.action.operation, intent.action.fingerprint)
                .ok_or(Error::Uncertain)?;
            if matches!(delivery, Delivery::Uncertain | Delivery::Conflict) {
                return Err(Error::Uncertain);
            }
            self.journal
                .put_delivery(intent.action.operation, delivery)
                .map_err(|_| Error::Persistence)?;
        }
        for intent in self.journal.intents().values().copied() {
            if let Some(delivery) = intent.delivery {
                self.session.restore_receipt(Receipt {
                    operation: intent.action.operation,
                    fingerprint: intent.action.fingerprint,
                    delivery,
                    verification: intent.verification,
                });
            }
        }
        Ok(())
    }

    pub fn receipt(&self, operation: u128) -> Option<Receipt> {
        self.journal.intents().get(&operation).map(receipt)
    }
}

fn receipt(intent: &Intent) -> Receipt {
    Receipt {
        operation: intent.action.operation,
        fingerprint: intent.action.fingerprint,
        delivery: intent.delivery.unwrap_or(Delivery::Uncertain),
        verification: intent.verification,
    }
}

fn apply_record(
    record: &[u8],
    intents: &mut BTreeMap<u128, Intent>,
    corrections_remaining: &mut Option<u8>,
    stop_pending: &mut bool,
    authority_pending: &mut bool,
) -> Result<(), JournalError> {
    let expected = digest(&SHA256, &record[..RECORD_DATA_LEN]);
    if record[RECORD_DATA_LEN..] != expected.as_ref()[..] {
        return Err(JournalError::Corrupt);
    }
    match record[0] {
        1 => {
            let action = Action {
                operation: read_u128(record, 1),
                fingerprint: read_u128(record, 17),
                observation: read_u128(record, 33),
                epochs: crate::Epochs {
                    generation: read_u64(record, 49),
                    fence: read_u64(record, 57),
                    controller: read_u64(record, 65),
                    geometry: read_u64(record, 73),
                },
            };
            let intent = Intent {
                action,
                lease_deadline: read_u64(record, 81),
                delivery: None,
                verification: Verification::Pending,
                correction: match record[89] {
                    0 => false,
                    1 => true,
                    _ => return Err(JournalError::Corrupt),
                },
            };
            if intents.insert(action.operation, intent).is_some() {
                return Err(JournalError::Corrupt);
            }
        }
        2 => {
            let operation = read_u128(record, 1);
            let fingerprint = read_u128(record, 17);
            let delivery = decode_delivery(record[33]).ok_or(JournalError::Corrupt)?;
            let intent = intents.get_mut(&operation).ok_or(JournalError::Corrupt)?;
            if intent.action.fingerprint != fingerprint
                || intent
                    .delivery
                    .is_some_and(|previous| previous != Delivery::Uncertain && previous != delivery)
            {
                return Err(JournalError::Corrupt);
            }
            intent.delivery = Some(delivery);
            if delivery == Delivery::NotDispatched {
                intent.verification = Verification::Unverified;
            }
        }
        3 => {
            let operation = read_u128(record, 1);
            let fingerprint = read_u128(record, 17);
            let verification = decode_verification(record[33]).ok_or(JournalError::Corrupt)?;
            let intent = intents.get_mut(&operation).ok_or(JournalError::Corrupt)?;
            if intent.action.fingerprint != fingerprint
                || (intent.delivery != Some(Delivery::Delivered)
                    && !(intent.delivery == Some(Delivery::NotDispatched)
                        && verification == Verification::Unverified))
                || intent.verification != Verification::Pending
                || verification == Verification::Pending
            {
                return Err(JournalError::Corrupt);
            }
            intent.verification = verification;
            if verification == Verification::Verified {
                *corrections_remaining = None;
            } else if verification == Verification::Failed
                && !intent.correction
                && corrections_remaining.is_none()
            {
                *corrections_remaining = Some(2);
            }
        }
        4 => {
            *corrections_remaining = match record[1] {
                0..=2 => Some(record[1]),
                u8::MAX => None,
                _ => return Err(JournalError::Corrupt),
            };
        }
        5 => {
            *stop_pending = match record[1] {
                0 => false,
                1 => true,
                _ => return Err(JournalError::Corrupt),
            };
        }
        6 => {
            *authority_pending = match record[1] {
                0 => false,
                1 => true,
                _ => return Err(JournalError::Corrupt),
            };
        }
        _ => return Err(JournalError::Corrupt),
    }
    Ok(())
}

fn encode_intent(intent: &Intent, out: &mut [u8; RECORD_LEN]) {
    out[0] = 1;
    write_u128(out, 1, intent.action.operation);
    write_u128(out, 17, intent.action.fingerprint);
    write_u128(out, 33, intent.action.observation);
    for (offset, value) in [
        (49, intent.action.epochs.generation),
        (57, intent.action.epochs.fence),
        (65, intent.action.epochs.controller),
        (73, intent.action.epochs.geometry),
        (81, intent.lease_deadline),
    ] {
        write_u64(out, offset, value);
    }
    out[89] = u8::from(intent.correction);
}

fn delivery_code(delivery: Delivery) -> u8 {
    match delivery {
        Delivery::NotDispatched => 0,
        Delivery::Uncertain => 1,
        Delivery::Delivered => 2,
        Delivery::Conflict => 3,
    }
}
fn decode_delivery(code: u8) -> Option<Delivery> {
    Some(match code {
        0 => Delivery::NotDispatched,
        1 => Delivery::Uncertain,
        2 => Delivery::Delivered,
        3 => Delivery::Conflict,
        _ => return None,
    })
}
fn verification_code(verification: Verification) -> u8 {
    match verification {
        Verification::Pending => 0,
        Verification::Verified => 1,
        Verification::Unverified => 2,
        Verification::Failed => 3,
    }
}
fn decode_verification(code: u8) -> Option<Verification> {
    Some(match code {
        0 => Verification::Pending,
        1 => Verification::Verified,
        2 => Verification::Unverified,
        3 => Verification::Failed,
        _ => return None,
    })
}
fn write_u128(out: &mut [u8], offset: usize, n: u128) {
    out[offset..offset + 16].copy_from_slice(&n.to_le_bytes());
}
fn read_u128(input: &[u8], offset: usize) -> u128 {
    u128::from_le_bytes(input[offset..offset + 16].try_into().unwrap())
}
fn write_u64(out: &mut [u8], offset: usize, n: u64) {
    out[offset..offset + 8].copy_from_slice(&n.to_le_bytes());
}
fn read_u64(input: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(input[offset..offset + 8].try_into().unwrap())
}
fn io_error(error: io::Error) -> JournalError {
    JournalError::Io(error.to_string())
}

#[cfg(unix)]
fn same_file(opened: &std::fs::Metadata, path: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    opened.dev() == path.dev() && opened.ino() == path.ino()
}

#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn sync_parent(path: &Path) -> Result<(), JournalError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(io_error)
}

#[cfg(not(unix))]
fn sync_parent(_: &Path) -> Result<(), JournalError> {
    Ok(())
}

#[cfg(test)]
mod tests;
