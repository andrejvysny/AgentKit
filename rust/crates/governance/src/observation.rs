//! Optional in-process observations of staged calls. The consumer must obtain
//! consent before attaching, join trusted records locally and never export IDs.
//! No request text, arguments, credentials, verdict reasons or tool output.
use agentkit_core::ToolContext;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::mpsc;

/// The guard chain's disposition before any human or standing approval.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardDisposition {
    NotReached,
    Allow,
    Ask,
    Deny,
    Error,
}

/// Last stage observed. Dispatch is entry to execution, not proof of an effect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallStage {
    Interrupted,
    InvalidContext,
    SchemaRefusal,
    Replay,
    DurableRefusal,
    GuardRefusal,
    ApprovalStopped,
    AdmissionRefusal,
    Dispatch,
}

/// Local join keys. Never serialize or log these identifiers. Sequence is
/// scoped to one observation channel and distinguishes retries of one call.
pub struct CallObservation {
    pub sequence: u64,
    pub run_id: String,
    pub call_id: Option<String>,
    pub attempt_id: Option<String>,
    pub policy: GuardDisposition,
    pub stage: CallStage,
}

/// Share only within a consented scope. No callbacks or blocking sends.
/// Drain before reconciling counts. A dropped or unread observation is unknown.
pub struct CallObserver {
    queue: mpsc::Sender<CallObservation>,
    started: AtomicU64,
    missed: AtomicU64,
    dispositions: [AtomicU64; 5],
}

impl CallObserver {
    pub fn channel() -> (Arc<Self>, mpsc::Receiver<CallObservation>) {
        let (queue, rx) = mpsc::channel(256);
        (
            Arc::new(Self {
                queue,
                started: AtomicU64::new(0),
                missed: AtomicU64::new(0),
                dispositions: Default::default(),
            }),
            rx,
        )
    }
    pub fn started(&self) -> u64 {
        self.started.load(Ordering::Relaxed)
    }
    /// Completed observations by disposition, including dropped records.
    /// Read after all calls have settled to reconcile the denominator.
    pub fn count(&self, disposition: GuardDisposition) -> u64 {
        self.dispositions[disposition as usize].load(Ordering::Relaxed)
    }
    pub fn missed(&self) -> u64 {
        self.missed.load(Ordering::Relaxed)
    }
}

pub(crate) struct Observation<'a> {
    sink: Option<&'a CallObserver>,
    entry: Option<CallObservation>,
}

impl<'a> Observation<'a> {
    pub(crate) fn begin(sink: Option<&'a CallObserver>, context: &ToolContext) -> Self {
        let entry = sink.map(|s| CallObservation {
            sequence: s.started.fetch_add(1, Ordering::Relaxed),
            run_id: context.run_id.clone(),
            call_id: context.tool_call_id.clone(),
            attempt_id: context.attempt_id.clone(),
            policy: GuardDisposition::NotReached,
            stage: CallStage::Interrupted,
        });
        Self { sink, entry }
    }
    pub(crate) fn policy(&mut self, policy: GuardDisposition) {
        if let Some(entry) = &mut self.entry {
            entry.policy = policy;
        }
    }
    pub(crate) fn finish(mut self, stage: CallStage) {
        if let Some(entry) = &mut self.entry {
            entry.stage = stage;
        }
    }
}

impl Drop for Observation<'_> {
    fn drop(&mut self) {
        if let (Some(sink), Some(entry)) = (self.sink, self.entry.take()) {
            sink.dispositions[entry.policy as usize].fetch_add(1, Ordering::Relaxed);
            if sink.queue.try_send(entry).is_err() {
                sink.missed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}
