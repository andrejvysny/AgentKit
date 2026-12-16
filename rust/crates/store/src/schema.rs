use crate::{Result, StoreError};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs::{File, OpenOptions},
    path::Path,
};

pub(crate) const APPLICATION_ID: i64 = 0x414b5253;
/// The schema version this build creates and accepts; migrations land as
/// `version < N` steps below. Version 8 adds the durable uncertainty
/// barriers a tolerant TypeScript import leaves for admitted effects whose
/// receipt cannot be placed; version 9 adds the persistent FTS5 message
/// index (with a one-time backfill of the messages already on disk);
/// version 10 adds the durable subagent registry (the host's spawn and
/// orphan-reaper flows project child-task state onto these rows) and the
/// advisor findings ledger the explicit/watchdog advice sources append to;
/// version 14 adds the persistent agent identity registry (immutable ids,
/// scope, lifecycle) and its append-only configuration-revision ledger;
/// version 15 adds the durable teammate admission ledger (idempotency key
/// → logical task, AGENTKIT-88) and the agent addressing column on
/// `agent_inputs` that turns the durable input queue into a per-agent
/// ordered mailbox; version 16 adds the `tasks_agent` expression index so
/// per-agent task reads (reconcile, history pages, deletion gate) are not
/// full scans; version 23 adds the sandbox workspace tables (ADR 0038);
/// version 24 records a sandbox workspace's previous image (WP-5.3);
/// version 25 adds the native admission ledger (AGENTKIT-197); version 26
/// adds task admission receipts that survive task deletion (AGENTKIT-233);
/// version 27 adds the sandbox clone records (ADR 0050 §4).
pub const SCHEMA_VERSION: i64 = 27;
const VERSION: i64 = SCHEMA_VERSION;

/// Exclusive-ownership locks for one database file: the lock beside the
/// database (`<db>.agentkit-owner`, follows the data, survives temp-dir
/// cleaning) and, on unix, the legacy inode-keyed lock in the temp dir. The
/// legacy lock still covers hard-link aliases in other directories and keeps
/// a process running the previous build excluded during an upgrade. Both are
/// held for the store's lifetime.
fn ownership(path: &Path) -> Result<Option<Vec<File>>> {
    if path == Path::new(":memory:") {
        return Ok(None);
    }
    let canonical = if path.exists() {
        path.canonicalize()?
    } else {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        parent.canonicalize()?.join(
            path.file_name()
                .ok_or_else(|| StoreError::InvalidInput("database path has no file name".into()))?,
        )
    };
    let mut locks = Vec::new();
    let mut beside = canonical.as_os_str().to_owned();
    beside.push(".agentkit-owner");
    match lock_file(Path::new(&beside), None) {
        Ok(lock) => locks.push(lock),
        // A read-only database directory cannot hold the lock; the legacy
        // lock then stands alone (unix). Any other failure is real.
        Err(LockError::Io(error))
            if cfg!(unix)
                && matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) => {}
        Err(LockError::Io(error)) => return Err(error.into()),
        Err(LockError::Owned) => return Err(StoreError::AlreadyOwned),
    }
    #[cfg(unix)]
    {
        let legacy = legacy_lock_path(&canonical)?;
        match lock_file(&legacy, Some(&canonical)) {
            Ok(lock) => locks.push(lock),
            Err(LockError::Io(error)) => return Err(error.into()),
            Err(LockError::Owned) => return Err(StoreError::AlreadyOwned),
        }
        // AGENTKIT-74 cleanup sweep (hygiene only, never correctness):
        // databases come and go but this inode-keyed directory accumulated
        // one file per opened database forever. Once we hold our own
        // ownership, sweep provably-orphaned siblings (see
        // `sweep_owner_locks`). Best-effort: any failure is ignored.
        if let Some(directory) = legacy.parent() {
            sweep_owner_locks(directory, std::time::Duration::from_secs(3600));
        }
    }
    Ok(Some(locks))
}

/// AGENTKIT-74 cleanup sweep for the temp-dir owner-lock directory. A
/// `{dev}-{ino}.lock` is removable only when it is provably orphaned: its
/// one-line tag names a database path that no longer exists, or exists at
/// a different `{dev}:{ino}` than the file name (the path was re-created;
/// the live database is guarded by a fresh lock under a different name).
/// Untagged (legacy, empty) files are never swept — nothing can prove
/// they are orphaned — and a lock still held is left alone. Removal
/// happens while holding the flock: an opener already blocked on this
/// inode keeps its serialization (flock follows the inode, which the
/// unlinked file's descriptor still pins), so the sweep cannot let two
/// stores believe they own one database.
#[cfg(unix)]
fn sweep_owner_locks(directory: &Path, min_age: std::time::Duration) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".lock") else {
            continue;
        };
        let Some((dev, ino)) = stem.split_once('-') else {
            continue;
        };
        let (Ok(dev), Ok(ino)) = (dev.parse::<u64>(), ino.parse::<u64>()) else {
            continue;
        };
        let path = entry.path();
        let age = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok());
        match age {
            Some(age) if age >= min_age => {}
            // Too fresh to judge, or no usable mtime: keep (conservative).
            _ => continue,
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue; // unreadable: prove nothing, keep
        };
        let Some(recorded) = text.lines().next().filter(|line| !line.is_empty()) else {
            continue; // untagged legacy file: never swept
        };
        let referenced =
            std::fs::metadata(recorded).is_ok_and(|db| db.dev() == dev && db.ino() == ino);
        if referenced {
            continue; // still guards a live database
        }
        let Ok(handle) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        if handle.try_lock().is_err() {
            continue; // held: its owner may still be running
        }
        let _ = std::fs::remove_file(&path); // unlock+close on drop
    }
}

enum LockError {
    Io(std::io::Error),
    Owned,
}

fn lock_file(path: &Path, tag: Option<&Path>) -> std::result::Result<File, LockError> {
    let mut lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(LockError::Io)?;
    lock.try_lock().map_err(|_| LockError::Owned)?;
    // AGENTKIT-74 cleanup sweep support: record WHICH database this inode
    // keys (written under the lock). A later sweep may only remove a lock
    // it can prove nothing references any more - a lock whose recorded
    // database is gone or has moved to a different inode. Un-tagged legacy
    // files (empty) are never swept: nothing can prove they are orphaned.
    // Under the acquired flock we may also REPAIR a provably-stale tag:
    // the file name keys {dev}-{ino}, so a recorded path that no longer
    // lives at that pair can only belong to a dead database whose inode
    // has been recycled to us. Leaving the stale tag would make the sweep
    // misclassify OUR live lock as orphaned once its age passes.
    if let Some(tag) = tag {
        use std::io::{Seek, Write};
        let stale = std::fs::metadata(path).is_ok_and(|meta| {
            if meta.len() == 0 {
                return true; // fresh file: it needs its tag
            }
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some(stem) = name.strip_suffix(".lock") else {
                return false; // not an inode-keyed lock: leave content alone
            };
            let Some((dev, ino)) = stem.split_once('-') else {
                return false;
            };
            let (Ok(dev), Ok(ino)) = (dev.parse::<u64>(), ino.parse::<u64>()) else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                std::fs::read_to_string(path).ok().and_then(|text| {
                    text.lines()
                        .next()
                        .filter(|line| !line.is_empty())
                        .map(|recorded| {
                            // Provably stale only when the recorded path is
                            // gone or moved off this dev:ino pair.
                            !std::fs::metadata(recorded)
                                .is_ok_and(|db| db.dev() == dev && db.ino() == ino)
                        })
                }) == Some(true)
            }
            #[cfg(not(unix))]
            {
                false
            }
        });
        if stale {
            let bytes = format!("{}\n", tag.display());
            let _ = lock.rewind();
            let _ = lock.write_all(bytes.as_bytes());
            let _ = lock.flush();
            let _ = lock.set_len(bytes.len() as u64);
        }
    }
    Ok(lock)
}

#[cfg(unix)]
fn legacy_lock_path(path: &Path) -> Result<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    // SQLite's platform VFS may share the database's OS lock primitive.
    // A separate inode-keyed lock covers hard-link aliases without interfering.
    let database = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let metadata = database.metadata()?;
    let directory = std::env::temp_dir().join("agentkit-store-owners");
    std::fs::create_dir_all(&directory)?;
    Ok(directory.join(format!("{}-{}.lock", metadata.dev(), metadata.ino())))
}

