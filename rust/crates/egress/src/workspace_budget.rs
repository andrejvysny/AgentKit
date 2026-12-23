//! Workspace byte accounting, both directions together, within the proxy's
//! window (fixed and aligned as in [`crate::budget`]). Bytes are reserved in
//! the ledger file, a block at a time, before they are forwarded, so a crash
//! can spend capacity early but can never refund forwarded bytes.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agentkit_kernel::Runtime;

use crate::durable::{self, Offload};
use crate::error::EgressError;

const MAGIC: &[u8; 8] = b"AKTOTL01";
/// Magic, window length, window index and count.
const RECORD: usize = 32;
/// The count alone, as written before it had a window.
const UNWINDOWED: usize = 8;

/// The budget as the proxy's connections share it.
pub(crate) struct SharedBudget {
    budget: Offload<Budget>,
    clock: Arc<dyn Runtime>,
}

impl SharedBudget {
    pub(crate) fn new(budget: Budget, clock: Arc<dyn Runtime>) -> Self {
        Self {
            budget: Offload::new(budget),
            clock,
        }
    }

    /// [`Budget::take`], and whether these bytes were the last ones or more
    /// than was left: the caller ends its tunnel, once it wrote them.
    pub(crate) async fn take(&self, want: usize) -> (usize, bool) {
        let now = self.clock.now_ms();
        let taken = self.budget.run(
            |budget| budget.writes(want, now),
            move |budget| {
                let granted = budget.take(want, now);
                (granted, want > 0 && budget.spent(now))
            },
        );
        taken.await.unwrap_or((0, true))
    }

    pub(crate) async fn spent(&self) -> bool {
        let now = self.clock.now_ms();
        self.budget.lock().await.spent(now)
    }

    /// [`Budget::close`], after any write a dropped connection left behind.
    pub(crate) async fn close(&self) {
        let _ = self.budget.run(|_| true, Budget::close).await;
    }
}

pub(crate) struct Budget {
    limit: u64,
    window_ms: i64,
    /// Index of the current window.
    window: i64,
    used: u64,
    /// The count in the ledger file: `used` or up to a block more.
    saved: u64,
    failed: bool,
    ledger: Option<Ledger>,
}

struct Ledger {
    path: PathBuf,
    _lock: File,
}

impl Budget {
    pub(crate) fn new(
        limit: u64,
        window: Duration,
        path: Option<&Path>,
        now_ms: i64,
    ) -> Result<Self, EgressError> {
        let window_ms = durable::window_ms(window);
        let mut budget = Self {
            limit,
            window_ms,
            window: now_ms.div_euclid(window_ms),
            used: 0,
            saved: 0,
            failed: false,
            ledger: None,
        };
        if let Some(path) = path {
            budget.open(path).map_err(EgressError::BudgetLedger)?;
        }
        Ok(budget)
    }

    /// Lock the workspace's ledger and take over its count.
    fn open(&mut self, path: &Path) -> io::Result<()> {
        let mut lock_name: OsString = path.as_os_str().to_owned();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);
        check_private_parent(path.parent().unwrap_or_else(|| Path::new(".")))?;
        check_private_file_if_exists(&lock_path)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(lock_path)?;
        check_owned_private_file(&lock)?;
        if !agentkit_sys::try_lock_exclusive(&lock).map_err(io::Error::other)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another proxy owns this workspace budget",
            ));
        }
        let (window, used) = read_count(path, self.window_ms)?;
        self.ledger = Some(Ledger {
            path: path.to_owned(),
            _lock: lock,
        });
        self.used = used;
        self.saved = used;
        match window {
            Some(window) => self.window = window,
            // A new or unwindowed count belongs to the current window. Saved
            // now, so that restarts cannot move it on from window to window.
            None => self.save(used)?,
        }
        Ok(())
    }

    /// Start a new window if `now_ms` lies past the current one.
    fn roll(&mut self, now_ms: i64) {
        let index = now_ms.div_euclid(self.window_ms);
        if index > self.window {
            self.window = index;
            self.used = 0;
            self.saved = 0;
        }
    }

    /// The count after granting as much of `want` as is left.
    fn after(&self, want: usize) -> u64 {
        if self.failed {
            return self.used;
        }
        let want = u64::try_from(want).unwrap_or(u64::MAX);
        self.used + want.min(self.limit.saturating_sub(self.used))
    }

    /// Whether [`Self::take`] will write the ledger file.
    fn writes(&mut self, want: usize, now_ms: i64) -> bool {
        self.roll(now_ms);
        self.ledger.is_some() && self.after(want) > self.saved
    }

    /// Reserve up to `want`; disk errors fail closed. Reservations are made
    /// before writing to the destination and are deliberately never refunded.
    pub(crate) fn take(&mut self, want: usize, now_ms: i64) -> usize {
        let writes = self.writes(want, now_ms);
        let used = self.after(want);
        if writes && self.save(durable::reserved(self.limit, used)).is_err() {
            self.failed = true;
            return 0;
        }
        let granted = used - self.used;
        self.used = used;
        usize::try_from(granted).unwrap_or(usize::MAX)
    }

    pub(crate) fn spent(&mut self, now_ms: i64) -> bool {
        self.roll(now_ms);
        self.failed || self.used >= self.limit
    }

    /// Give the unused rest of the saved block back, then give up the ledger
    /// and its workspace lock. Nothing is granted any more.
    fn close(&mut self) {
        if !self.failed && self.saved > self.used {
            // A failed write leaves the higher count.
            let _ = self.save(self.used);
        }
        self.failed = true;
        self.ledger = None;
    }

    /// Replace the record atomically and sync both file and directory. A
    /// failed rename does not permit any bytes to be forwarded.
    fn save(&mut self, count: u64) -> io::Result<()> {
        if let Some(ledger) = &self.ledger {
            let mut record = Vec::with_capacity(RECORD);
            record.extend_from_slice(MAGIC);
            record.extend_from_slice(&self.window_ms.to_le_bytes());
            record.extend_from_slice(&self.window.to_le_bytes());
            record.extend_from_slice(&count.to_le_bytes());
            write_snapshot(&ledger.path, &record)?;
        }
        self.saved = count;
        Ok(())
    }
}

