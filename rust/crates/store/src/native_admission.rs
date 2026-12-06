//! The SQLite store as the native admission ledger (AGENTKIT-197, schema
//! version 25): the adapter side of `agentkit_native::NativeAdmissionRepository`.
//!
//! `acquire_admission` reads the connection's snapshot and inserts the lease
//! in one transaction on the store's single worker, so check-and-charge is
//! atomic. The decision itself is `agentkit_native::decide`, shared with the
//! in-memory twin. Times come from the caller; nothing reads a clock.

use agentkit_native::{
    AcquireAdmission, AdmissionClass, AdmissionDecision, AdmissionLease, AdmissionRefusal,
    AdmissionSnapshot, AdmissionVerdict, NativeAdmissionRepository, decide, validate_acquire,
};
use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, params};

use crate::transaction::atomic;
use crate::{SqliteStore, StoreError};

type Result<T> = std::result::Result<T, StoreError>;

fn class_from(text: &str) -> rusqlite::Result<AdmissionClass> {
    match text {
        "interactive" => Ok(AdmissionClass::Interactive),
        "background" => Ok(AdmissionClass::Background),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown admission class {other:?}").into(),
        )),
    }
}

fn lease_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AdmissionLease> {
    Ok(AdmissionLease {
        attempt_id: row.get(0)?,
        task_id: row.get(1)?,
        connection: row.get(2)?,
        class: class_from(&row.get::<_, String>(3)?)?,
        acquired_at: row.get(4)?,
        expires_at: row.get(5)?,
        released_at: row.get(6)?,
    })
}

const LEASE_COLUMNS: &str =
    "attempt_id, task_id, connection, class, acquired_at, expires_at, released_at";

fn snapshot(
    db: &Connection,
    connection: &str,
    window_ms: i64,
    now: i64,
) -> rusqlite::Result<AdmissionSnapshot> {
    let window_start = now.saturating_sub(window_ms);
    let (live_interactive, live_background, in_window, oldest): (i64, i64, i64, Option<i64>) = db
        .query_row(
        "SELECT \
               COALESCE(SUM(class='interactive' AND released_at IS NULL AND expires_at>?2),0), \
               COALESCE(SUM(class='background' AND released_at IS NULL AND expires_at>?2),0), \
               COUNT(DISTINCT CASE WHEN class='background' AND acquired_at>?3 THEN task_id END), \
               MIN(CASE WHEN class='background' AND acquired_at>?3 THEN acquired_at END) \
             FROM native_admission_leases WHERE connection=?1",
        params![connection, now, window_start],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let paused_until: Option<i64> = db
        .query_row(
            "SELECT paused_until FROM native_connection_pauses WHERE connection=?1 AND paused_until>?2",
            params![connection, now],
            |row| row.get(0),
        )
        .optional()?;
    let count = |n: i64| u32::try_from(n).unwrap_or(u32::MAX);
    Ok(AdmissionSnapshot {
        live_interactive: count(live_interactive),
        live_background: count(live_background),
        background_in_window: count(in_window),
        oldest_background_in_window: oldest,
        paused_until,
    })
}

fn acquire(db: &Connection, request: AcquireAdmission) -> rusqlite::Result<AdmissionDecision> {
    if let Err(refusal) = validate_acquire(&request) {
        return Ok(AdmissionDecision::Refused(refusal));
    }
    let existing = db
        .query_row(
            &format!("SELECT {LEASE_COLUMNS} FROM native_admission_leases WHERE attempt_id=?1"),
            params![request.attempt_id],
            lease_row,
        )
        .optional()?;
    if let Some(lease) = existing {
        let live = lease.released_at.is_none() && lease.expires_at > request.now;
        return Ok(if live {
            AdmissionDecision::Admitted(lease)
        } else {
            AdmissionDecision::Refused(AdmissionRefusal::AttemptSettled)
        });
    }
    let retry: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_admission_leases WHERE connection=?1 AND task_id=?2)",
        params![request.connection, request.task_id],
        |row| row.get(0),
    )?;
    let verdict = if retry {
        AdmissionVerdict::Admit
    } else {
        let snap = snapshot(
            db,
            &request.connection,
            request.policy.window_ms,
            request.now,
        )?;
        decide(&snap, request.class, &request.policy, request.now)
    };
    match verdict {
        AdmissionVerdict::Defer(deferral) => Ok(AdmissionDecision::Deferred(deferral)),
        AdmissionVerdict::Refuse(refusal) => Ok(AdmissionDecision::Refused(refusal)),
        AdmissionVerdict::Admit => {
            db.execute(
                &format!("INSERT INTO native_admission_leases({LEASE_COLUMNS}) VALUES(?1,?2,?3,?4,?5,?6,NULL)"),
                params![
                    request.attempt_id,
                    request.task_id,
                    request.connection,
                    request.class.as_str(),
                    request.now,
                    request.expires_at,
                ],
            )?;
            Ok(AdmissionDecision::Admitted(AdmissionLease {
                attempt_id: request.attempt_id,
                task_id: request.task_id,
                connection: request.connection,
                class: request.class,
                acquired_at: request.now,
                expires_at: request.expires_at,
                released_at: None,
            }))
        }
    }
}