pub(crate) fn open(path: &Path) -> Result<(Connection, Option<Vec<File>>)> {
    let lock = ownership(path)?;
    let mut connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let identity: i64 = connection.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i64 = connection.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
        [],
        |r| r.get(0),
    )?;
    let fresh = identity == 0 && version == 0 && count == 0;
    if !fresh && identity != APPLICATION_ID {
        return Err(StoreError::ForeignDatabase);
    }
    if !fresh && !(1..=VERSION).contains(&version) {
        return Err(StoreError::UnsupportedVersion(version));
    }
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    connection.execute_batch("PRAGMA foreign_keys=ON;")?;
    if fresh {
        // Only settable before the first table exists; a migrated database
        // keeps its mode (no forced VACUUM), so the purge's incremental
        // vacuum is a no-op there. See ADR 0035.
        connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        let transaction = connection.transaction()?;
        transaction.execute_batch(&schema_sql(VERSION))?;
        transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
        transaction.pragma_update(None, "user_version", VERSION)?;
        transaction.commit()?;
    } else {
        validate_schema(&connection, version)?;
        if version == 1 {
            migrate_events(&mut connection)?;
        }
        if version < 3 {
            migrate_receipts(&mut connection)?;
        }
        if version < 4 {
            migrate_sessions(&mut connection)?;
        }
        if version < 5 {
            migrate_free_receipts(&mut connection)?;
        }
        if version < 6 {
            migrate_provider_connections(&mut connection)?;
        }
        if version < 7 {
            migrate_managed_content(&mut connection)?;
        }
        if version < 8 {
            migrate_barriers(&mut connection)?;
        }
        if version < 9 {
            migrate_message_search(&mut connection)?;
        }
        if version < 10 {
            migrate_feature_tables(&mut connection)?;
        }
        if version < 11 {
            migrate_advisor_reviews(&mut connection)?;
        }
        if version < 12 {
            migrate_task_indexes(&mut connection)?;
        }
        if version < 13 {
            migrate_provider_authority(&mut connection)?;
        }
        if version < 14 {
            migrate_agent_records(&mut connection)?;
        }
        if version < 15 {
            migrate_teammate_admission(&mut connection)?;
        }
        if version < 16 {
            migrate_agent_task_index(&mut connection)?;
        }
        if version < 17 {
            migrate_native_exec(&mut connection)?;
        }
        if version < 18 {
            migrate_native_continuations(&mut connection)?;
        }
        if version < 19 {
            migrate_continuation_claims(&mut connection)?;
        }
        if version < 20 {
            migrate_tool_outputs(&mut connection)?;
        }
        if version < 21 {
            migrate_memory(&mut connection)?;
        }
        if version < 22 {
            migrate_memory_vectors(&mut connection)?;
        }
        if version < 23 {
            migrate_sandbox(&mut connection)?;
        }
        if version < 24 {
            migrate_sandbox_images(&mut connection)?;
        }
        if version < 25 {
            migrate_native_admission(&mut connection)?;
        }
        if version < 26 {
            migrate_admission_receipts(&mut connection)?;
        }
        if version < 27 {
            migrate_sandbox_clones(&mut connection)?;
        }
    }
    if path != Path::new(":memory:") {
        connection.pragma_update(None, "journal_mode", "WAL")?;
    }
    connection.pragma_update(None, "synchronous", "FULL")?;
    Ok((connection, lock))
}

fn validate_schema(connection: &Connection, version: i64) -> Result<()> {
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(&schema_sql(version))?;
    // A v1..v4 database legitimately still carries the proposal-bound
    // `receipts.proposal_id`; `migrate_free_receipts` relaxes it below, so the
    // signature comparison normalizes that one column away on both sides.
    let normalize =
        |rows: Vec<(String, String, String, String)>| -> Vec<(String, String, String, String)> {
            rows.into_iter()
            .map(|(kind, name, table, sql)| {
                (
                    kind,
                    name,
                    table,
                    sql.replace(
                        "proposal_id TEXT NOT NULL UNIQUE REFERENCES proposals(id) ON DELETE CASCADE",
                        "proposal_id TEXT UNIQUE REFERENCES proposals(id) ON DELETE CASCADE",
                    ),
                )
            })
            .collect()
        };
    let (found, wanted) = (
        normalize(schema_signature(connection)?),
        normalize(schema_signature(&expected)?),
    );
    if found != wanted {
        // The error type carries no detail (matched across crates), so name
        // the first differing object on stderr.
        let object = found
            .iter()
            .find(|row| !wanted.contains(row))
            .or_else(|| wanted.iter().find(|row| !found.contains(row)))
            .map_or("?", |row| row.1.as_str());
        eprintln!("agentkit: schema mismatch at {object}");
        return Err(StoreError::ForeignDatabase);
    }
    let counter_ok:bool=connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM counters WHERE name='fence' AND typeof(value)='integer' AND value>=0)",
        [],|row|row.get(0),
    )?;
    if !counter_ok {
        return Err(StoreError::ForeignDatabase);
    }
    let mut foreign_keys = connection.prepare("PRAGMA foreign_key_check")?;
    if foreign_keys.query([])?.next()?.is_some() {
        return Err(StoreError::ForeignDatabase);
    }
    let integrity: String = connection.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(StoreError::InvalidInput(format!(
            "database integrity: {integrity}"
        )));
    }
    Ok(())
}

fn schema_sql(version: i64) -> String {
    let mut sql = if version == 1 {
        SCHEMA.to_owned()
    } else {
        SCHEMA.replace(
            "seq INTEGER NOT NULL CHECK(seq>=0)",
            "seq REAL NOT NULL CHECK(seq>-1)",
        )
    };
    if version >= 3 {
        sql.push_str(RECEIPTS_SCHEMA);
    }
    if version >= 4 {
        sql.push_str(SESSIONS_SCHEMA);
    }
    if version >= 5 {
        // Port-compat at version 5: a receipt may exist without a proposal
        // (the port's `recordOutcome` keys by operation id alone), so the
        // column is nullable — NULL passes the foreign-key check honestly.
        sql = sql.replace(
            "proposal_id TEXT NOT NULL UNIQUE REFERENCES proposals(id) ON DELETE CASCADE",
            "proposal_id TEXT UNIQUE REFERENCES proposals(id) ON DELETE CASCADE",
        );
    }
    if version >= 6 {
        sql.push_str(CONNECTIONS_SCHEMA);
    }
    if version >= 7 {
        sql.push_str(MANAGED_CONTENT_SCHEMA);
    }
    if version >= 8 {
        sql.push_str(BARRIERS_SCHEMA);
    }
    if version >= 9 {
        sql.push_str(&message_search_schema());
    }
    if version >= 10 {
        sql.push_str(SUBAGENTS_SCHEMA);
        sql.push_str(ADVISOR_SCHEMA);
    }
    if version >= 11 {
        sql.push_str(REVIEWS_SCHEMA);
    }
    if version >= 12 {
        sql.push_str(TASK_INDEXES_SCHEMA);
    }
    if version >= 13 {
        sql.push_str(PROVIDER_AUTHORITY_SCHEMA);
    }
    if version >= 14 {
        sql.push_str(AGENTS_SCHEMA);
    }
    if version >= 15 {
        sql.push_str(TEAMMATES_SCHEMA);
    }
    if version >= 16 {
        sql.push_str(AGENT_TASK_INDEX_SCHEMA);
    }
    if version >= 17 {
        sql.push_str(NATIVE_EXEC_SCHEMA);
    }
    if version >= 19 {
        sql.push_str(CONTINUATION_CLAIM_SCHEMA);
    } else if version >= 18 {
        sql.push_str(NATIVE_CONTINUATION_SCHEMA);
    }
    if version >= 20 {
        sql.push_str(TOOL_OUTPUTS_SCHEMA);
    }
    if version >= 21 {
        sql.push_str(MEMORY_SCHEMA);
    }
    if version >= 22 {
        sql.push_str(MEMORY_VECTORS_SCHEMA);
    }
    if version >= 23 {
        sql.push_str(SANDBOX_SCHEMA);
    }
    if version >= 24 {
        sql.push_str(SANDBOX_IMAGES_SCHEMA);
    }
    if version >= 25 {
        sql.push_str(NATIVE_ADMISSION_SCHEMA);
    }
    if version >= 26 {
        sql.push_str(ADMISSION_RECEIPTS_SCHEMA);
    }
    if version >= 27 {
        sql.push_str(SANDBOX_CLONES_SCHEMA);
    }
    sql
}

