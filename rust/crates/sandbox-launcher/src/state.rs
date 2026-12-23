//! The launcher's durable per-workspace generation and ownership fences,
//! in one JSON file in its state directory, replaced atomically (temp file,
//! `fsync`, rename, directory `fsync`). A record only ever grows, and
//! `destroy` keeps it, so a recreated workspace id still refuses its old
//! generations and epochs. An unreadable file stops the launcher from starting.
//!
//! A second file, `runtime.json`, records that the launcher created a
//! container under runsc (ADR 0057 §3): from then on `oci_runtime: "auto"`
//! without runsc refuses rather than falls back to the runtime's default.
//! It is a separate file so that an older launcher, which reads only
//! `generations.json`, still starts on the same directory.
//!
//! One launcher per state directory: the store holds an exclusive `flock`
//! on `launcher.lock` for its whole life and through any pending writes.
//! A second launcher on the same directory would keep its own copy of the
//! fences in memory and overwrite the first one's records, so it refuses to start.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentkit_sandbox_proto::valid_workspace_id;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::naming::WorkspaceId;

const FILE_NAME: &str = "generations.json";
const TEMP_NAME: &str = "generations.json.tmp";
const LOCK_NAME: &str = "launcher.lock";
const RUNTIME_NAME: &str = "runtime.json";
const RUNTIME_TEMP_NAME: &str = "runtime.json.tmp";
const VERSION: u32 = 1;
/// Largest `runtime.json` read.
const RUNTIME_FILE_MAX_BYTES: u64 = 4 * 1024;
/// Largest state file read.
const FILE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// What the launcher holds for one workspace. Zero means none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fence {
    /// Highest generation answered `stopped { proven: true }`. `ensure`
    /// refuses it and every lower one.
    #[serde(default)]
    pub stopped_through: u64,
    /// Highest generation a container was created for, recorded before
    /// the create. `ensure` refuses every lower one (INV-8), and creates
    /// no second container for this one, also after the first was removed
    /// outside the launcher.
    #[serde(default)]
    pub created_through: u64,
    /// Highest backend ownership epoch seen for the workspace.
    #[serde(default)]
    pub fence_epoch: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateFile {
    version: u32,
    workspaces: BTreeMap<String, Fence>,
}

/// `runtime.json`: what the launcher has created containers under.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeFile {
    version: u32,
    /// True once a create under runsc was about to be sent.
    runsc_created: bool,
}

/// Why the state could not be read or written.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StateError {
    #[error("state i/o failed: {0}")]
    Io(#[from] io::Error),
    #[error("state file is not valid: {0}")]
    Invalid(String),
    #[error("another launcher holds this state directory")]
    Locked,
}

/// The fences, in memory and on disk. Writers are serialized; memory
/// changes only after the file is durable.
#[derive(Debug)]
pub(crate) struct StateStore {
    dir: PathBuf,
    fences: Arc<Mutex<BTreeMap<String, Fence>>>,
    /// `runtime.json`'s record; only ever set.
    runsc_created: Mutex<bool>,
    /// The directory lock lives through pending writes and the store.
    lock: Arc<std::fs::File>,
}

