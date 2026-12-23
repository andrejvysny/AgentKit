//! Workspace byte accounting. A reservation is durable before forwarding,
//! so a crash can spend capacity early but can never refund forwarded bytes.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::error::EgressError;

pub(crate) struct Budget {
    limit: u64,
    used: AtomicU64,
    failed: AtomicBool,
    ledger: Option<Ledger>,
}

struct Ledger {
    path: PathBuf,
    serial: Mutex<()>,
    _lock: File,
}

impl Budget {
    pub(crate) fn new(limit: u64, path: Option<&Path>) -> Result<Self, EgressError> {
        let (used, ledger) = match path {
            Some(path) => {
                let mut lock_name: OsString = path.as_os_str().to_owned();
                lock_name.push(".lock");
                let lock_path = PathBuf::from(lock_name);
                check_private_parent(path.parent().unwrap_or_else(|| Path::new(".")))
                    .map_err(EgressError::BudgetLedger)?;
                check_private_file_if_exists(&lock_path).map_err(EgressError::BudgetLedger)?;
                let lock = OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .mode(0o600)
                    .open(lock_path)
                    .map_err(EgressError::BudgetLedger)?;
                check_owned_private_file(&lock).map_err(EgressError::BudgetLedger)?;
                let acquired = agentkit_sys::try_lock_exclusive(&lock)
                    .map_err(|error| EgressError::BudgetLedger(io::Error::other(error)))?;
                if !acquired {
                    return Err(EgressError::BudgetLedger(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "another proxy owns this workspace budget",
                    )));
                }
                let used = read_or_create(path).map_err(EgressError::BudgetLedger)?;
                (
                    used,
                    Some(Ledger {
                        path: path.to_owned(),
                        serial: Mutex::new(()),
                        _lock: lock,
                    }),
                )
            }
            None => (0, None),
        };
        Ok(Self {
            limit,
            used: AtomicU64::new(used.min(limit)),
            failed: AtomicBool::new(used > limit),
            ledger,
        })
    }

    /// Reserve up to `want`; disk errors fail closed. Reservations are made
    /// before writing to the destination and are deliberately never refunded.
    pub(crate) fn take(&self, want: usize) -> usize {
        if self.failed.load(Ordering::Acquire) {
            return 0;
        }
        let want = u64::try_from(want).unwrap_or(u64::MAX);
        let Some(ledger) = &self.ledger else {
            return self.take_memory(want);
        };
        let _serial = ledger.serial.lock().unwrap_or_else(|p| p.into_inner());
        let used = self.used.load(Ordering::Acquire);
        let granted = want.min(self.limit.saturating_sub(used));
        if granted == 0 {
            return 0;
        }
        if write_used(&ledger.path, used + granted).is_err() {
            self.failed.store(true, Ordering::Release);
            return 0;
        }
        self.used.store(used + granted, Ordering::Release);
        usize::try_from(granted).unwrap_or(usize::MAX)
    }

    fn take_memory(&self, want: u64) -> usize {
        let mut granted = 0;
        let _ = self
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                granted = want.min(self.limit.saturating_sub(used));
                Some(used + granted)
            });
        usize::try_from(granted).unwrap_or(usize::MAX)
    }

    pub(crate) fn spent(&self) -> bool {
        self.failed.load(Ordering::Acquire) || self.used.load(Ordering::Acquire) >= self.limit
    }
}

fn read_or_create(path: &Path) -> io::Result<u64> {
    check_private_file_if_exists(path)?;
    match File::open(path) {
        Ok(mut file) => {
            let mut bytes = [0; 8];
            file.read_exact(&mut bytes)?;
            let mut extra = [0; 1];
            if file.read(&mut extra)? != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid budget ledger",
                ));
            }
            Ok(u64::from_le_bytes(bytes))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            write_used(path, 0)?;
            Ok(0)
        }
        Err(error) => Err(error),
    }
}

/// Replace the eight-byte count atomically and sync both file and directory.
/// A failed rename does not permit any bytes to be forwarded.
fn write_used(path: &Path, used: u64) -> io::Result<()> {
    write_snapshot(path, &used.to_le_bytes())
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

    #[test]
    fn ledger_survives_reopen_and_excludes_a_second_proxy() {
        let directory = tempfile::tempdir().expect("directory");
        // `tempdir` follows the umask; the ledger only accepts mode 0700.
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
            .expect("private directory");
        let path = directory.path().join("budget");
        let first = Budget::new(10, Some(&path)).expect("first owner");
        assert_eq!(first.take(7), 7);
        assert!(Budget::new(10, Some(&path)).is_err(), "double open allowed");
        drop(first);

        let restarted = Budget::new(10, Some(&path)).expect("restart");
        assert_eq!(restarted.take(7), 3);
        assert!(restarted.spent());
        drop(restarted);

        let exhausted = Budget::new(10, Some(&path)).expect("second restart");
        assert_eq!(exhausted.take(1), 0);
    }
}