/// The saved count and its window in lengths of `window_ms`, or no window
/// for a missing ledger (nothing used) and one from before windows.
fn read_count(path: &Path, window_ms: i64) -> io::Result<(Option<i64>, u64)> {
    check_private_file_if_exists(path)?;
    let mut bytes = Vec::with_capacity(RECORD + 1);
    match File::open(path) {
        Ok(file) => file.take(RECORD as u64 + 1).read_to_end(&mut bytes)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((None, 0)),
        Err(error) => return Err(error),
    };
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid budget ledger");
    let field = |at: usize| -> io::Result<[u8; 8]> {
        let field = bytes.get(at..at + 8).ok_or_else(invalid)?;
        field.try_into().map_err(|_| invalid())
    };
    if bytes.len() == UNWINDOWED {
        return Ok((None, u64::from_le_bytes(field(0)?)));
    }
    let saved_ms = i64::from_le_bytes(field(8)?);
    if bytes.len() != RECORD || !bytes.starts_with(MAGIC) || saved_ms < 1 {
        return Err(invalid());
    }
    let window = durable::carried(saved_ms, i64::from_le_bytes(field(16)?), window_ms);
    Ok((Some(window), u64::from_le_bytes(field(24)?)))
}

/// Both ledgers are protected by the same workspace lock.
pub(super) fn write_snapshot(path: &Path, bytes: &[u8]) -> io::Result<()> {
    check_private_file_if_exists(path)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".next");
    let temporary = PathBuf::from(temporary);
    match fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)?;
    File::open(parent)?.sync_all()
}

fn check_private_parent(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    let owner = agentkit_sys::effective_uid().map_err(io::Error::other)?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != owner
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "network budget directory must be owned and mode 0700",
        ));
    }
    Ok(())
}

