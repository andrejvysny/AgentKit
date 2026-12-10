//! Clone records (ADR 0050 §4, schema version 26): one row per
//! (workspace, folder), fenced writes, the export base moved by a
//! compare-and-swap.

use super::{Work, backend, leases, workspaces};
use agentkit_workspaces::{
    CloneRecord, CloneState, LeaseToken, ObjectFormat, ObjectId, OperationId, RelPath,
    RepositoryError, Sha256, WorkspaceId, WorkspaceState,
};
use rusqlite::{Connection, OptionalExtension, Row, params};

const COLUMNS: &str = "workspace_id,folder,object_format,base_commit,base_tree,\
guest_base_commit,host_base_commit,export_base_tree,copy_in_sha256,copy_in_operation,\
state,created_at,updated_at";

/// A stored value the port cannot represent.
#[derive(Debug, thiserror::Error)]
#[error("unreadable clone column value: {0}")]
struct Unreadable(String);

fn column<T>(
    row: &Row<'_>,
    index: usize,
    parse: impl FnOnce(&str) -> Option<T>,
) -> rusqlite::Result<T> {
    let text: String = row.get(index)?;
    parse(&text).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(Unreadable(text)),
        )
    })
}

fn object_id(row: &Row<'_>, index: usize) -> rusqlite::Result<ObjectId> {
    column(row, index, |text| ObjectId::parse_any(text).ok())
}

fn record_from(row: &Row<'_>) -> rusqlite::Result<CloneRecord> {
    Ok(CloneRecord {
        workspace_id: WorkspaceId::new(row.get::<_, String>(0)?),
        folder: column(row, 1, |text| RelPath::parse(text).ok())?,
        object_format: column(row, 2, ObjectFormat::parse)?,
        base_commit: object_id(row, 3)?,
        base_tree: object_id(row, 4)?,
        guest_base_commit: object_id(row, 5)?,
        host_base_commit: object_id(row, 6)?,
        export_base_tree: object_id(row, 7)?,
        copy_in_sha256: column(row, 8, |text| Sha256::parse(text).ok())?,
        copy_in_operation: OperationId::new(row.get::<_, String>(9)?),
        state: column(row, 10, CloneState::parse)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

pub(super) fn get(
    db: &Connection,
    workspace_id: &WorkspaceId,
    folder: &RelPath,
) -> Work<Option<CloneRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM sandbox_clone WHERE workspace_id=? AND folder=?");
    Ok(db
        .query_row(
            &sql,
            params![workspace_id.as_str(), folder.as_str()],
            record_from,
        )
        .optional()?)
}

pub(super) fn insert(
    db: &Connection,
    lease: &LeaseToken,
    record: &CloneRecord,
    now: i64,
) -> Work<bool> {
    leases::check(db, lease, now)?;
    if record.workspace_id != lease.workspace_id {
        return Err(RepositoryError::InvalidInput {
            reason: "the clone record names another workspace".into(),
        }
        .into());
    }
    let workspace = workspaces::require(db, &lease.workspace_id)?;
    if workspace.state == WorkspaceState::Deleted {
        return Err(workspaces::conflict(&workspace).into());
    }
    if let Some(existing) = get(db, &record.workspace_id, &record.folder)? {
        if existing.same_clone(record) {
            return Ok(false);
        }
        return Err(RepositoryError::CloneConflict {
            workspace_id: record.workspace_id.clone(),
            folder: record.folder.clone(),
        }
        .into());
    }
    db.execute(
        &format!("INSERT INTO sandbox_clone({COLUMNS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)"),
        params![
            record.workspace_id.as_str(),
            record.folder.as_str(),
            record.object_format.as_str(),
            record.base_commit.as_str(),
            record.base_tree.as_str(),
            record.guest_base_commit.as_str(),
            record.host_base_commit.as_str(),
            record.export_base_tree.as_str(),
            record.copy_in_sha256.as_str(),
            record.copy_in_operation.as_str(),
            record.state.as_str(),
            now,
            now,
        ],
    )?;
    Ok(true)
}

fn require(db: &Connection, lease: &LeaseToken, folder: &RelPath) -> Work<CloneRecord> {
    get(db, &lease.workspace_id, folder)?.ok_or_else(|| {
        RepositoryError::CloneNotFound {
            workspace_id: lease.workspace_id.clone(),
            folder: folder.clone(),
        }
        .into()
    })
}

fn reread(db: &Connection, lease: &LeaseToken, folder: &RelPath) -> Work<CloneRecord> {
    get(db, &lease.workspace_id, folder)?
        .ok_or_else(|| backend("the clone record vanished inside its transaction").into())
}

pub(super) fn advance(
    db: &Connection,
    lease: &LeaseToken,
    folder: &RelPath,
    expected: &ObjectId,
    host_base_commit: &ObjectId,
    export_base_tree: &ObjectId,
    now: i64,
) -> Work<CloneRecord> {
    leases::check(db, lease, now)?;
    let record = require(db, lease, folder)?;
    if record.state != CloneState::Ready || &record.export_base_tree != expected {
        return Err(RepositoryError::StaleCloneBase {
            workspace_id: lease.workspace_id.clone(),
            folder: folder.clone(),
        }
        .into());
    }
    db.execute(
        "UPDATE sandbox_clone SET host_base_commit=?1, export_base_tree=?2, updated_at=?3 \
         WHERE workspace_id=?4 AND folder=?5",
        params![
            host_base_commit.as_str(),
            export_base_tree.as_str(),
            now,
            lease.workspace_id.as_str(),
            folder.as_str()
        ],
    )?;
    reread(db, lease, folder)
}

pub(super) fn end(
    db: &Connection,
    lease: &LeaseToken,
    folder: &RelPath,
    now: i64,
) -> Work<CloneRecord> {
    leases::check(db, lease, now)?;
    let record = require(db, lease, folder)?;
    if record.state == CloneState::Ended {
        return Ok(record);
    }
    db.execute(
        "UPDATE sandbox_clone SET state='ended', updated_at=?1 WHERE workspace_id=?2 AND folder=?3",
        params![now, lease.workspace_id.as_str(), folder.as_str()],
    )?;
    reread(db, lease, folder)
}
