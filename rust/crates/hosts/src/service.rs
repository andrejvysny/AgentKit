//! The host service: the one way a tool reaches a host. It writes the
//! journal row before anything is sent, keeps the outcome of a lost link
//! uncertain until the host's own evidence settles it, and holds open
//! sessions so calls of one run reuse a connection.
//!
//! Time comes from the kernel `Runtime`; key material from the consumer's
//! [`HostCredentialSource`] at each connect and nowhere else.

mod files;
mod sessions;
mod settle;

use std::sync::Arc;

use agentkit_kernel::Runtime;

use crate::command::{CommandRequest, CommandState, Effect, Observation};
use crate::credential::HostCredentialSource;
use crate::error::{HostError, LimitKind, RepositoryError};
use crate::ids::{HostIdentityPin, OperationId, Sha256};
use crate::limits::{EXEC_TIMEOUT_DEFAULT_MS, OBSERVE_CHUNK_MAX_BYTES};
use crate::operation::{
    HostOperation, InsertOutcome, NewOperation, NotStartedReason, OperationKind, OperationOutcome,
    OperationPhase, OperationUpdate,
};
use crate::path::{RelPath, RemoteRoot};
use crate::repository::HostOperationRepository;
use crate::target::{HostDescriptor, HostTarget, PresentedHostKey};
use crate::transport::HostTransport;

pub use files::WriteRequest;
use sessions::{CallFailure, Sessions};
use settle::PendingSettle;

/// The connection, pin and root a run is attached to. The consumer resolves
/// it at admission (ADR 0058 §4); no tool argument can change it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostBinding {
    /// Where to connect.
    pub target: HostTarget,
    /// The host key the owner pinned.
    pub pin: HostIdentityPin,
    /// The working root.
    pub root: RemoteRoot,
}

/// One command to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCommand {
    /// The governance `execution_id`.
    pub operation_id: OperationId,
    /// Digest of the canonical arguments.
    pub args_digest: Sha256,
    /// Folder below the root to start in.
    pub cwd: RelPath,
    /// Shell text.
    pub command: String,
    /// Wall-clock limit; [`EXEC_TIMEOUT_DEFAULT_MS`] when `None`.
    pub timeout_ms: Option<u64>,
    /// The caller's classification. Doubt is [`Effect::Changing`].
    pub effect: Effect,
}

/// The journal row after a run or write call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dispatched {
    /// The row as it stands now.
    pub operation: HostOperation,
    /// True when the operation was already recorded and nothing was sent.
    pub replayed: bool,
}

/// Drives a [`HostTransport`] and a [`HostOperationRepository`].
pub struct HostService {
    transport: Arc<dyn HostTransport>,
    journal: Arc<dyn HostOperationRepository>,
    runtime: Arc<dyn Runtime>,
    sessions: Sessions,
}

impl HostService {
    /// A service over these ports.
    pub fn new(
        transport: Arc<dyn HostTransport>,
        journal: Arc<dyn HostOperationRepository>,
        credentials: Arc<dyn HostCredentialSource>,
        runtime: Arc<dyn Runtime>,
    ) -> Self {
        Self {
            sessions: Sessions::new(transport.clone(), credentials, runtime.clone()),
            transport,
            journal,
            runtime,
        }
    }

    /// What the transport is and guarantees.
    pub fn describe(&self) -> HostDescriptor {
        self.transport.describe()
    }

    /// The key a host presents, for the owner to compare before pinning.
    pub async fn probe(&self, target: &HostTarget) -> Result<PresentedHostKey, HostError> {
        self.transport.probe(target).await
    }

    /// Open a session under the pin and close it again: proves the address,
    /// the pin and the credential without running anything.
    pub async fn test(&self, binding: &HostBinding) -> Result<(), HostError> {
        let session = self.sessions.open(binding).await?;
        self.sessions.close(&session).await;
        Ok(())
    }

    /// Close every open session.
    pub async fn close_all(&self) {
        self.sessions.close_all().await;
    }

    /// Record and start a command. A replay of a recorded operation sends
    /// nothing: it returns the row, or refuses with
    /// [`HostError::Uncertain`] or [`HostError::NotStarted`] when the row
    /// says so. A link lost during the dispatch, or a call dropped before it
    /// settled, leaves the row `Uncertain`; a refusal before anything was
    /// sent settles it as not started.
    pub async fn run(
        &self,
        binding: &HostBinding,
        command: RunCommand,
    ) -> Result<Dispatched, HostError> {
        let request = CommandRequest {
            operation_id: command.operation_id,
            args_digest: command.args_digest,
            root: binding.root.clone(),
            cwd: command.cwd,
            command: command.command,
            timeout_ms: command.timeout_ms.unwrap_or(EXEC_TIMEOUT_DEFAULT_MS),
        };
        request.validate()?;
        let new = NewOperation {
            id: request.operation_id.clone(),
            host_id: binding.target.host_id.clone(),
            root: binding.root.clone(),
            kind: OperationKind::Command,
            effect: command.effect,
            args_digest: request.args_digest.clone(),
        };
        if let Some(existing) = self.record(&new).await? {
            return Ok(existing);
        }
        let id = request.operation_id.clone();
        let pending = self.pending(&id);
        let answer = self
            .sessions
            .call(binding, |session| {
                let transport = self.transport.clone();
                let request = request.clone();
                async move { transport.dispatch(&session, &request).await }
            })
            .await;
        let settled = match answer {
            Ok(ack) => self
                .apply_state(&id, ack.state)
                .await
                .map(|operation| Dispatched {
                    operation,
                    replayed: false,
                }),
            Err(failure) => Err(self.settle_failed_send(&id, failure).await),
        };
        pending.disarm();
        settled
    }