pub(super) fn check_private_file_if_exists(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            let owner = agentkit_sys::effective_uid().map_err(io::Error::other)?;
            if !metadata.is_file()
                || metadata.file_type().is_symlink()
                || metadata.uid() != owner
                || metadata.mode() & 0o077 != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "network budget ledger must be a private owned file",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn check_owned_private_file(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    let owner = agentkit_sys::effective_uid().map_err(io::Error::other)?;
    if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "network budget lock must be a private owned file",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn ledger_survives_reopen_and_excludes_a_second_proxy() {
        let directory = tempfile::tempdir().expect("directory");
        // `tempdir` follows the umask; the ledger only accepts mode 0700.
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
            .expect("private directory");
        let path = directory.path().join("budget");
        let open = || Budget::new(10, HOUR, Some(&path), 0);
        let mut first = open().expect("first owner");
        assert_eq!(first.take(7, 0), 7);
        assert!(open().is_err(), "double open allowed");
        drop(first);

        let mut restarted = open().expect("restart");
        assert_eq!(restarted.take(7, 0), 3);
        assert!(restarted.spent(0));
        drop(restarted);

        let mut exhausted = open().expect("second restart");
        assert_eq!(exhausted.take(1, 0), 0);
    }

    const HOUR_MS: i64 = 3_600_000;
    const DAY: Duration = Duration::from_secs(24 * 3600);
    const MIB: usize = 1 << 20;

    /// A private directory and the ledger path in it.
    fn ledger() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("directory");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
            .expect("private directory");
        let path = directory.path().join("budget");
        (directory, path)
    }

    #[test]
    fn the_budget_comes_back_with_a_later_window_and_not_with_a_restart() {
        let (_directory, path) = ledger();
        let open = |now| Budget::new(10, HOUR, Some(&path), now).expect("open");
        assert_eq!(open(5).take(12, 5), 10);
        assert!(open(HOUR_MS - 1).spent(HOUR_MS - 1), "the same window");
        let mut budget = open(HOUR_MS);
        assert!(!budget.spent(HOUR_MS));
        assert_eq!(budget.take(4, HOUR_MS), 4);
        assert_eq!(budget.take(1, 0), 1, "an earlier clock resets nothing");
        drop(budget);
        assert_eq!(open(0).take(10, 0), 5);
        assert_eq!(open(HOUR_MS).take(1, HOUR_MS), 0);
        // In memory alone the window works the same.
        let mut memory = Budget::new(10, HOUR, None, 0).expect("memory");
        assert_eq!(memory.take(12, 0), 10);
        assert!(memory.spent(HOUR_MS - 1));
        assert_eq!(memory.take(12, HOUR_MS), 10);
    }

    #[test]
    fn a_count_from_before_windows_stays_for_one_window() {
        let (_directory, path) = ledger();
        write_snapshot(&path, &10_u64.to_le_bytes()).expect("old ledger");
        let open = |now| Budget::new(10, HOUR, Some(&path), now).expect("open");
        assert!(open(5 * HOUR_MS).spent(5 * HOUR_MS));
        assert!(open(6 * HOUR_MS - 1).spent(6 * HOUR_MS - 1));
        // The first restart fixed its window, so a later one ends it.
        assert_eq!(open(6 * HOUR_MS).take(3, 6 * HOUR_MS), 3);
    }

    #[test]
    fn a_changed_window_keeps_the_count_until_the_old_window_ends() {
        for (from, to) in [(DAY, HOUR), (HOUR, DAY)] {
            let (_directory, path) = ledger();
            let open = |window, now| Budget::new(10, window, Some(&path), now).expect("open");
            assert_eq!(open(from, 2 * HOUR_MS).take(7, 2 * HOUR_MS), 7);
            let mut changed = open(to, 2 * HOUR_MS);
            assert_eq!(changed.take(9, 2 * HOUR_MS), 3, "not refilled");
            assert!(changed.spent(24 * HOUR_MS - 1));
            assert!(!changed.spent(24 * HOUR_MS));
        }
    }

    #[test]
    fn a_broken_ledger_is_refused() {
        let (_directory, path) = ledger();
        let mut record = MAGIC.to_vec();
        record.extend([0; 24]);
        for bytes in [&b"short"[..], &[0; 32], &record, &[1; 33]] {
            write_snapshot(&path, bytes).expect("write");
            assert!(Budget::new(10, HOUR, Some(&path), 0).is_err(), "{bytes:?}");
        }
    }

    #[test]
    fn the_ledger_is_written_once_per_block_and_a_crash_loses_less_than_one() {
        let (_directory, path) = ledger();
        let limit = 1_u64 << 30;
        let open = || Budget::new(limit, HOUR, Some(&path), 0).expect("open");
        // Every write replaces the file, so its inode tells writes apart.
        let inode = || fs::metadata(&path).expect("ledger").ino();
        let mut budget = open();
        let chunk = MIB / 64;
        assert_eq!(budget.take(chunk, 0), chunk);
        let first = inode();
        for _ in 1..64 {
            assert!(!budget.writes(chunk, 0));
            assert_eq!(budget.take(chunk, 0), chunk);
        }
        assert_eq!(inode(), first, "one write for the whole block");
        assert!(budget.writes(1, 0));
        assert_eq!(budget.take(1, 0), 1);
        assert_ne!(inode(), first);
        // A crash: the reserved block is spent, nothing more.
        drop(budget);
        let mut restarted = open();
        assert_eq!(restarted.used, 2 * MIB as u64);
        assert_eq!(restarted.take(5, 0), 5);
        // A clean end gives the rest back.
        restarted.close();
        assert_eq!(restarted.take(1, 0), 0);
        assert_eq!(open().used, 2 * MIB as u64 + 5);
    }

    #[test]
    fn crashes_never_grant_more_than_the_budget() {
        let (_directory, path) = ledger();
        // Blocks of 10 bytes, grants of 7.
        let limit = 640_u64;
        let (mut granted, mut crashes) = (0, 0);
        loop {
            let mut budget = Budget::new(limit, HOUR, Some(&path), 0).expect("open");
            if budget.spent(0) {
                break;
            }
            for _ in 0..3 {
                granted += budget.take(7, 0) as u64;
            }
            crashes += 1;
        }
        assert!(granted <= limit, "{granted}");
        assert!(granted + crashes * 9 >= limit, "{granted} {crashes}");
    }

    #[tokio::test]
    async fn a_failed_write_grants_nothing() {
        let (_directory, path) = ledger();
        let budget = Budget::new(10, HOUR, Some(&path), 0).expect("open");
        let budget = SharedBudget::new(budget, Arc::new(agentkit_kernel::SystemRuntime));
        fs::create_dir(path.with_extension("next")).expect("in the way");
        assert_eq!(budget.take(1).await, (0, true));
        assert!(budget.spent().await);
    }
}