#[async_trait]
impl NativeAdmissionRepository for SqliteStore {
    type Error = StoreError;

    async fn acquire_admission(&self, request: AcquireAdmission) -> Result<AdmissionDecision> {
        self.call(move |db| {
            let transaction = atomic(db)?;
            let decision = acquire(&transaction, request)?;
            transaction.commit()?;
            Ok(decision)
        })
        .await
    }

    async fn extend_admission(&self, attempt_id: &str, expires_at: i64, now: i64) -> Result<bool> {
        let attempt_id = attempt_id.to_owned();
        self.call(move |db| {
            Ok(db.execute(
                "UPDATE native_admission_leases SET expires_at=MAX(expires_at, ?2) \
                 WHERE attempt_id=?1 AND released_at IS NULL AND expires_at>?3",
                params![attempt_id, expires_at, now],
            )? > 0)
        })
        .await
    }

    async fn release_admission(&self, attempt_id: &str, now: i64) -> Result<bool> {
        let attempt_id = attempt_id.to_owned();
        self.call(move |db| {
            Ok(db.execute(
                "UPDATE native_admission_leases SET released_at=?2 WHERE attempt_id=?1 AND released_at IS NULL",
                params![attempt_id, now],
            )? > 0)
        })
        .await
    }

    async fn pause_connection(
        &self,
        connection: &str,
        until: i64,
        reason: &str,
        now: i64,
    ) -> Result<i64> {
        let connection = connection.to_owned();
        let reason = reason.to_owned();
        self.call(move |db| {
            let transaction = atomic(db)?;
            transaction.execute(
                "INSERT INTO native_connection_pauses(connection, paused_until, reason, recorded_at) \
                 VALUES(?1,?2,?3,?4) \
                 ON CONFLICT(connection) DO UPDATE SET \
                   reason=CASE WHEN excluded.paused_until>paused_until THEN excluded.reason ELSE reason END, \
                   recorded_at=CASE WHEN excluded.paused_until>paused_until THEN excluded.recorded_at ELSE recorded_at END, \
                   paused_until=MAX(paused_until, excluded.paused_until)",
                params![connection, until, reason, now],
            )?;
            let effective: i64 = transaction.query_row(
                "SELECT paused_until FROM native_connection_pauses WHERE connection=?1",
                params![connection],
                |row| row.get(0),
            )?;
            transaction.commit()?;
            Ok(effective)
        })
        .await
    }

    async fn admission_snapshot(
        &self,
        connection: &str,
        window_ms: i64,
        now: i64,
    ) -> Result<AdmissionSnapshot> {
        let connection = connection.to_owned();
        self.call(move |db| Ok(snapshot(db, &connection, window_ms, now)?))
            .await
    }
}
