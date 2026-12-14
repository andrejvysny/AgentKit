#![cfg(test)]
use super::*;
use crate::{Epochs, InjectResult, Observation, OperationId};
use std::collections::BTreeMap;

#[derive(Default)]
struct Bridge {
    now: Tick,
    injected: Vec<OperationId>,
    receipts: BTreeMap<OperationId, (u128, Delivery)>,
    next: InjectResult,
}
impl Transport for Bridge {
    fn monotonic_now(&self) -> Tick {
        self.now
    }
    fn revoke(&mut self, _: Epochs) -> bool {
        true
    }
    fn release_all_inputs(&mut self, _: Epochs) -> bool {
        true
    }
    fn inject(&mut self, action: Action, _: Tick) -> InjectResult {
        self.injected.push(action.operation);
        self.receipts
            .insert(action.operation, (action.fingerprint, Delivery::Delivered));
        self.next
    }
    fn lookup_receipt(&self, operation: OperationId, fingerprint: u128) -> Option<Delivery> {
        self.receipts
            .get(&operation)
            .filter(|(stored, _)| *stored == fingerprint)
            .map(|(_, delivery)| *delivery)
    }
    fn stop(&mut self) -> bool {
        true
    }
}

fn setup() -> (Session, Bridge, Action) {
    let epochs = Epochs {
        generation: 1,
        fence: 1,
        controller: 1,
        geometry: 1,
    };
    let mut session = Session::new(epochs, 100, 10);
    session.grant_agent(true).unwrap();
    let bridge = Bridge {
        now: 1,
        next: InjectResult::Acknowledged,
        ..Default::default()
    };
    let observation: Observation = session.observe(&bridge).unwrap();
    let action = Action {
        operation: 44,
        fingerprint: 9_901,
        observation: observation.id,
        epochs,
    };
    (session, bridge, action)
}

