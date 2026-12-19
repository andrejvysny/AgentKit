//! Task admission receipts (ADR 0054, AGENTKIT-233).
//!
//! A consumer that admits a task from another database (an outbox, a
//! pending intent) cannot tell, after a crash, "the task was admitted and
//! later deleted" from "the task was never admitted" by reading tasks
//! alone. A receipt closes that gap: it is written in the same transaction
//! as the task row, it is keyed by the consumer's admission key, and it is
//! never removed when the task is deleted. A lookup that finds no receipt
//! therefore proves the key was never admitted on this store.

use crate::{RepositoryFault, SubmitTask, TaskRecord};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// The immutable record of one keyed admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmissionReceipt {
    pub admission_key: String,
    pub envelope_digest: String,
    pub task_id: String,
    pub kind: String,
    pub scope_id: String,
    pub admitted_at: i64,
}

/// The answer of a receipt lookup. A store fault is the fourth answer
/// ("unavailable") and travels as the port's `Err`.
#[derive(Clone, Debug, PartialEq)]
pub enum AdmissionLookup {
    /// The key was admitted with the same envelope. `task` is `None` when
    /// the task has since been deleted; the admission still happened.
    Matching {
        receipt: AdmissionReceipt,
        task: Option<Box<TaskRecord>>,
    },
    /// The key was admitted with a different envelope.
    Conflicting { receipt: AdmissionReceipt },
    /// No receipt exists: the key was never admitted on this store.
    ProvenAbsent,
}

/// The outcome of a receipted admission.
#[derive(Clone, Debug, PartialEq)]
pub enum ReceiptedAdmission {
    /// This call created the task and its receipt.
    Admitted {
        receipt: AdmissionReceipt,
        task: Box<TaskRecord>,
    },
    /// An earlier call admitted the same envelope under this key; nothing
    /// new was written. `task` is `None` when that task was deleted.
    Replayed {
        receipt: AdmissionReceipt,
        task: Option<Box<TaskRecord>>,
    },
    /// The key is already bound to a different envelope; nothing was
    /// written.
    Conflicting { receipt: AdmissionReceipt },
}

/// The digest that identifies what a task asks for: kind, scope, payload
/// and dependencies. The task id, priority and timing are excluded, so a
/// consumer retrying with a fresh task id under the same key still matches.
pub fn admission_envelope_digest(input: &SubmitTask) -> String {
    agentkit_kernel::canonical_sha256(&json!({
        "kind": input.kind,
        "scope": input.scope_id,
        "payload": input.payload,
        "dependsOn": input.depends_on,
        "parentTaskId": input.parent_task_id,
    }))
}

/// Port for receipted admission. Implemented by the task store itself,
/// because the receipt and the task must commit together.
#[async_trait]
pub trait AdmissionReceiptRepository: Clone + Send + Sync + 'static {
    type Error: RepositoryFault;

    /// Admit `input` under `admission_key`, or report the earlier
    /// admission of that key. The task row and the receipt commit in one
    /// transaction. An empty key is invalid input.
    async fn admit_with_receipt(
        &self,
        input: SubmitTask,
        admission_key: &str,
    ) -> Result<ReceiptedAdmission, Self::Error>;

    /// Resolve `admission_key` against the expected envelope digest.
    async fn lookup_admission(
        &self,
        admission_key: &str,
        envelope_digest: &str,
    ) -> Result<AdmissionLookup, Self::Error>;
}

/// Classify a stored receipt against an expected digest.
pub fn classify_receipt(
    receipt: AdmissionReceipt,
    envelope_digest: &str,
    task: Option<TaskRecord>,
) -> AdmissionLookup {
    if receipt.envelope_digest == envelope_digest {
        AdmissionLookup::Matching {
            receipt,
            task: task.map(Box::new),
        }
    } else {
        AdmissionLookup::Conflicting { receipt }
    }
}

impl<R> crate::AgentHost<R>
where
    R: crate::TaskRepository
        + AdmissionReceiptRepository<Error = <R as crate::TaskRepository>::Error>,
{
    /// [`crate::AgentHost::submit`] under an admission key. Refused before
    /// any row lands when no executor exists for the kind, like `submit`.
    /// A replay or a conflict writes nothing and does not wake a worker.
    pub async fn submit_receipted(
        &self,
        input: SubmitTask,
        admission_key: &str,
    ) -> crate::EngineResult<ReceiptedAdmission, <R as crate::TaskRepository>::Error> {
        if !self.supports(&input.kind) {
            return Err(crate::EngineError::NoExecutorForKind(input.kind));
        }
        let outcome = self
            .store()
            .admit_with_receipt(input, admission_key)
            .await
            .map_err(crate::EngineError::Store)?;
        if matches!(outcome, ReceiptedAdmission::Admitted { .. }) {
            self.wake();
        }
        Ok(outcome)
    }
}