/// Long-term memory (roadmap 3.2, ADR 0035), additive at schema version 21
/// (provisional: ordered against the other migrations at merge). Records and
/// their append-only audit trail, the retrieval index's own item table with
/// an EXTERNAL-CONTENT FTS5 table over it (`memory_fts`, the spec's
/// tokenizer), and the embedding-model registry. Timestamps are Unix
/// milliseconds (the domain's `Timestamp`), not ISO text.
///
/// The FTS5 table indexes `memory_index_items.text`, not `memory_records`:
/// the index port addresses items by id and carries their text, and an item
/// need not be a record (later corpora). Triggers keep the index in step
/// with the item table; what is indexed is decided by the memory service
/// (active records, plus superseded history marked `superseded`). The index
/// is keyed by `memory_index_items.seq`, an explicit INTEGER PRIMARY KEY, so
/// a VACUUM cannot renumber it. FTS5 `secure-delete` zeroes removed postings
/// only when segments are merged, not at delete time: the delete itself
/// appends a tombstone and leaves the old segment bytes in place, so a purge
/// must run the FTS5 `optimize` merge (it does, for every purged id).
///
/// Vector tables are not part of this version: they arrive with the
/// embedding package, one per (corpus, model).
const MEMORY_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS memory_records(id TEXT PRIMARY KEY, scope_kind TEXT NOT NULL CHECK(scope_kind IN ('user','project','agent')), scope_id TEXT NOT NULL, kind TEXT NOT NULL CHECK(kind IN ('fact','preference','person','routine','lesson','skill_ref')), text TEXT NOT NULL, lang TEXT, status TEXT NOT NULL CHECK(status IN ('active','proposed','rejected','retracted')), origin TEXT NOT NULL CHECK(origin IN ('owner_explicit','owner_statement','agent_proposal','consolidation_proposal','import')), evidence_quote TEXT, evidence_chat_id TEXT, evidence_msg_id TEXT, evidence_sha256 TEXT, approved_at INTEGER, valid_from INTEGER NOT NULL, valid_to INTEGER, supersedes TEXT REFERENCES memory_records(id), superseded_by TEXT REFERENCES memory_records(id), is_core INTEGER NOT NULL DEFAULT 0 CHECK(is_core IN (0,1)), core_order INTEGER, created_at INTEGER NOT NULL, created_by_task TEXT, last_used_at INTEGER, use_count INTEGER NOT NULL DEFAULT 0 CHECK(use_count>=0));
CREATE INDEX IF NOT EXISTS memory_scope ON memory_records(scope_kind, scope_id, status, valid_to);
CREATE TABLE IF NOT EXISTS memory_events(seq INTEGER PRIMARY KEY AUTOINCREMENT, record_id TEXT NOT NULL, event TEXT NOT NULL CHECK(event IN ('captured','proposed','approved','rejected','edited','superseded','retracted','pinned','unpinned','purged')), actor TEXT NOT NULL CHECK(actor IN ('owner','extractor','agent','system')), detail TEXT, at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS memory_events_record ON memory_events(record_id, seq);
CREATE TABLE IF NOT EXISTS memory_index_items(seq INTEGER PRIMARY KEY, item_id TEXT NOT NULL UNIQUE, corpus TEXT NOT NULL CHECK(corpus IN ('memory','pages','chat','mail')), scope_key TEXT NOT NULL, ts INTEGER NOT NULL, searchable TEXT NOT NULL CHECK(searchable IN ('current','superseded')), text_sha256 BLOB NOT NULL, text TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS memory_index_scope ON memory_index_items(corpus, scope_key, searchable, ts);
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(text, content='memory_index_items', content_rowid='seq', tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER IF NOT EXISTS memory_index_insert AFTER INSERT ON memory_index_items BEGIN
  INSERT INTO memory_fts(rowid, text) VALUES (new.seq, new.text);
END;
CREATE TRIGGER IF NOT EXISTS memory_index_delete AFTER DELETE ON memory_index_items BEGIN
  INSERT INTO memory_fts(memory_fts, rowid, text) VALUES ('delete', old.seq, old.text);
END;
CREATE TRIGGER IF NOT EXISTS memory_index_update AFTER UPDATE OF text ON memory_index_items WHEN old.text IS NOT new.text BEGIN
  INSERT INTO memory_fts(memory_fts, rowid, text) VALUES ('delete', old.seq, old.text);
  INSERT INTO memory_fts(rowid, text) VALUES (new.seq, new.text);
END;
INSERT INTO memory_fts(memory_fts, rank) VALUES ('secure-delete', 1);
CREATE TABLE IF NOT EXISTS embedding_models(model_id TEXT PRIMARY KEY, dims INTEGER NOT NULL CHECK(dims>0), max_tokens INTEGER NOT NULL, query_prefix TEXT NOT NULL, passage_prefix TEXT NOT NULL, state TEXT NOT NULL CHECK(state IN ('building','active','retired')), created_at INTEGER NOT NULL);
"#;

fn migrate_memory(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(MEMORY_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 21)?;
    transaction.commit()?;
    Ok(())
}

/// Vectors (roadmap 3.5), additive at schema version 22. `memory_vectors` is
/// the exact brute-force fallback store, one row per (model, item) holding
/// little-endian f32 bytes, removed with the item or the model by cascade; the
/// scope-only index on the item table lets a scoped search drive from the
/// items. `retired_at` (Unix ms) starts the re-embed grace period.
/// The sqlite-vec build (`vec` feature) keeps its vec0 tables outside this
/// schema. Not idempotent (ALTER): it runs once, gated on the version.
const MEMORY_VECTORS_SCHEMA: &str = r#"
ALTER TABLE embedding_models ADD COLUMN retired_at INTEGER;
CREATE TABLE IF NOT EXISTS memory_vectors(model_id TEXT NOT NULL REFERENCES embedding_models(model_id) ON DELETE CASCADE, item_id TEXT NOT NULL REFERENCES memory_index_items(item_id) ON DELETE CASCADE, vector BLOB NOT NULL, PRIMARY KEY(model_id, item_id)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS memory_vectors_item ON memory_vectors(item_id);
CREATE INDEX IF NOT EXISTS memory_index_scope_key ON memory_index_items(scope_key);
"#;

fn migrate_memory_vectors(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(MEMORY_VECTORS_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 22)?;
    transaction.commit()?;
    Ok(())
}

/// Sandbox workspaces (ADR 0038, WP-1.3), additive at schema version 23:
/// the records, members, operation projection, network grants and requests
/// behind the workspaces context's `WorkspaceRepository`, and the
/// per-workspace lease. `lease_fencing` on the workspace row is the last
/// fencing number issued, so it keeps increasing after the lease row is
/// released or broken. A key is unique among records that are not deleted;
/// a target has at most one active grant and at most one undecided-or-
/// rejected request. Timestamps are Unix milliseconds.
const SANDBOX_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sandbox_workspace(id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('agent_home','project_chats','chat_isolated','shared','host_folder')), key TEXT NOT NULL, owner_scope TEXT NOT NULL, state TEXT NOT NULL CHECK(state IN ('ready','busy','fenced','deleted')), fence_reason TEXT, generation INTEGER NOT NULL CHECK(generation>=0), image_digest TEXT NOT NULL, holds_user_files INTEGER NOT NULL CHECK(holds_user_files IN (0,1)), created_at INTEGER NOT NULL, last_used_at INTEGER NOT NULL, lease_fencing INTEGER NOT NULL DEFAULT 0 CHECK(lease_fencing>=0), fence_generation INTEGER CHECK(fence_generation>=0), CHECK((state='fenced')=(fence_generation IS NOT NULL)));
CREATE UNIQUE INDEX IF NOT EXISTS sandbox_workspace_live_key ON sandbox_workspace(key) WHERE state<>'deleted';
CREATE INDEX IF NOT EXISTS sandbox_workspace_state ON sandbox_workspace(state);
CREATE TABLE IF NOT EXISTS sandbox_workspace_lease(workspace_id TEXT PRIMARY KEY REFERENCES sandbox_workspace(id) ON DELETE CASCADE, token TEXT NOT NULL, fencing INTEGER NOT NULL CHECK(fencing>=1), expires_at INTEGER NOT NULL, agent_id TEXT NOT NULL, run_id TEXT NOT NULL, label TEXT NOT NULL, host_id TEXT NOT NULL, boot_id TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS sandbox_member(workspace_id TEXT NOT NULL REFERENCES sandbox_workspace(id) ON DELETE CASCADE, agent_id TEXT NOT NULL, role TEXT NOT NULL CHECK(role IN ('member','reader')), added_at INTEGER NOT NULL, PRIMARY KEY(workspace_id, agent_id)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS sandbox_operation(id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL REFERENCES sandbox_workspace(id) ON DELETE CASCADE, generation INTEGER NOT NULL CHECK(generation>=0), kind TEXT NOT NULL CHECK(kind IN ('exec','write_file')), actor_agent_id TEXT NOT NULL, run_id TEXT NOT NULL, phase TEXT NOT NULL CHECK(phase IN ('dispatching','running','terminal','uncertain','interrupted')), receipt TEXT, started_at INTEGER NOT NULL, ended_at INTEGER, log_path TEXT, truncated INTEGER NOT NULL CHECK(truncated IN (0,1)), image_digest TEXT NOT NULL, summary TEXT NOT NULL, args_sha256 TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS sandbox_operation_workspace ON sandbox_operation(workspace_id, started_at, id);
CREATE INDEX IF NOT EXISTS sandbox_operation_phase ON sandbox_operation(phase, started_at, id);
CREATE TABLE IF NOT EXISTS sandbox_network_grant(id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL REFERENCES sandbox_workspace(id) ON DELETE CASCADE, host TEXT NOT NULL, port INTEGER NOT NULL CHECK(port BETWEEN 1 AND 65535), source TEXT NOT NULL CHECK(source IN ('default','owner')), granted_at INTEGER NOT NULL, revoked_at INTEGER);
CREATE UNIQUE INDEX IF NOT EXISTS sandbox_network_grant_active ON sandbox_network_grant(workspace_id, host, port) WHERE revoked_at IS NULL;
CREATE INDEX IF NOT EXISTS sandbox_network_grant_workspace ON sandbox_network_grant(workspace_id, granted_at, id);
CREATE TABLE IF NOT EXISTS sandbox_network_request(id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL REFERENCES sandbox_workspace(id) ON DELETE CASCADE, host TEXT NOT NULL, port INTEGER NOT NULL CHECK(port BETWEEN 1 AND 65535), operation_id TEXT, first_seen INTEGER NOT NULL, count INTEGER NOT NULL CHECK(count>=1), state TEXT NOT NULL CHECK(state IN ('pending','approved','rejected')));
CREATE UNIQUE INDEX IF NOT EXISTS sandbox_network_request_open ON sandbox_network_request(workspace_id, host, port) WHERE state<>'approved';
CREATE INDEX IF NOT EXISTS sandbox_network_request_workspace ON sandbox_network_request(workspace_id, state, first_seen, id);
"#;

fn migrate_sandbox(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(SANDBOX_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 23)?;
    transaction.commit()?;
    Ok(())
}

/// The image a sandbox workspace ran before its last image change, the
/// target of a rollback (WP-5.3), additive at schema version 24. NULL until
/// the image first changes.
const SANDBOX_IMAGES_SCHEMA: &str = r#"
ALTER TABLE sandbox_workspace ADD COLUMN previous_image_digest TEXT;
"#;

fn migrate_sandbox_images(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(SANDBOX_IMAGES_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 24)?;
    transaction.commit()?;
    Ok(())
}

/// Native admission ledger (AGENTKIT-197), additive at schema version 25.
/// One row per admitted native attempt: it is the run's lease while it is
/// neither released nor expired, and the background budget's record of the
/// run for the rest of the window. Pauses hold the end of the latest
/// rate-limit pause per connection. Connections are consumer-defined keys;
/// no foreign key to `tasks`, so the ledger outlives task deletion within
/// its window. Timestamps are Unix milliseconds.
const NATIVE_ADMISSION_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS native_admission_leases(attempt_id TEXT PRIMARY KEY, task_id TEXT NOT NULL, connection TEXT NOT NULL, class TEXT NOT NULL CHECK(class IN ('interactive','background')), acquired_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, released_at INTEGER, CHECK(expires_at>acquired_at));
CREATE INDEX IF NOT EXISTS native_admission_leases_connection ON native_admission_leases(connection, class, acquired_at);
CREATE INDEX IF NOT EXISTS native_admission_leases_task ON native_admission_leases(connection, task_id);
CREATE TABLE IF NOT EXISTS native_connection_pauses(connection TEXT PRIMARY KEY, paused_until INTEGER NOT NULL, reason TEXT NOT NULL, recorded_at INTEGER NOT NULL);
"#;

fn migrate_native_admission(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(NATIVE_ADMISSION_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 25)?;
    transaction.commit()?;
    Ok(())
}

/// Task admission receipts (AGENTKIT-233, ADR 0054), additive at schema
/// version 26. One immutable row per admission key, written in the task's
/// own insert transaction. Deliberately no foreign key to `tasks`: the
/// receipt must outlive the task so a consumer can tell "admitted, then
/// deleted" from "never admitted". Rows are never updated or deleted.
const ADMISSION_RECEIPTS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS task_admission_receipts(admission_key TEXT PRIMARY KEY CHECK(length(admission_key)>0), envelope_digest TEXT NOT NULL, task_id TEXT NOT NULL, kind TEXT NOT NULL, scope TEXT NOT NULL, admitted_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS task_admission_receipts_task ON task_admission_receipts(task_id);
"#;

fn migrate_admission_receipts(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(ADMISSION_RECEIPTS_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 26)?;
    transaction.commit()?;
    Ok(())
}

/// Sandbox clone records (ADR 0050 §4), additive at schema version 27. One
/// row per (workspace, folder) holding a clean clone of a host repository:
/// the pinned host base commit and its tree (gitlinks left out), the
/// guest's base commit, the host base and export base tree that move when
/// the owner accepts a proposal, the copy-in digest and operation, and the
/// state. Object ids are lowercase hex of the repository's format.
const SANDBOX_CLONES_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sandbox_clone(workspace_id TEXT NOT NULL REFERENCES sandbox_workspace(id) ON DELETE CASCADE, folder TEXT NOT NULL, object_format TEXT NOT NULL CHECK(object_format IN ('sha1','sha256')), base_commit TEXT NOT NULL, base_tree TEXT NOT NULL, guest_base_commit TEXT NOT NULL, host_base_commit TEXT NOT NULL, export_base_tree TEXT NOT NULL, copy_in_sha256 TEXT NOT NULL, copy_in_operation TEXT NOT NULL, state TEXT NOT NULL CHECK(state IN ('ready','ended')), created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY(workspace_id, folder)) WITHOUT ROWID;
"#;

fn migrate_sandbox_clones(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(SANDBOX_CLONES_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 27)?;
    transaction.commit()?;
    Ok(())
}

/// Output store index (roadmap 2.1, ADR 0034), additive at schema version 20
/// (the number is provisional: it is ordered against the other migrations at
/// merge). One row per stored tool result; the bytes live in a private file
/// beside the database. `expires` moves forward with the session's activity;
/// `IF NOT EXISTS` keeps a re-applied migration a no-op.
const TOOL_OUTPUTS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS tool_outputs(handle TEXT PRIMARY KEY, session TEXT NOT NULL, task TEXT NOT NULL, call_id TEXT NOT NULL, tool TEXT NOT NULL, mime TEXT NOT NULL, exit_code INTEGER, byte_len INTEGER NOT NULL CHECK(byte_len>=0), line_count INTEGER NOT NULL CHECK(line_count>=0), sha256 TEXT NOT NULL, created INTEGER NOT NULL, expires INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS tool_outputs_session ON tool_outputs(session);
CREATE INDEX IF NOT EXISTS tool_outputs_expires ON tool_outputs(expires);
"#;

fn migrate_tool_outputs(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(TOOL_OUTPUTS_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 20)?;
    transaction.commit()?;
    Ok(())
}

/// Durable teammate admission (AGENTKIT-88), additive at schema version 15.
/// `agent_admissions` is the idempotency ledger: one row per admission
/// key, naming the agent identity it was admitted under and the ONE
/// logical task that key created. The task row itself carries the binding
/// (agent id, immutable revision, key) but the ledger is the authority a
/// competing duplicate resolves against — a second insert with the same
/// key returns the recorded task, it never creates a second one. The FK
/// to `tasks` makes the pair atomic in fact, not by convention: an
/// admission row without its logical task cannot commit.
/// `agent_inputs.agent_id` (added here, NULL for every pre-88 row and
/// every session input) lets the existing durable input queue address
/// rows to a persistent agent — the per-agent ordered mailbox — without a
/// second queue table drifting from the first.
///
/// The fresh-database form: the current schema builds the whole ladder in
/// one batch, so the ledger is created plainly and the mailbox column is
/// added inline, before its index.
const TEAMMATES_SCHEMA: &str = r#"
CREATE TABLE agent_admissions(admission_key TEXT PRIMARY KEY, agent_id TEXT NOT NULL, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, created_at INTEGER NOT NULL);
CREATE INDEX agent_admissions_agent ON agent_admissions(agent_id);
ALTER TABLE agent_inputs ADD COLUMN agent_id TEXT;
CREATE INDEX agent_inputs_agent ON agent_inputs(agent_id,status);
"#;

/// The upgrade form of the same version-15 step. Unlike the fresh batch it
/// must be idempotent: the v13-upgrade cell downgrades a version-15 file
/// and re-applies every step, so a re-run may find the ledger, the index
/// or the column already in place. `ALTER TABLE ADD COLUMN` has no `IF NOT
/// EXISTS`, so the column add is guarded on `pragma_table_info` — like the
/// search backfill's guard at v9, a re-applied migration is a no-op, never
/// a duplicate-column error.
const TEAMMATES_MIGRATION_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS agent_admissions(admission_key TEXT PRIMARY KEY, agent_id TEXT NOT NULL, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, created_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS agent_admissions_agent ON agent_admissions(agent_id);
CREATE INDEX IF NOT EXISTS agent_inputs_agent ON agent_inputs(agent_id,status);
"#;

/// Per-agent task lookup, additive at schema version 16. `agentId` lives
/// only inside the record JSON, so this is an expression index; partial
/// because most tasks are not agent-bound. Queries must use the identical
/// expression. `IF NOT EXISTS` keeps a re-applied migration a no-op.
const AGENT_TASK_INDEX_SCHEMA: &str = r#"
CREATE INDEX IF NOT EXISTS tasks_agent ON tasks(json_extract(record, '$.agentId')) WHERE json_extract(record, '$.agentId') IS NOT NULL;
"#;

fn migrate_agent_task_index(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(AGENT_TASK_INDEX_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 16)?;
    transaction.commit()?;
    Ok(())
}

/// Native execution authority (AGENTKIT-112/115), additive at schema
/// version 17. `native_session_bindings` is the vendor-session lineage
/// ledger: one row per attempt records the vendor session identity the
/// host bound BEFORE spawn (assigned) and confirms from the vendor's own
/// init frame (observed). Exact resume reads only the latest observed row
/// for the task — there is no "continue latest" guess (AGENTKIT-107 §5):
/// an attempt without a confirmed identity is resumed from, never
/// continued into. `parent_vendor_session_id` records fork/seed lineage
/// when a vendor later qualifies it.
/// `native_interactions` is the durable pending-interaction ledger
/// (AGENTKIT-115): the full `PendingInteraction` record JSON plus a status
/// so answers are compare-and-set in one transaction — a running attempt
/// keeps its lease while a human decides, and answers bound to a replaced
/// attempt, a different content hash, a different actor, or a dead clock
/// are refused with the durable rejection recorded, never silently
/// dropped.
const NATIVE_EXEC_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS native_session_bindings(attempt_id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, backend TEXT NOT NULL, vendor_session_id TEXT NOT NULL, parent_vendor_session_id TEXT, state TEXT NOT NULL CHECK(state IN ('assigned','observed','retired')), assigned_at INTEGER NOT NULL, observed_at INTEGER);
CREATE INDEX IF NOT EXISTS native_session_bindings_task ON native_session_bindings(task_id, assigned_at);
CREATE TABLE IF NOT EXISTS native_interactions(interaction_id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, attempt_id TEXT NOT NULL, status TEXT NOT NULL CHECK(status IN ('pending','answered','expired','invalidated')), record TEXT NOT NULL, answer TEXT, expires_at_ms INTEGER NOT NULL, answered_at_ms INTEGER);
CREATE INDEX IF NOT EXISTS native_interactions_task ON native_interactions(task_id, status);
"#;

fn migrate_native_exec(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(NATIVE_EXEC_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 17)?;
    transaction.commit()?;
    Ok(())
}

/// Scoped continuation bindings and durable broker call receipts (review
/// §2.3 / §2.7), additive at schema version 18. `native_continuations`
/// pins the FULL provenance scope an exact vendor-session resume was
/// proven against (conversation, selected parent, acknowledged history
/// position, backend, executable, config identity, system-prompt revision)
/// with the owning attempt: a vendor session id alone is mutable state,
/// not an immutable transcript snapshot. The index keys the actual scoped
/// lookup, never a global session scan. `native_call_receipts` gives every
/// governed broker call a per-invocation durable receipt — argument digests
/// are integrity, never identity.
const NATIVE_CONTINUATION_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS native_continuations(binding_id TEXT PRIMARY KEY, conversation TEXT NOT NULL, parent TEXT NOT NULL, history_position INTEGER NOT NULL, backend TEXT NOT NULL, executable TEXT NOT NULL, config_identity TEXT NOT NULL, system_prompt_revision TEXT, vendor_session_id TEXT NOT NULL, owning_attempt_id TEXT NOT NULL, owning_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, state TEXT NOT NULL CHECK(state IN ('active','superseded','retired')), committed_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS native_continuations_scope ON native_continuations(conversation,parent,history_position,backend,executable,config_identity,state);
CREATE INDEX IF NOT EXISTS native_continuations_attempt ON native_continuations(owning_attempt_id);
CREATE TABLE IF NOT EXISTS native_call_receipts(receipt_id TEXT PRIMARY KEY, attempt_id TEXT NOT NULL, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, invocation_id TEXT NOT NULL, tool_name TEXT NOT NULL, content_hash TEXT NOT NULL, record TEXT NOT NULL, recorded_at INTEGER NOT NULL);
CREATE UNIQUE INDEX IF NOT EXISTS native_call_receipts_invocation ON native_call_receipts(attempt_id,invocation_id);
"#;

fn migrate_native_continuations(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(NATIVE_CONTINUATION_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 18)?;
    transaction.commit()?;
    Ok(())
}

/// Review round-4 F3: a continuation binding is a CLAIMABLE resource, not
/// only a commit record. Additive at schema version 19: `state` gains
/// `'owned'` (atomically claimed by one attempt before its input is sent)
/// and `'uncertain'` (interrupted after input was accepted — exact resume
/// from the pre-claim position is blocked until reconciled), plus the
/// claimant columns and a per-row `generation` the compare-and-set fences
/// on. Purely additive: existing rows keep their state and gain
/// `claimed_*=NULL, generation=0`; the rebuild (same scratch-copy pattern
/// as `migrate_free_receipts`, because the CHECK constraint cannot be
/// altered in place) preserves every column byte-for-byte.
const CONTINUATION_CLAIM_SCHEMA: &str = r#"
CREATE TABLE native_continuations(binding_id TEXT PRIMARY KEY, conversation TEXT NOT NULL, parent TEXT NOT NULL, history_position INTEGER NOT NULL, backend TEXT NOT NULL, executable TEXT NOT NULL, config_identity TEXT NOT NULL, system_prompt_revision TEXT, vendor_session_id TEXT NOT NULL, owning_attempt_id TEXT NOT NULL, owning_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, state TEXT NOT NULL CHECK(state IN ('active','owned','uncertain','superseded','retired')), committed_at INTEGER NOT NULL, claimed_attempt_id TEXT, claimed_task_id TEXT, claimed_at INTEGER, generation INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS native_continuations_scope ON native_continuations(conversation,parent,history_position,backend,executable,config_identity,state);
CREATE INDEX IF NOT EXISTS native_continuations_attempt ON native_continuations(owning_attempt_id);
CREATE TABLE IF NOT EXISTS native_call_receipts(receipt_id TEXT PRIMARY KEY, attempt_id TEXT NOT NULL, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, invocation_id TEXT NOT NULL, tool_name TEXT NOT NULL, content_hash TEXT NOT NULL, record TEXT NOT NULL, recorded_at INTEGER NOT NULL);
CREATE UNIQUE INDEX IF NOT EXISTS native_call_receipts_invocation ON native_call_receipts(attempt_id,invocation_id);
"#;

fn migrate_continuation_claims(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    let has_column: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('native_continuations') WHERE name='claimed_attempt_id')",
        [],
        |row| row.get(0),
    )?;
    if !has_column {
        // The table predates the claim model: park the rows in a plain
        // scratch table, rebuild with the extended state CHECK, restore.
        // A failure below rolls the whole transaction (user_version
        // included) back, leaving `native_continuations` exactly as it was.
        transaction.execute_batch(
            "CREATE TABLE native_continuations_copy(binding_id TEXT, conversation TEXT, parent TEXT, history_position INTEGER, backend TEXT, executable TEXT, config_identity TEXT, system_prompt_revision TEXT, vendor_session_id TEXT, owning_attempt_id TEXT, owning_task_id TEXT, state TEXT, committed_at INTEGER);",
        )?;
        transaction.execute_batch(
            "INSERT INTO native_continuations_copy SELECT binding_id, conversation, parent, history_position, backend, executable, config_identity, system_prompt_revision, vendor_session_id, owning_attempt_id, owning_task_id, state, committed_at FROM native_continuations;",
        )?;
        transaction.execute_batch("DROP TABLE native_continuations;")?;
        transaction.execute_batch(CONTINUATION_CLAIM_SCHEMA)?;
        transaction.execute_batch(
            "INSERT INTO native_continuations SELECT binding_id, conversation, parent, history_position, backend, executable, config_identity, system_prompt_revision, vendor_session_id, owning_attempt_id, owning_task_id, state, committed_at, NULL, NULL, NULL, 0 FROM native_continuations_copy; DROP TABLE native_continuations_copy;",
        )?;
    }
    transaction.pragma_update(None, "user_version", 19)?;
    transaction.commit()?;
    Ok(())
}

fn migrate_teammate_admission(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    let has_column: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('agent_inputs') WHERE name='agent_id')",
        [],
        |row| row.get(0),
    )?;
    if !has_column {
        transaction.execute("ALTER TABLE agent_inputs ADD COLUMN agent_id TEXT", [])?;
    }
    transaction.execute_batch(TEAMMATES_MIGRATION_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 15)?;
    transaction.commit()?;
    Ok(())
}

/// Durable provider-connection state (P1-E), additive at schema version 6.
/// One row per LOGICAL provider connection registered with a durable
/// `connectionKey`: the credential is kept only as a sha-256 digest
/// (rotation detection — never the secret), and `generation` advances on
/// every rotation so the continuation scope binds
/// `{logical identity, generation}` across process restarts.
const CONNECTIONS_SCHEMA: &str = r#"
CREATE TABLE provider_connections(connection_id TEXT PRIMARY KEY, credential_digest TEXT NOT NULL, generation INTEGER NOT NULL CHECK(generation>=1), updated_at INTEGER NOT NULL);
"#;

// Existing rows deliberately retain NULL authority: their endpoint/account
// cannot be inferred from a credential digest or from historical chat data.
const PROVIDER_AUTHORITY_SCHEMA: &str = r#"
CREATE TABLE provider_namespace(id INTEGER PRIMARY KEY CHECK(id=1), namespace TEXT NOT NULL);
INSERT INTO provider_namespace VALUES(1,lower(hex(randomblob(32))));
ALTER TABLE provider_connections ADD COLUMN logical_key TEXT;
ALTER TABLE provider_connections ADD COLUMN endpoint TEXT;
ALTER TABLE provider_connections ADD COLUMN account_scope TEXT;
ALTER TABLE provider_connections ADD COLUMN active INTEGER NOT NULL DEFAULT 0 CHECK(active IN (0,1));
CREATE INDEX provider_connections_logical ON provider_connections(logical_key);
"#;

fn migrate_provider_authority(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(PROVIDER_AUTHORITY_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 13)?;
    transaction.commit()?;
    Ok(())
}

/// Persistent agent identity and configuration history (AGENTKIT-87),
/// additive at schema version 14. `agents` holds one row per host-owned
/// agent: the immutable id, the owning `owner_id`/`scope`, the lifecycle
/// CHECK-constrained to `active|archived|deleted` (deleted is a TOMBSTONE
/// that keeps the row, reserving the id and retaining history), the
/// current configuration revision, and the full record JSON. The
/// scope/lifecycle/revision columns mirror the record at write time and
/// carry the list scan; the `(scope, lifecycle)` index is the
/// scope-filtered read path. `agent_config_revisions` is the append-only
/// ledger: one row per configuration change holding the FULL effective
/// definition snapshot, keyed `(agent_id, revision)`, with the
/// CHECK-constrained `source` provenance (`create|edit|model_change|
/// restore`). No table here carries a secret value: credentials enter only
/// as scheme-qualified `secretRefs` references validated at write time.
const AGENTS_SCHEMA: &str = r#"
CREATE TABLE agents(agent_id TEXT PRIMARY KEY, scope TEXT NOT NULL, owner_id TEXT NOT NULL, lifecycle TEXT NOT NULL CHECK(lifecycle IN ('active','archived','deleted')), current_revision INTEGER NOT NULL CHECK(current_revision>=1), record TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX agents_scope ON agents(scope, lifecycle);
CREATE TABLE agent_config_revisions(agent_id TEXT NOT NULL REFERENCES agents(agent_id) ON DELETE CASCADE, revision INTEGER NOT NULL CHECK(revision>=1), snapshot TEXT NOT NULL, source TEXT NOT NULL CHECK(source IN ('create','edit','model_change','restore')), created_at INTEGER NOT NULL, PRIMARY KEY(agent_id,revision));
"#;

fn migrate_agent_records(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(AGENTS_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 14)?;
    transaction.commit()?;
    Ok(())
}

fn migrate_provider_connections(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(CONNECTIONS_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 6)?;
    transaction.commit()?;
    Ok(())
}

/// Managed content (the managed-integrations recipe's backend), additive at
/// schema version 7. The template/connection tables mirror the shared
/// TypeScript adapters one-to-one (`prompt_templates` keeps the tombstoned
/// primary key that permanently reserves an immutable revision;
/// `connector_connections` keeps `revision` beside the record for the
/// compare-and-swap write). `managed_skills` stores the published skill
/// documents under their content-addressed revision, and
/// `run_content_records` persists the `{skill, path, revision}` references
/// the activation flow records, in insertion order. No table here carries a
/// secret: connection reads redact credential-shaped transport values and
/// `secretRefs` entries are refused at write time.
const MANAGED_CONTENT_SCHEMA: &str = r#"
CREATE TABLE prompt_templates(id TEXT NOT NULL, revision TEXT NOT NULL, template TEXT NOT NULL, PRIMARY KEY(id, revision));
CREATE TABLE connector_connections(id TEXT PRIMARY KEY, revision INTEGER NOT NULL CHECK(revision>=1), record TEXT NOT NULL);
CREATE TABLE managed_skills(source_id TEXT NOT NULL, path TEXT NOT NULL, revision TEXT NOT NULL, record TEXT NOT NULL, PRIMARY KEY(source_id, path));
CREATE TABLE run_content_records(id INTEGER PRIMARY KEY, record TEXT NOT NULL);
"#;

fn migrate_managed_content(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(MANAGED_CONTENT_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 7)?;
    transaction.commit()?;
    Ok(())
}

/// Durable uncertainty barriers (ADR 0020), additive at schema version 8.
/// When the tolerant TypeScript import cannot place an admitted-without-
/// result receipt — its chat cannot be proven, its record is corrupt, its
/// run was never imported — warning-plus-omission would silently delete
/// the evidence that an external effect MIGHT have happened, and the
/// identical mutation could run a second time. Instead the import writes
/// one barrier row keyed by the tool name plus the best-known identity
/// (source execution id, run, argument fingerprint under its provenance);
/// the host guard and the store's admission gate treat every barrier as an
/// unresolved uncertainty until a human reauthorizes its exact id. No
/// foreign key: a barrier may legitimately outlive a run that was never
/// imported.
const BARRIERS_SCHEMA: &str = r#"
CREATE TABLE uncertainty_barriers(barrier_id TEXT PRIMARY KEY, chat_id TEXT, run_id TEXT, tool_name TEXT NOT NULL, args_sha256 TEXT, args_hash_provenance TEXT NOT NULL DEFAULT 'canonical', reason TEXT NOT NULL);
"#;

fn migrate_barriers(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(BARRIERS_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 8)?;
    transaction.commit()?;
    Ok(())
}

/// The searchable projection of one message row, as SQL — the mirror of
/// the TypeScript adapters' `messageSearchText`, which read a `content`
/// column while the Rust store keeps the whole record as JSON, so this
/// reaches into `record` with json1: a string body as itself, a parts body
/// as ALL of its `{"type":"text"}` parts joined by newlines (non-text
/// parts contribute nothing; base64 image bytes are not prose), anything
/// else as empty. ONE definition, spliced into the view and every trigger:
/// an index and a delete trigger that disagree about a message's text
/// would leave the index quietly wrong, detectable only by searching for a
/// term that used to be there. `record` is the qualified row reference —
/// `m.record`, `new.record`, `old.record`.
fn message_search_text(record: &str) -> String {
    format!(
        r#"CASE json_type({record}, '$.content')
             WHEN 'text' THEN json_extract({record}, '$.content')
             WHEN 'array' THEN COALESCE((SELECT group_concat(
                 CASE WHEN json_type(part.value, '$.text') = 'text'
                      THEN json_extract(part.value, '$.text') END, char(10))
               FROM json_each({record}, '$.content') AS part
              WHERE json_extract(part.value, '$.type') = 'text'), '')
             ELSE '' END"#
    )
}

/// The persistent message search index — the TypeScript `message_search`
/// FTS5 index's Rust counterpart, additive at schema version 9. Search
/// used to rebuild a temporary FTS5 table from the whole message corpus on
/// EVERY query — one read scan, deserialize, CREATE, INSERT loop, MATCH
/// and DROP per request. The index now lives in the schema and is the
/// authoritative search predicate: `search_messages` answers
/// `message_search MATCH` under `unicode61 remove_diacritics 2` with bm25
/// ranking, exactly as the TypeScript adapters did.
///
/// The layout is the TypeScript one, one-to-one: a VIEW computing the
/// searchable text of every message, an EXTERNAL-CONTENT FTS5 table over
/// it (the index holds terms and postings, never a second copy of the
/// text), and THREE triggers, because with external content nothing
/// maintains the index on its own. A `'delete'` command must carry the OLD
/// text so FTS5 removes exactly the postings it inserted — which is why the
/// projection is repeated in the trigger bodies rather than re-read through
/// the view, whose row is already gone by then. Every message write — the
/// store's append/update paths, the history import, the TypeScript import's
/// direct INSERT ... ON CONFLICT, and the FK cascade of a chat deletion —
/// flows through these triggers, so no writer can leave the index behind.
///
/// The corpus is EVERY message: visibility (`archived`, `metadata.internal`,
/// `metadata.placeholder`) is decided at QUERY time, in the join back to
/// `messages`, exactly where the TypeScript adapter keeps its filter —
/// those metadata keys are rewritten after indexing (a placeholder becomes
/// a real answer the moment its run finishes), and an index that had
/// decided membership at insert time would keep every finished answer
/// permanently unfindable.
///
/// THE INDEX IS KEYED BY `messages.rowid`, SO DO NOT VACUUM A LIVE STORE
/// FILE: `messages` has a TEXT primary key, its rowid is SQLite's own, and
/// VACUUM may renumber it without telling FTS5 — every posting would
/// silently name a different message.
fn message_search_schema() -> String {
    let view = message_search_text("m.record");
    let new = message_search_text("new.record");
    let old = message_search_text("old.record");
    format!(
        r#"
CREATE VIEW message_search_source AS
SELECT m.rowid AS rowid, {view} AS body FROM messages AS m;
CREATE VIRTUAL TABLE message_search USING fts5(
  body,
  content='message_search_source',
  content_rowid='rowid',
  tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER messages_search_insert AFTER INSERT ON messages BEGIN
  INSERT INTO message_search(rowid, body) VALUES (new.rowid, {new});
END;
CREATE TRIGGER messages_search_delete AFTER DELETE ON messages BEGIN
  INSERT INTO message_search(message_search, rowid, body)
    VALUES ('delete', old.rowid, {old});
END;
CREATE TRIGGER messages_search_update AFTER UPDATE ON messages BEGIN
  INSERT INTO message_search(message_search, rowid, body)
    VALUES ('delete', old.rowid, {old});
  INSERT INTO message_search(rowid, body) VALUES (new.rowid, {new});
END;
-- Backfill, guarded so re-applying this DDL cannot double-index anything.
-- The guard reads the %_docsize SHADOW table rather than message_search
-- itself: scanning an external-content table without a MATCH iterates the
-- CONTENT SOURCE, so `SELECT 1 FROM message_search` is non-empty whenever
-- `messages` is — the guard would read "already populated" on a completely
-- empty index and skip the backfill it exists to perform. On a fresh
-- database this inserts nothing; it earns its place when a pre-v9 file
-- (whose rows predate the index) is migrated.
INSERT INTO message_search(rowid, body)
  SELECT source.rowid, source.body FROM message_search_source AS source
   WHERE NOT EXISTS (SELECT 1 FROM message_search_docsize);
"#
    )
}

fn migrate_message_search(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(&message_search_schema())?;
    transaction.pragma_update(None, "user_version", 9)?;
    transaction.commit()?;
    Ok(())
}

/// Durable subagent registry, additive at schema version 10. One row per
/// spawned child chat: the parent binding (`parent_chat_id`, and the
/// spawning `parent_task_id` when the spawn rode a task), the spawn
/// contract (`role`, `depth`, `prompt`, optional `model`), and the
/// projected child-task state. `turn_task_id` is the child's current turn
/// task — the host re-points it when a follow-up starts a new turn, so the
/// registry always names the authoritative task for child progress. The
/// status CHECK freezes the lifecycle to the five states the spawn
/// protocol defines; `result`/`error` fill on the terminal transition and
/// the row then freezes (delivery retry stays idempotent). The parent
/// indexes serve the per-chat and per-task listings; the orphan reaper
/// enumerates the non-terminal rows.
const SUBAGENTS_SCHEMA: &str = r#"
CREATE TABLE subagents(child_chat_id TEXT PRIMARY KEY, parent_chat_id TEXT NOT NULL, parent_task_id TEXT, role TEXT NOT NULL, depth INTEGER NOT NULL CHECK(depth>=0), prompt TEXT NOT NULL, model TEXT, turn_task_id TEXT, status TEXT NOT NULL CHECK(status IN ('queued','running','completed','failed','cancelled')), result TEXT, error TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX idx_subagents_parent ON subagents(parent_chat_id);
CREATE INDEX idx_subagents_parent_task ON subagents(parent_task_id);
"#;

/// The advisor findings ledger, additive at schema version 10. One row per
/// advice observation — from an explicit request or the watchdog — under a
/// source/severity pair the CHECKs pin to their protocol vocabularies.
/// `detail` is a JSON object (validated at write time); `escalated` marks
/// the findings the host already escalated to the user, and the
/// `(chat_id, created_at)` index is the watchdog rate-limit window's scan
/// path (`count_advisor_findings_since`). `trigger_kind` avoids the SQL
/// keyword.
const ADVISOR_SCHEMA: &str = r#"
CREATE TABLE advisor_findings(finding_id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, source TEXT NOT NULL CHECK(source IN ('explicit','watchdog')), trigger_kind TEXT NOT NULL, severity TEXT NOT NULL CHECK(severity IN ('info','warning','critical')), title TEXT NOT NULL, detail TEXT NOT NULL, model TEXT NOT NULL, created_at INTEGER NOT NULL, escalated INTEGER NOT NULL DEFAULT 0 CHECK(escalated IN (0,1)));
CREATE INDEX idx_findings_chat ON advisor_findings(chat_id, created_at);
"#;

/// The advisor review-attempt ledger, additive at schema version 11. One
/// row per STARTED review (whether or not it produced findings), which is
/// the only honest denominator for the watchdog's rolling-window budget:
/// findings-only counting let zero-finding reviews — the common outcome of
/// an adversarially triggered sweep — escape the window entirely and drain
/// provider quota.
const REVIEWS_SCHEMA: &str = r#"
CREATE TABLE advisor_reviews(run_id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, origin TEXT NOT NULL CHECK(origin IN ('explicit','watchdog')), trigger_kind TEXT NOT NULL, started_at INTEGER NOT NULL);
CREATE INDEX idx_reviews_chat ON advisor_reviews(chat_id, started_at);
"#;

fn migrate_advisor_reviews(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(REVIEWS_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 11)?;
    transaction.commit()?;
    Ok(())
}

/// Task lookup indexes, additive at schema version 12. `parentTaskId` lives
/// only inside the record JSON, so the children index is an expression
/// index; it is partial because most tasks have no parent. Queries must use
/// the identical expression for SQLite to pick it.
const TASK_INDEXES_SCHEMA: &str = r#"
CREATE INDEX tasks_status ON tasks(status);
CREATE INDEX tasks_parent ON tasks(json_extract(record, '$.parentTaskId')) WHERE json_extract(record, '$.parentTaskId') IS NOT NULL;
"#;

fn migrate_task_indexes(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(TASK_INDEXES_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 12)?;
    transaction.commit()?;
    Ok(())
}

fn migrate_feature_tables(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(SUBAGENTS_SCHEMA)?;
    transaction.execute_batch(ADVISOR_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 10)?;
    transaction.commit()?;
    Ok(())
}

/// Durable execution receipts (ADR 0020), additive at schema version 3.
/// `execution_id` is the deterministic sha-256 of
/// `{runId, toolCallId, approvalRequestId ?? "initial"}`; the UNIQUE
/// `approval_request_id` column makes each answered approval single-use.
const RECEIPTS_SCHEMA: &str = r#"
CREATE TABLE tool_executions(execution_id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, approval_request_id TEXT UNIQUE, record TEXT NOT NULL);
CREATE INDEX tool_executions_run ON tool_executions(run_id);
"#;

fn migrate_events(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch("ALTER TABLE events RENAME TO events_v1;")?;
    transaction.execute_batch("CREATE TABLE events(task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, seq REAL NOT NULL CHECK(seq>-1), event_id TEXT NOT NULL, record TEXT NOT NULL, PRIMARY KEY(task_id,seq), UNIQUE(task_id,event_id));")?;
    transaction.execute_batch("INSERT INTO events SELECT task_id,seq,event_id,record FROM events_v1; DROP TABLE events_v1;")?;
    transaction.pragma_update(None, "user_version", 2)?;
    transaction.commit()?;
    Ok(())
}

fn migrate_receipts(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(RECEIPTS_SCHEMA)?;
    backfill_legacy_uncertain(&transaction)?;
    transaction.pragma_update(None, "user_version", 3)?;
    transaction.commit()?;
    Ok(())
}

/// Version 5: receipt rows are no longer proposal-bound — the port's
/// `recordOutcome` dedups by operation id alone, so `proposal_id` becomes
/// nullable (NULL passes the foreign key honestly; any legacy empty-string
/// sentinel from the transition window is normalized to NULL).
fn migrate_free_receipts(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    let current = match transaction.query_row(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='receipts'",
        [],
        |row| row.get::<_, String>(0),
    ) {
        Ok(sql) => Some(sql),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(error) => return Err(error.into()),
    };
    if current.is_some_and(|sql| sql.contains("NOT NULL UNIQUE REFERENCES proposals")) {
        // Column redefine via the empty-orphan pattern: a table rebuild that
        // renames a foreign-key parent needs `legacy_alter_table`, so the
        // rows are parked in a plain scratch table instead. The scratch lives
        // only inside this transaction; a failure below rolls the whole
        // migration back (user_version included) and leaves `receipts`
        // exactly as it was.
        transaction.execute_batch("CREATE TABLE receipts_copy(operation_id TEXT PRIMARY KEY, proposal_id TEXT, record TEXT NOT NULL);")?;
        transaction.execute_batch("INSERT INTO receipts_copy SELECT operation_id, NULLIF(proposal_id,''), record FROM receipts;")?;
        transaction.execute_batch("DROP TABLE receipts;")?;
        transaction.execute_batch("CREATE TABLE receipts(operation_id TEXT PRIMARY KEY, proposal_id TEXT UNIQUE REFERENCES proposals(id) ON DELETE CASCADE, record TEXT NOT NULL);")?;
        transaction.execute_batch("INSERT INTO receipts SELECT operation_id, proposal_id, record FROM receipts_copy; DROP TABLE receipts_copy;")?;
    }
    transaction.pragma_update(None, "user_version", 5)?;
    transaction.commit()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// B5: legacy unanswered mutations become CONSERVATIVE uncertain evidence.
//
// A v1/v2 database predates `tool_executions` entirely. With an EMPTY
// receipt table, ordinary history assembly treats every persisted assistant
// tool call whose result never landed as plain `tool_result_missing` — a
// fabricated verdict about an effect nobody can prove, and a resumed run
// could even re-admit the mutation. Instead the upgrade records each such
// call as an `admitted`-status receipt: admitted-without-result is the
// store's honest representation of an UNCERTAIN effect (ADR 0020). The host
// reconciles it as `tool_effect_uncertain` (never a synthetic
// missing-result success/failure), the durable-execution guard refuses to
// re-admit the same (run, tool call) — no automatic replay — and explicit
// recovery is the only path that writes a real result over it.
//
// Identity fields are computed with the SAME canonicalization the admission
// path uses (JS-semantics parse of the persisted `argumentsJson`, object
// keys sorted, `serde_json::to_string`, sha-256 hex), so the backfilled
// record is recognized as this call's evidence instead of a conflicting one.
// `contextSha256` of a legacy effect is genuinely unknown: it is the
// canonical hash of the empty object, a documented constant that matches no
// future context binding (uncertainty probes match on tool name + argument
// hash, so the unknown context still blocks reissue).

/// The documented legacy context hash: canonical sha-256 of `{}`.
const LEGACY_CONTEXT_SHA256: &str =
    "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";

/// Canonical JSON: object keys sorted (JavaScript-semantic number
/// spellings preserved from `parse_javascript_json`), exactly the shape the
// host's `args_sha256`/`execution_id` hashing feeds to sha-256.
fn canonical_sha256(value: &serde_json::Value) -> String {
    let sorted = sort_keys(value);
    let text = serde_json::to_string(&sorted).unwrap_or_else(|_| "null".into());
    agentkit_kernel::sha256_hex(&text)
}

fn sort_keys(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by_key(|entry| entry.0.clone());
            let sorted: serde_json::Map<String, serde_json::Value> = entries
                .into_iter()
                .map(|(key, value)| (key.clone(), sort_keys(value)))
                .collect();
            serde_json::Value::Object(sorted)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(sort_keys).collect())
        }
        other => other.clone(),
    }
}

fn backfill_legacy_uncertain(transaction: &rusqlite::Transaction<'_>) -> Result<()> {
    use std::collections::HashSet;
    // (chat, run, tool-call-id) pairs already answered by a persisted tool
    // record of the same run — the exact key history reconciliation uses.
    let mut answered: HashSet<(String, String, String)> = HashSet::new();
    let mut declared: Vec<(String, String, String, String, String)> = Vec::new();
    {
        let mut statement =
            transaction.prepare("SELECT chat_id, record FROM messages ORDER BY rowid")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (chat_id, record_text) = row?;
            let Ok(record) = agentkit_contracts::parse_javascript_json(&record_text) else {
                continue; // an unreadable message declares nothing
            };
            let role = record.get("role").and_then(|v| v.as_str()).unwrap_or("");
            let run_id = record.get("runId").and_then(|v| v.as_str());
            match role {
                "tool" => {
                    if let (Some(run_id), Some(tool_call_id)) =
                        (run_id, record.get("toolCallId").and_then(|v| v.as_str()))
                    {
                        answered.insert((chat_id, run_id.to_owned(), tool_call_id.to_owned()));
                    }
                }
                "assistant" => {
                    let Some(run_id) = run_id else {
                        continue; // a record without a run cannot own evidence
                    };
                    let Some(calls) = record.get("toolCalls").and_then(|v| v.as_array()) else {
                        continue;
                    };
                    for call in calls {
                        let (Some(id), Some(name)) = (
                            call.get("id").and_then(|v| v.as_str()),
                            call.get("name").and_then(|v| v.as_str()),
                        ) else {
                            continue;
                        };
                        let arguments_json = call
                            .get("argumentsJson")
                            .and_then(|v| v.as_str())
                            .unwrap_or("null");
                        declared.push((
                            chat_id.clone(),
                            run_id.to_owned(),
                            id.to_owned(),
                            name.to_owned(),
                            arguments_json.to_owned(),
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    for (chat_id, run_id, tool_call_id, tool_name, arguments_json) in declared {
        if answered.contains(&(chat_id.clone(), run_id.clone(), tool_call_id.clone())) {
            continue;
        }
        // Receipts belong to runs that still exist (FK onto `tasks`); a run
        // whose task row was deleted can never own durable evidence — the
        // admission path could not have recorded it either.
        let task_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?)",
            rusqlite::params![&run_id],
            |row| row.get(0),
        )?;
        if !task_exists {
            continue;
        }
        let arguments = agentkit_contracts::parse_javascript_json(&arguments_json)
            .unwrap_or(serde_json::Value::Null);
        let record = serde_json::json!({
            "executionId": canonical_sha256(&serde_json::json!({
                "runId": run_id,
                "toolCallId": tool_call_id,
                "approvalRequestId": "initial",
            })),
            "runId": run_id,
            "chatId": chat_id,
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "argsSha256": canonical_sha256(&arguments),
            "contextSha256": LEGACY_CONTEXT_SHA256,
            "attemptId": "legacy-upgrade",
            "status": "admitted",
        });
        let execution_id = record["executionId"]
            .as_str()
            .expect("executionId just written")
            .to_owned();
        transaction.execute(
            "INSERT INTO tool_executions(execution_id,run_id,approval_request_id,record) VALUES(?,?,NULL,?) ON CONFLICT(execution_id) DO NOTHING",
            rusqlite::params![execution_id, run_id, record.to_string()],
        )?;
    }
    Ok(())
}

/// Durable agent-session inputs (ADR 0016 §2), additive at schema version 4.
/// The `record` JSON carries everything else; `order` lives in the shared
/// counters table so insertion order is strictly increasing per store.
const SESSIONS_SCHEMA: &str = r#"
CREATE TABLE agent_inputs(input_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, kind TEXT NOT NULL, status TEXT NOT NULL, target_task_id TEXT, record TEXT NOT NULL);
CREATE INDEX agent_inputs_session ON agent_inputs(session_id,status);
CREATE INDEX agent_inputs_target ON agent_inputs(target_task_id);
INSERT INTO counters VALUES('input_order',0);
"#;

fn migrate_sessions(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(SESSIONS_SCHEMA)?;
    transaction.pragma_update(None, "user_version", 4)?;
    transaction.commit()?;
    Ok(())
}

fn schema_signature(connection: &Connection) -> Result<Vec<(String, String, String, String)>> {
    let mut statement = connection.prepare(
        "SELECT type,name,tbl_name,COALESCE(sql,'') FROM sqlite_master \
         WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?;
    rows.map(|row| row.map_err(Into::into)).collect()
}

const SCHEMA: &str = r#"
CREATE TABLE tasks(id TEXT PRIMARY KEY, scope TEXT NOT NULL, status TEXT NOT NULL, record TEXT NOT NULL);
CREATE INDEX tasks_scope ON tasks(scope);
CREATE TABLE attempts(id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, record TEXT NOT NULL);
CREATE TABLE leases(task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE, record TEXT NOT NULL);
CREATE TABLE counters(name TEXT PRIMARY KEY, value INTEGER NOT NULL);
INSERT INTO counters VALUES('fence',0);
CREATE TABLE events(task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, seq INTEGER NOT NULL CHECK(seq>=0), event_id TEXT NOT NULL, record TEXT NOT NULL, PRIMARY KEY(task_id,seq), UNIQUE(task_id,event_id));
CREATE TABLE chats(id TEXT PRIMARY KEY, record TEXT NOT NULL);
CREATE TABLE messages(id TEXT PRIMARY KEY, chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE, parent_id TEXT REFERENCES messages(id), order_key INTEGER NOT NULL, record TEXT NOT NULL, UNIQUE(chat_id,order_key));
CREATE INDEX messages_chat ON messages(chat_id);
CREATE TABLE outbox(id TEXT PRIMARY KEY, record TEXT NOT NULL);
CREATE TABLE proposals(id TEXT PRIMARY KEY, scope TEXT NOT NULL, action_id TEXT, status TEXT NOT NULL, operation_id TEXT UNIQUE, record TEXT NOT NULL);
CREATE UNIQUE INDEX proposal_action ON proposals(scope,action_id) WHERE action_id IS NOT NULL AND status NOT IN ('rejected','invalidated');
CREATE TABLE receipts(operation_id TEXT PRIMARY KEY, proposal_id TEXT NOT NULL UNIQUE REFERENCES proposals(id) ON DELETE CASCADE, record TEXT NOT NULL);
CREATE TABLE settings(namespace TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY(namespace,key));
CREATE TABLE run_bindings(run_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE, chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE, scope TEXT NOT NULL, state_required INTEGER NOT NULL DEFAULT 0);
CREATE TABLE continuations(run_id TEXT PRIMARY KEY REFERENCES run_bindings(run_id) ON DELETE CASCADE, anchor_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE, record TEXT NOT NULL);
"#;

#[cfg(test)]
#[path = "schema_tests.rs"]
mod tests;