fn temp_path(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "agentkit-screen-{label}-{}-{}.wal",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

struct FailDelivery {
    inner: FileJournal,
    fail_intent: bool,
    fail_delivery: bool,
}
impl IntentJournal for FailDelivery {
    fn intents(&self) -> &BTreeMap<u128, Intent> {
        self.inner.intents()
    }
    fn corrections_remaining(&self) -> Option<u8> {
        self.inner.corrections_remaining()
    }
    fn stop_pending(&self) -> bool {
        self.inner.stop_pending()
    }
    fn authority_pending(&self) -> bool {
        self.inner.authority_pending()
    }
    fn put_intent(&mut self, intent: Intent) -> Result<(), JournalError> {
        if self.fail_intent {
            return Err(JournalError::Io("injected intent failure".into()));
        }
        self.inner.put_intent(intent)
    }
    fn put_delivery(&mut self, operation: u128, delivery: Delivery) -> Result<(), JournalError> {
        if self.fail_delivery {
            return Err(JournalError::Io("injected outcome failure".into()));
        }
        self.inner.put_delivery(operation, delivery)
    }
    fn put_verification(
        &mut self,
        operation: u128,
        verification: Verification,
    ) -> Result<(), JournalError> {
        self.inner.put_verification(operation, verification)
    }
    fn put_corrections_remaining(&mut self, remaining: Option<u8>) -> Result<(), JournalError> {
        self.inner.put_corrections_remaining(remaining)
    }
    fn put_stop_pending(&mut self, pending: bool) -> Result<(), JournalError> {
        self.inner.put_stop_pending(pending)
    }
    fn put_authority_pending(&mut self, pending: bool) -> Result<(), JournalError> {
        self.inner.put_authority_pending(pending)
    }
}

#[test]
fn restart_recovers_dispatched_intent_by_lookup_and_deduplicates() {
    let path = temp_path("restart");
    let (session, mut bridge, action) = setup();
    let journal = FailDelivery {
        inner: FileJournal::open(&path).unwrap(),
        fail_intent: false,
        fail_delivery: true,
    };
    let mut controller = DurableController::new(session, journal);
    assert_eq!(controller.act(&mut bridge, action), Err(Error::Persistence));
    assert_eq!(bridge.injected, [44]);
    drop(controller);

    let session = Session::new(action.epochs, 100, 10);
    let journal = FileJournal::open(&path).unwrap();
    let mut restarted = DurableController::new(session, journal);
    restarted.recover(&mut bridge).unwrap();
    assert_eq!(restarted.receipt(44).unwrap().delivery, Delivery::Delivered);
    assert_eq!(
        restarted.act(&mut bridge, action).unwrap().delivery,
        Delivery::Delivered
    );
    assert_eq!(bridge.injected, [44]);
    let _ = std::fs::remove_file(path);
}

#[test]
fn recovery_clears_the_live_sessions_uncertainty_without_resending() {
    let path = temp_path("session-recovery");
    let (session, mut bridge, action) = setup();
    bridge.next = InjectResult::AckLost;
    let journal = FileJournal::open(&path).unwrap();
    let mut controller = DurableController::new(session, journal);
    assert_eq!(
        controller.act(&mut bridge, action).unwrap().delivery,
        Delivery::Uncertain
    );
    assert!(controller.session.has_uncertain_effect());
    controller.recover(&mut bridge).unwrap();
    assert!(!controller.session.has_uncertain_effect());
    assert_eq!(
        controller.receipt(action.operation).unwrap().delivery,
        Delivery::Delivered
    );
    assert_eq!(bridge.injected, [action.operation]);
    let _ = std::fs::remove_file(path);
}

#[test]
fn two_corrections_are_durable_and_a_third_is_refused() {
    let path = temp_path("corrections");
    let (session, mut bridge, first_action) = setup();
    let journal = FileJournal::open(&path).unwrap();
    let mut controller = DurableController::new(session, journal);
    controller.act(&mut bridge, first_action).unwrap();
    assert_eq!(
        controller
            .act(
                &mut bridge,
                Action {
                    fingerprint: first_action.fingerprint + 1,
                    ..first_action
                }
            )
            .unwrap()
            .delivery,
        Delivery::Conflict
    );
    controller
        .verify(first_action.operation, Verification::Failed)
        .unwrap();
    assert_eq!(controller.journal.corrections_remaining(), Some(2));

    for operation in [45, 46] {
        let observation = controller.observe(&bridge).unwrap();
        let correction = Action {
            operation,
            fingerprint: 10_000 + operation,
            observation: observation.id,
            epochs: observation.epochs,
        };
        controller.act(&mut bridge, correction).unwrap();
        assert!(controller.journal.intents()[&operation].correction);
        controller.verify(operation, Verification::Failed).unwrap();
    }
    assert_eq!(controller.journal.corrections_remaining(), Some(0));
    let observation = controller.observe(&bridge).unwrap();
    let third = Action {
        operation: 47,
        fingerprint: 10_047,
        observation: observation.id,
        epochs: observation.epochs,
    };
    assert_eq!(
        controller.act(&mut bridge, third),
        Err(Error::CorrectionLimit)
    );
    assert_eq!(bridge.injected, [44, 45, 46]);
    drop(controller);

    let reopened = FileJournal::open(&path).unwrap();
    assert_eq!(reopened.corrections_remaining(), Some(0));
    assert_eq!(reopened.intents()[&45].verification, Verification::Failed);
    let _ = std::fs::remove_file(path);
}

#[test]
fn interrupted_handoff_recovery_stops_before_new_admission() {
    let path = temp_path("handoff-recovery");
    let (session, mut bridge, _) = setup();
    {
        let mut journal = FileJournal::open(&path).unwrap();
        journal.put_authority_pending(true).unwrap();
    }
    let journal = FileJournal::open(&path).unwrap();
    let mut controller = DurableController::new(session, journal);
    assert_eq!(controller.grant_agent(true), Err(Error::State));
    controller.recover(&mut bridge).unwrap();
    assert_eq!(controller.session.lifecycle(), crate::Lifecycle::Stopped);
    assert!(!controller.journal.authority_pending());
    assert!(!controller.journal.stop_pending());
    let _ = std::fs::remove_file(path);
}

#[test]
fn failed_intent_storage_never_dispatches() {
    let path = temp_path("intent-failure");
    let (session, mut bridge, action) = setup();
    let journal = FailDelivery {
        inner: FileJournal::open(&path).unwrap(),
        fail_intent: true,
        fail_delivery: false,
    };
    let mut controller = DurableController::new(session, journal);
    assert_eq!(controller.act(&mut bridge, action), Err(Error::Persistence));
    assert!(bridge.injected.is_empty());
    let _ = std::fs::remove_file(path);
}

#[test]
fn incomplete_final_record_is_discarded_on_reopen() {
    let path = temp_path("torn");
    {
        let mut journal = FileJournal::open(&path).unwrap();
        let (_, _, action) = setup();
        journal
            .put_intent(Intent {
                action,
                lease_deadline: 100,
                delivery: None,
                verification: Verification::Pending,
                correction: false,
            })
            .unwrap();
    }
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[1, 2, 3])
        .unwrap();
    let journal = FileJournal::open(&path).unwrap();
    assert_eq!(journal.intents().len(), 1);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), RECORD_LEN as u64);
    let _ = std::fs::remove_file(path);
}

