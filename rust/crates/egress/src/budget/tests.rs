use std::time::Duration;

use super::{Ledger, Spent};

const HOUR: Duration = Duration::from_secs(3600);
const HOUR_MS: i64 = 3_600_000;

#[test]
fn host_budget_stops_one_host_and_not_another() {
    let mut ledger = Ledger::new(HOUR, 100, 10);
    assert_eq!(ledger.take("a.test", 6, 0), (6, None));
    assert_eq!(ledger.take("a.test", 6, 0), (4, Some(Spent::Host)));
    assert_eq!(ledger.take("a.test", 1, 0), (0, Some(Spent::Host)));
    assert_eq!(ledger.exhausted("a.test", 0), Some(Spent::Host));
    assert_eq!(ledger.exhausted("b.test", 0), None);
    assert_eq!(ledger.take("b.test", 10, 0), (10, None));
}

#[test]
fn total_budget_stops_every_host() {
    let mut ledger = Ledger::new(HOUR, 15, 10);
    assert_eq!(ledger.take("a.test", 10, 0), (10, None));
    assert_eq!(ledger.take("b.test", 10, 0), (5, Some(Spent::Total)));
    assert_eq!(ledger.exhausted("c.test", 0), Some(Spent::Total));
    assert_eq!(ledger.take("c.test", 1, 0), (0, Some(Spent::Total)));
}

#[test]
fn exactly_spent_is_exhausted_but_not_over() {
    let mut ledger = Ledger::new(HOUR, 100, 10);
    assert_eq!(ledger.take("a.test", 10, 0), (10, None));
    assert_eq!(ledger.exhausted("a.test", 0), Some(Spent::Host));
    assert_eq!(ledger.take("a.test", 0, 0), (0, None));
}

#[test]
fn a_later_window_starts_from_zero() {
    let mut ledger = Ledger::new(HOUR, 100, 10);
    assert_eq!(ledger.take("a.test", 10, 5).0, 10);
    assert_eq!(ledger.exhausted("a.test", HOUR_MS - 1), Some(Spent::Host));
    assert_eq!(ledger.exhausted("a.test", HOUR_MS), None);
    assert_eq!(ledger.take("a.test", 10, HOUR_MS).0, 10);
}

#[test]
fn a_clock_that_goes_back_never_resets() {
    let mut ledger = Ledger::new(HOUR, 100, 10);
    assert_eq!(ledger.take("a.test", 10, 5 * HOUR_MS).0, 10);
    assert_eq!(ledger.exhausted("a.test", 0), Some(Spent::Host));
    assert_eq!(ledger.exhausted("a.test", -HOUR_MS), Some(Spent::Host));
    assert_eq!(
        ledger.take("a.test", 1, 4 * HOUR_MS),
        (0, Some(Spent::Host))
    );
}

#[test]
fn checking_adds_no_host_entry() {
    let mut ledger = Ledger::new(HOUR, 100, 10);
    for n in 0..50 {
        let _ = ledger.exhausted(&format!("h{n}.test"), 0);
    }
    assert!(ledger.host_used.is_empty());
}

#[test]
fn take_all_reserves_everything_or_nothing() {
    let mut ledger = Ledger::new(HOUR, 28, 10);
    assert_eq!(ledger.take_all("a.test", 8, 0), Ok(()));
    assert_eq!(ledger.take_all("a.test", 3, 0), Err(Spent::Host));
    assert_eq!(ledger.take("a.test", 2, 0), (2, None), "nothing was taken");
    assert_eq!(ledger.take_all("b.test", 10, 0), Ok(()));
    assert_eq!(ledger.take_all("c.test", 9, 0), Err(Spent::Total));
    assert_eq!(ledger.take_all("c.test", 8, 0), Ok(()));
}