impl StateStore {
    /// Lock `dir`, then read its state file; a missing file is an empty
    /// state.
    pub(crate) fn open(dir: &Path) -> Result<Self, StateError> {
        let anchor = agentkit_sys::open_dir_nofollow(dir)?;
        let lock = lock_dir(&anchor)?;
        let fences = match agentkit_sys::open_file_at_nofollow(&anchor, FILE_NAME) {
            Ok(file) => read_file(file)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.into()),
        };
        let runsc_created = match agentkit_sys::open_file_at_nofollow(&anchor, RUNTIME_NAME) {
            Ok(file) => read_runtime_file(file)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            fences: Arc::new(Mutex::new(fences)),
            runsc_created: Mutex::new(runsc_created),
            lock: Arc::new(lock),
        })
    }

    /// True once [`StateStore::record_runsc`] succeeded, in this process or
    /// an earlier one.
    pub(crate) async fn runsc_created(&self) -> bool {
        *self.runsc_created.lock().await
    }

    /// Record, durably, that a container is about to be created under
    /// runsc. Call before the create is sent.
    pub(crate) async fn record_runsc(&self) -> Result<(), StateError> {
        let mut recorded = self.runsc_created.lock().await;
        if *recorded {
            return Ok(());
        }
        let file = RuntimeFile {
            version: VERSION,
            runsc_created: true,
        };
        let bytes = serde_json::to_vec_pretty(&file)
            .map_err(|error| StateError::Invalid(error.to_string()))?;
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || {
            write_atomic(&dir, RUNTIME_TEMP_NAME, RUNTIME_NAME, &bytes)
        })
        .await
        .map_err(|error| StateError::Io(io::Error::other(error.to_string())))??;
        *recorded = true;
        Ok(())
    }

    /// The fence of `ws`.
    pub(crate) async fn get(&self, ws: &WorkspaceId) -> Fence {
        let fences = self.fences.lock().await;
        fences.get(ws.as_str()).copied().unwrap_or_default()
    }

    /// Raise `stopped_through` of `ws` to at least `generation`, durably.
    pub(crate) async fn record_stopped(
        &self,
        ws: &WorkspaceId,
        generation: u64,
    ) -> Result<(), StateError> {
        self.update(ws, |fence| {
            fence.stopped_through = fence.stopped_through.max(generation);
        })
        .await
    }

    /// Raise `created_through` of `ws` to at least `generation`, durably.
    pub(crate) async fn record_created(
        &self,
        ws: &WorkspaceId,
        generation: u64,
    ) -> Result<(), StateError> {
        self.update(ws, |fence| {
            fence.created_through = fence.created_through.max(generation);
        })
        .await
    }

    /// Raise the ownership epoch of `ws` to at least `fence_epoch`, durably.
    pub(crate) async fn record_fence_epoch(
        &self,
        ws: &WorkspaceId,
        fence_epoch: u64,
    ) -> Result<(), StateError> {
        self.update(ws, |fence| {
            fence.fence_epoch = fence.fence_epoch.max(fence_epoch);
        })
        .await
    }

    /// Number of workspaces with a record.
    pub(crate) async fn len(&self) -> usize {
        self.fences.lock().await.len()
    }

    async fn update(
        &self,
        ws: &WorkspaceId,
        change: impl FnOnce(&mut Fence),
    ) -> Result<(), StateError> {
        let mut fences = Arc::clone(&self.fences).lock_owned().await;
        let before = fences.get(ws.as_str()).copied().unwrap_or_default();
        let mut entry = before;
        change(&mut entry);
        if entry == before {
            return Ok(());
        }
        let mut next = fences.clone();
        next.insert(ws.as_str().to_owned(), entry);
        let file = StateFile {
            version: VERSION,
            workspaces: next,
        };
        let bytes = serde_json::to_vec_pretty(&file)
            .map_err(|error| StateError::Invalid(error.to_string()))?;
        let (dir, lock) = (self.dir.clone(), Arc::clone(&self.lock));
        tokio::task::spawn_blocking(move || {
            write_atomic(&dir, TEMP_NAME, FILE_NAME, &bytes)?;
            *fences = file.workspaces;
            drop(lock);
            Ok(())
        })
        .await
        .map_err(|error| StateError::Io(io::Error::other(error.to_string())))?
    }
}

/// Take the exclusive lock of the state directory (`launcher.lock`, created
/// when absent, never followed).
fn lock_dir(anchor: &std::fs::File) -> Result<std::fs::File, StateError> {
    let file = match agentkit_sys::create_new_rw_file_at(anchor, LOCK_NAME, 0o600) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            agentkit_sys::open_file_at_nofollow(anchor, LOCK_NAME)?
        }
        other => other?,
    };
    match agentkit_sys::try_lock_exclusive(&file) {
        Ok(true) => Ok(file),
        Ok(false) => Err(StateError::Locked),
        Err(error) => Err(StateError::Io(io::Error::other(error.to_string()))),
    }
}

fn read_file(file: std::fs::File) -> Result<BTreeMap<String, Fence>, StateError> {
    let mut bytes = Vec::new();
    file.take(FILE_MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > FILE_MAX_BYTES {
        return Err(StateError::Invalid("file is too large".into()));
    }
    let state: StateFile =
        serde_json::from_slice(&bytes).map_err(|error| StateError::Invalid(error.to_string()))?;
    if state.version != VERSION {
        return Err(StateError::Invalid(format!(
            "unknown version {}",
            state.version
        )));
    }
    if let Some(bad) = state.workspaces.keys().find(|ws| !valid_workspace_id(ws)) {
        return Err(StateError::Invalid(format!(
            "invalid workspace id {:?}",
            crate::error::bounded(bad)
        )));
    }
    Ok(state.workspaces)
}

fn read_runtime_file(file: std::fs::File) -> Result<bool, StateError> {
    let mut bytes = Vec::new();
    file.take(RUNTIME_FILE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RUNTIME_FILE_MAX_BYTES {
        return Err(StateError::Invalid(format!("{RUNTIME_NAME} is too large")));
    }
    let state: RuntimeFile = serde_json::from_slice(&bytes)
        .map_err(|error| StateError::Invalid(format!("{RUNTIME_NAME}: {error}")))?;
    if state.version != VERSION {
        return Err(StateError::Invalid(format!(
            "{RUNTIME_NAME}: unknown version {}",
            state.version
        )));
    }
    Ok(state.runsc_created)
}

/// Write `bytes` as the file `name` in `dir` (mode 0600): a fresh temp
/// file `temp` (a leftover from a crash is unlinked first, never followed),
/// `fsync`, rename over `name`, `fsync` of the directory.
pub(crate) fn write_atomic(dir: &Path, temp: &str, name: &str, bytes: &[u8]) -> io::Result<()> {
    let anchor = agentkit_sys::open_dir_nofollow(dir)?;
    match agentkit_sys::unlink_at(&anchor, temp) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = agentkit_sys::create_new_rw_file_at(&anchor, temp, 0o600)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    agentkit_sys::rename_at(&anchor, temp, name)?;
    agentkit_sys::sync_dir(&anchor)
}

#[cfg(test)]
mod tests;