    /// State and output of a command after `after_seq`. Moves the journal
    /// row with the host's evidence: an uncertain command the host reports
    /// running or finished is settled by it. A link lost here makes an open
    /// row uncertain.
    pub async fn observe(
        &self,
        binding: &HostBinding,
        operation_id: &OperationId,
        after_seq: u64,
        limit_bytes: u64,
    ) -> Result<Observation, HostError> {
        if limit_bytes == 0 || limit_bytes > OBSERVE_CHUNK_MAX_BYTES {
            return Err(HostError::LimitExceeded {
                kind: LimitKind::Read,
                context: format!("observe of {limit_bytes} bytes"),
            });
        }
        let row = self.own_command(binding, operation_id).await?;
        if matches!(row.outcome, Some(OperationOutcome::NotStarted(_))) {
            return Err(HostError::NotStarted(operation_id.clone()));
        }
        let answer = self
            .sessions
            .call(binding, |session| {
                let transport = self.transport.clone();
                let id = operation_id.clone();
                async move {
                    transport
                        .observe(&session, &id, after_seq, limit_bytes)
                        .await
                }
            })
            .await
            .map_err(CallFailure::into_error);
        match answer {
            Ok(observation) => {
                match observation.state {
                    // The host lost evidence of a command it was running.
                    CommandState::Unknown if row.phase == OperationPhase::Running => {
                        self.advance(operation_id, OperationUpdate::to(OperationPhase::Uncertain))
                            .await?;
                    }
                    CommandState::Unknown => {}
                    state if row.phase.is_open() => {
                        self.apply_state(operation_id, state).await?;
                    }
                    _ => {}
                }
                Ok(observation)
            }
            Err(error @ HostError::Disconnected { .. }) => {
                if row.phase.is_open() {
                    let now = self
                        .advance(operation_id, OperationUpdate::to(OperationPhase::Uncertain))
                        .await?;
                    if now.phase.is_open() {
                        return Err(HostError::Uncertain(operation_id.clone()));
                    }
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    /// Ask the host to end a command's process group. The outcome is read
    /// with [`Self::observe`].
    pub async fn cancel(
        &self,
        binding: &HostBinding,
        operation_id: &OperationId,
    ) -> Result<(), HostError> {
        self.own_command(binding, operation_id).await?;
        self.sessions
            .call(binding, |session| {
                let transport = self.transport.clone();
                let id = operation_id.clone();
                async move { transport.cancel(&session, &id).await }
            })
            .await
            .map_err(CallFailure::into_error)
    }

    /// The owner settles an uncertain operation without evidence. Any other
    /// phase is refused: a running operation is cancelled instead, and a
    /// `Dispatching` row may belong to a dispatch still in flight (after a
    /// restart, [`Self::recover`] makes such rows uncertain first).
    pub async fn abandon(&self, operation_id: &OperationId) -> Result<HostOperation, HostError> {
        let row = self
            .journal
            .operation(operation_id)
            .await?
            .ok_or_else(|| HostError::OperationNotFound(operation_id.clone()))?;
        match row.phase {
            OperationPhase::Uncertain => {
                self.update(
                    operation_id,
                    OperationUpdate::finished(OperationOutcome::Abandoned),
                )
                .await
            }
            from => Err(HostError::Repository(RepositoryError::InvalidTransition {
                operation_id: operation_id.clone(),
                from,
                to: OperationPhase::Finished,
            })),
        }
    }

    /// After a restart: every row still `Dispatching` or `Running` was left
    /// by a process that no longer holds its link, so it becomes
    /// `Uncertain`. Returns the rows it moved.
    pub async fn recover(&self) -> Result<Vec<HostOperation>, HostError> {
        let mut moved = Vec::new();
        for row in self.journal.open_operations(None).await? {
            if matches!(
                row.phase,
                OperationPhase::Dispatching | OperationPhase::Running
            ) {
                moved.push(
                    self.advance(&row.id, OperationUpdate::to(OperationPhase::Uncertain))
                        .await?,
                );
            }
        }
        Ok(moved)
    }

    /// Open journal rows of one host, oldest first.
    pub async fn open_operations(
        &self,
        binding: &HostBinding,
    ) -> Result<Vec<HostOperation>, HostError> {
        Ok(self
            .journal
            .open_operations(Some(&binding.target.host_id))
            .await?)
    }

    /// Insert the row; `Some` when it was already recorded (a replay).
    async fn record(&self, new: &NewOperation) -> Result<Option<Dispatched>, HostError> {
        let now = self.runtime.now_ms();
        match self.journal.insert_operation(new, now).await {
            Ok(InsertOutcome::Inserted(_)) => Ok(None),
            Ok(InsertOutcome::Existing(operation)) => {
                match (&operation.phase, &operation.outcome) {
                    (_, Some(OperationOutcome::NotStarted(_))) => {
                        Err(HostError::NotStarted(operation.id))
                    }
                    (OperationPhase::Uncertain, _) => Err(HostError::Uncertain(operation.id)),
                    _ => Ok(Some(Dispatched {
                        operation,
                        replayed: true,
                    })),
                }
            }
            Err(RepositoryError::RootBusy { holder }) => Err(HostError::Busy { holder }),
            Err(RepositoryError::OperationConflict(id)) => Err(HostError::OperationConflict(id)),
            Err(error) => Err(error.into()),
        }
    }

    /// The journal row of a command of this binding's host and root. A row
    /// of another host or root reads as not found, so an id cannot reach
    /// another binding's operation.
    async fn own_command(
        &self,
        binding: &HostBinding,
        operation_id: &OperationId,
    ) -> Result<HostOperation, HostError> {
        match self.journal.operation(operation_id).await? {
            Some(row)
                if row.host_id == binding.target.host_id
                    && row.root == binding.root
                    && row.kind == OperationKind::Command =>
            {
                Ok(row)
            }
            _ => Err(HostError::OperationNotFound(operation_id.clone())),
        }
    }

    /// Record what a failed send means and return the error to report. A
    /// failure before any session was open, or one the transport says
    /// sent nothing, settles the row as not started; anything else leaves
    /// it uncertain. A journal refusal never hides the transport's error.
    async fn settle_failed_send(&self, id: &OperationId, failure: CallFailure) -> HostError {
        let (error, sent_nothing) = match failure {
            CallFailure::Connect(error) => (error, true),
            CallFailure::Call(error) => {
                let sent_nothing = error.nothing_sent();
                (error, sent_nothing)
            }
        };
        let update = if sent_nothing {
            OperationUpdate::finished(OperationOutcome::NotStarted(not_started_reason(&error)))
        } else {
            OperationUpdate::to(OperationPhase::Uncertain)
        };
        if let Err(journal) = self.advance(id, update).await {
            return journal;
        }
        match error {
            HostError::Disconnected { .. } if !sent_nothing => HostError::Uncertain(id.clone()),
            other => other,
        }
    }

    /// A guard that makes the row uncertain if the call is dropped before
    /// it settles it.
    fn pending(&self, id: &OperationId) -> PendingSettle {
        PendingSettle::new(self.journal.clone(), self.runtime.clone(), id.clone())
    }

    async fn apply_state(
        &self,
        id: &OperationId,
        state: CommandState,
    ) -> Result<HostOperation, HostError> {
        let update = match state {
            CommandState::Unknown => OperationUpdate::to(OperationPhase::Uncertain),
            CommandState::Running => OperationUpdate::to(OperationPhase::Running),
            CommandState::Exited(code) => OperationUpdate::finished(OperationOutcome::Exited(code)),
            CommandState::Signalled(signal) => {
                OperationUpdate::finished(OperationOutcome::Signalled(signal))
            }
            CommandState::TimedOut => OperationUpdate::finished(OperationOutcome::TimedOut),
            CommandState::Cancelled => OperationUpdate::finished(OperationOutcome::Cancelled),
        };
        self.advance(id, update).await
    }

    /// Apply an update that comes from evidence read before it. A row that
    /// was settled meanwhile wins: the update is dropped and the settled
    /// row returned, so a stale state never turns a result into an error.
    async fn advance(
        &self,
        id: &OperationId,
        update: OperationUpdate,
    ) -> Result<HostOperation, HostError> {
        Ok(settle::advance(self.journal.as_ref(), self.runtime.now_ms(), id, &update).await?)
    }

    async fn update(
        &self,
        id: &OperationId,
        update: OperationUpdate,
    ) -> Result<HostOperation, HostError> {
        let now = self.runtime.now_ms();
        Ok(self.journal.update_operation(id, &update, now).await?)
    }
}

fn not_started_reason(error: &HostError) -> NotStartedReason {
    match error {
        HostError::Unreachable { .. } => NotStartedReason::Unreachable,
        HostError::IdentityChanged { .. } => NotStartedReason::IdentityChanged,
        HostError::AuthFailed { .. } => NotStartedReason::AuthFailed,
        _ => NotStartedReason::Refused,
    }
}