#[test]
fn upload_limits_survive_restart_and_clock_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace");
    let open = || Ledger::new(HOUR, 15, 10).restore(Some(&path)).unwrap();
    let mut first = open();
    first.take_all("a.test", 9, HOUR_MS).unwrap();
    drop(first);
    let mut second = open();
    assert_eq!(second.take("a.test", 10, 0), (1, Some(Spent::Host)));
    assert_eq!(second.take("b.test", 7, HOUR_MS), (5, Some(Spent::Total)));
    drop(second);
    let mut third = open();
    assert_eq!(third.exhausted("c.test", HOUR_MS), Some(Spent::Total));
    assert_eq!(third.take_all("c.test", 10, 2 * HOUR_MS), Ok(()));
    drop(third);
    assert_eq!(open().exhausted("c.test", 2 * HOUR_MS), Some(Spent::Host));
}

#[test]
fn corrupt_or_unwritable_upload_ledger_cannot_grant_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace");
    let open = || Ledger::new(HOUR, 15, 10).restore(Some(&path));
    let mut ledger = open().unwrap();
    ledger.take_all("a.test", 3, 0).unwrap();
    let snapshot = dir.path().join("workspace.uploads");
    std::fs::write(&snapshot, b"truncated").unwrap();
    assert!(open().is_err());
    std::fs::create_dir(dir.path().join("workspace.uploads.next")).unwrap();
    assert_eq!(ledger.take("a.test", 1, 0), (0, Some(Spent::Total)));
    assert_eq!(ledger.take_all("a.test", 1, HOUR_MS), Err(Spent::Total));
}

const MIB: u64 = 1 << 20;

#[test]
fn uploads_are_saved_once_per_block_and_other_hosts_keep_the_total() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace");
    let open = || {
        let ledger = Ledger::new(HOUR, 16 * MIB, 4 * MIB);
        ledger.restore(Some(&path)).unwrap()
    };
    let mut ledger = open();
    // A host's block is 64 KiB here, the total's 256 KiB.
    let chunk = 16 * 1024;
    assert!(ledger.writes("a.test", chunk, 0));
    assert_eq!(ledger.take("a.test", chunk, 0), (chunk, None));
    for _ in 1..4 {
        assert!(!ledger.writes("a.test", chunk, 0));
        assert_eq!(ledger.take("a.test", chunk, 0), (chunk, None));
    }
    assert!(ledger.writes("a.test", 1, 0), "the next block");
    // Blocks reserved for many hosts are not charged to the total.
    for n in 0..400 {
        assert_eq!(ledger.take(&format!("h{n}.test"), 1, 0), (1, None));
    }
    assert_eq!(ledger.total_used, 4 * chunk + 400);
    // A crash loses less than a block of each count.
    drop(ledger);
    let mut restarted = open();
    assert_eq!(restarted.total_used, 256 * 1024);
    assert_eq!(restarted.take("a.test", 4 * MIB, 0).0, 4 * MIB - 64 * 1024);
    // A clean end is exact.
    assert_eq!(restarted.take("b.test", 5, 0), (5, None));
    restarted.close();
    assert_eq!(restarted.take("b.test", 5, 0), (0, Some(Spent::Total)));
    let mut reopened = open();
    assert_eq!(reopened.take("b.test", 4 * MIB, 0).0, 4 * MIB - 5);
}

#[test]
fn a_changed_window_keeps_upload_counts_until_the_old_window_ends() {
    let day = 24 * HOUR;
    for (from, to) in [(day, HOUR), (HOUR, day)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace");
        let open = |window| Ledger::new(window, 15, 10).restore(Some(&path));
        let mut ledger = open(from).unwrap();
        assert_eq!(ledger.take("a.test", 8, 2 * HOUR_MS), (8, None));
        drop(ledger);
        let mut changed = open(to).expect("a changed window is no corruption");
        let late = 24 * HOUR_MS - 1;
        assert_eq!(changed.take("a.test", 9, 2 * HOUR_MS).0, 2);
        assert_eq!(changed.take("b.test", 9, late), (5, Some(Spent::Total)));
        assert_eq!(changed.take("a.test", 10, late + 1), (10, None));
    }
}