#[test]
fn journal_lock_refuses_a_second_controller() {
    let path = temp_path("locked");
    let first = FileJournal::open(&path).unwrap();
    assert_eq!(
        FileJournal::open(&path).err(),
        Some(JournalError::AlreadyOpen)
    );
    drop(first);
    assert!(FileJournal::open(&path).is_ok());
    let _ = std::fs::remove_file(path);
}

#[test]
fn complete_corrupt_record_fails_closed() {
    let path = temp_path("corrupt");
    let (session, _, action) = setup();
    let mut controller = DurableController::new(session, FileJournal::open(&path).unwrap());
    let intent = Intent {
        action,
        lease_deadline: 100,
        delivery: None,
        verification: Verification::Pending,
        correction: false,
    };
    controller.journal.put_intent(intent).unwrap();
    drop(controller);
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0)).unwrap();
    file.write_all(&[0xFF]).unwrap();
    assert_eq!(FileJournal::open(&path).err(), Some(JournalError::Corrupt));
    let _ = std::fs::remove_file(path);
}

#[test]
fn poisoned_journal_requires_reopen_before_further_appends() {
    let path = temp_path("poisoned");
    let (_, _, action) = setup();
    let mut journal = FileJournal::open(&path).unwrap();
    journal.poisoned = true; // Models any write or sync failure after append begins.
    let intent = Intent {
        action,
        lease_deadline: 100,
        delivery: None,
        verification: Verification::Pending,
        correction: false,
    };
    assert!(journal.put_intent(intent).is_err());
    assert!(journal.put_intent(intent).is_err());
    drop(journal);
    let reopened = FileJournal::open(&path).unwrap();
    assert!(reopened.intents().is_empty());
    let _ = std::fs::remove_file(path);
}

#[test]
#[cfg(unix)]
fn journal_enforces_private_regular_single_link_file() {
    use std::os::unix::fs::PermissionsExt;
    let path = temp_path("file-policy");
    drop(FileJournal::open(&path).unwrap());
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let symlink_path = temp_path("symlink");
    std::os::unix::fs::symlink(&path, &symlink_path).unwrap();
    assert_eq!(
        FileJournal::open(&symlink_path).err(),
        Some(JournalError::UnsafeFile)
    );
    let hardlink_path = temp_path("hardlink");
    std::fs::hard_link(&path, &hardlink_path).unwrap();
    assert_eq!(
        FileJournal::open(&hardlink_path).err(),
        Some(JournalError::UnsafeFile)
    );
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(symlink_path);
    let _ = std::fs::remove_file(hardlink_path);
}

#[test]
fn journal_size_is_bounded_before_read_and_append() {
    let oversized = temp_path("oversized");
    std::fs::File::create(&oversized)
        .unwrap()
        .set_len(MAX_JOURNAL_BYTES + 1)
        .unwrap();
    assert_eq!(
        FileJournal::open(&oversized).err(),
        Some(JournalError::TooLarge)
    );
    let _ = std::fs::remove_file(oversized);

    let path = temp_path("append-limit");
    let mut journal = FileJournal::open(&path).unwrap();
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(MAX_JOURNAL_BYTES).unwrap();
    let (_, _, action) = setup();
    assert_eq!(
        journal.put_intent(Intent {
            action,
            lease_deadline: 100,
            delivery: None,
            verification: Verification::Pending,
            correction: false,
        }),
        Err(JournalError::TooLarge)
    );
    drop(journal);
    let _ = std::fs::remove_file(path);
}
