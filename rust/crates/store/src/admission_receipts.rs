//! The SQLite store as the task admission receipt ledger (AGENTKIT-233,
//! schema version 26): the adapter side of
//! `agentkit_engine::AdmissionReceiptRepository`.
//!
//! The receipt and the task row are written in one transaction on the
//! store's single worker. The receipt table has no foreign key to `tasks`,
//! so every task deletion path leaves receipts in place.

use agentkit_engine::{
    AdmissionLookup, AdmissionReceipt, AdmissionReceiptRepository, ReceiptedAdmission, SubmitTask,
    TaskRecord, admission_envelope_digest, classify_receipt,
};
use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, params};

use crate::transaction::atomic;
use crate::util::get;
use crate::{SqliteStore, StoreError};

type Result<T> = std::result::Result<T, StoreError>;

fn receipt(db: &Connection, key: &str) -> Result<Option<AdmissionReceipt>> {
    Ok(db
        .query_row(
            "SELECT admission_key,envelope_digest,task_id,kind,scope,admitted_at FROM task_admission_receipts WHERE admission_key=?",
            [key],
            |row| {
                Ok(AdmissionReceipt {
                    admission_key: row.get(0)?,
                    envelope_digest: row.get(1)?,
                    task_id: row.get(2)?,
                    kind: row.get(3)?,
                    scope_id: row.get(4)?,
                    admitted_at: row.get(5)?,
                })
            },
        )
        .optional()?)
}

fn task(db: &Connection, task_id: &str) -> Result<Option<TaskRecord>> {
    get(db, "tasks", "id", task_id)
}

fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(StoreError::InvalidInput(
            "admission key must be nonempty".into(),
        ));
    }
    Ok(())
}

impl SqliteStore {
    /// Every receipt that names `task_id`, oldest first. Diagnostic read.
    pub async fn admission_receipts_for_task(
        &self,
        task_id: &str,
    ) -> Result<Vec<AdmissionReceipt>> {
        let task_id = task_id.to_owned();
        self.call(move |db| {
            let mut statement = db.prepare(
                "SELECT admission_key FROM task_admission_receipts WHERE task_id=? ORDER BY admitted_at, admission_key",
            )?;
            let keys = statement
                .query_map([&task_id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            keys.iter()
                .filter_map(|key| receipt(db, key).transpose())
                .collect()
        })
        .await
    }
}

#[async_trait]
impl AdmissionReceiptRepository for SqliteStore {
    type Error = StoreError;

    async fn admit_with_receipt(
        &self,
        input: SubmitTask,
        admission_key: &str,
    ) -> Result<ReceiptedAdmission> {
        validate_key(admission_key)?;
        let key = admission_key.to_owned();
        self.call(move |db| {
            let transaction = atomic(db)?;
            let digest = admission_envelope_digest(&input);
            if let Some(existing) = receipt(&transaction, &key)? {
                if existing.envelope_digest != digest {
                    return Ok(ReceiptedAdmission::Conflicting { receipt: existing });
                }
                let task = task(&transaction, &existing.task_id)?;
                return Ok(ReceiptedAdmission::Replayed {
                    receipt: existing,
                    task: task.map(Box::new),
                });
            }
            let admitted_at = input.now;
            let task = crate::tasks::insert(&transaction, input)?;
            let receipt = AdmissionReceipt {
                admission_key: key,
                envelope_digest: digest,
                task_id: task.task_id.clone(),
                kind: task.kind.clone(),
                scope_id: task.scope_id.clone(),
                admitted_at,
            };
            transaction.execute(
                "INSERT INTO task_admission_receipts VALUES(?,?,?,?,?,?)",
                params![
                    receipt.admission_key,
                    receipt.envelope_digest,
                    receipt.task_id,
                    receipt.kind,
                    receipt.scope_id,
                    receipt.admitted_at
                ],
            )?;
            transaction.commit()?;
            Ok(ReceiptedAdmission::Admitted {
                receipt,
                task: Box::new(task),
            })
        })
        .await
    }

    async fn lookup_admission(
        &self,
        admission_key: &str,
        envelope_digest: &str,
    ) -> Result<AdmissionLookup> {
        validate_key(admission_key)?;
        let (key, digest) = (admission_key.to_owned(), envelope_digest.to_owned());
        self.call(move |db| {
            let Some(found) = receipt(db, &key)? else {
                return Ok(AdmissionLookup::ProvenAbsent);
            };
            let task = task(db, &found.task_id)?;
            Ok(classify_receipt(found, &digest, task))
        })
        .await
    }
}
