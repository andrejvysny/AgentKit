//! Open sessions, one per connection, reused across calls. A session the
//! transport reports closed is dropped and reopened once; a session whose
//! link dropped is dropped and the error returned, because the call may
//! have reached the host. A session idle for longer than
//! [`SESSION_IDLE_MAX_MS`] is closed and reopened before it is used, so a
//! connection a network silently dropped is not discovered mid-command.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use agentkit_kernel::Runtime;

use crate::credential::HostCredentialSource;
use crate::error::HostError;
use crate::ids::{HostId, HostIdentityPin};
use crate::limits::SESSION_IDLE_MAX_MS;
use crate::target::{HostSession, HostTarget};
use crate::transport::HostTransport;

use super::HostBinding;

struct Entry {
    session: HostSession,
    target: HostTarget,
    pin: HostIdentityPin,
    last_used_ms: i64,
}

/// Why a call failed: before any session was open (nothing was sent), or
/// during the call itself.
#[derive(Debug)]
pub(super) enum CallFailure {
    /// Fetching the credential or opening the session failed. No request
    /// of the call left this process.
    Connect(HostError),
    /// The call failed after a session was open.
    Call(HostError),
}

impl CallFailure {
    pub(super) fn into_error(self) -> HostError {
        match self {
            Self::Connect(error) | Self::Call(error) => error,
        }
    }
}

pub(super) struct Sessions {
    transport: Arc<dyn HostTransport>,
    credentials: Arc<dyn HostCredentialSource>,
    runtime: Arc<dyn Runtime>,
    open: Mutex<HashMap<HostId, Entry>>,
}

impl Sessions {
    pub(super) fn new(
        transport: Arc<dyn HostTransport>,
        credentials: Arc<dyn HostCredentialSource>,
        runtime: Arc<dyn Runtime>,
    ) -> Self {
        Self {
            transport,
            credentials,
            runtime,
            open: Mutex::new(HashMap::new()),
        }
    }

    /// A new session, not shared with other calls.
    pub(super) async fn open(&self, binding: &HostBinding) -> Result<HostSession, HostError> {
        let credential = self.credentials.credential(&binding.target.host_id).await?;
        self.transport
            .connect(&binding.target, &binding.pin, credential)
            .await
    }

    pub(super) async fn close(&self, session: &HostSession) {
        self.forget(session);
        self.transport.disconnect(session).await;
    }

    pub(super) async fn close_all(&self) {
        let drained: Vec<Entry> = {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            open.drain().map(|(_, entry)| entry).collect()
        };
        for entry in drained {
            self.transport.disconnect(&entry.session).await;
        }
    }

    /// Run `call` on the shared session of `binding`'s connection.
    pub(super) async fn call<T, F, Fut>(
        &self,
        binding: &HostBinding,
        call: F,
    ) -> Result<T, CallFailure>
    where
        F: Fn(HostSession) -> Fut,
        Fut: Future<Output = Result<T, HostError>>,
    {
        let session = self.current(binding).await.map_err(CallFailure::Connect)?;
        let answer = match call(session.clone()).await {
            Err(HostError::NotConnected { .. }) => {
                self.forget(&session);
                let session = self.current(binding).await.map_err(CallFailure::Connect)?;
                let answer = call(session.clone()).await;
                self.after_call(&session, &answer);
                answer
            }
            answer => {
                self.after_call(&session, &answer);
                answer
            }
        };
        answer.map_err(CallFailure::Call)
    }

    /// Forget a session the call found closed or lost; otherwise note its
    /// use.
    fn after_call<T>(&self, session: &HostSession, answer: &Result<T, HostError>) {
        if matches!(
            answer,
            Err(HostError::NotConnected { .. } | HostError::Disconnected { .. })
        ) {
            self.forget(session);
        } else {
            self.touch(session);
        }
    }

    /// The shared session, opened when there is none, when it has been idle
    /// too long, or when the binding's target or pin changed since it was
    /// opened. Racing first uses keep the session that was stored first and
    /// close their own, so a session another call is using is never closed
    /// by this.
    async fn current(&self, binding: &HostBinding) -> Result<HostSession, HostError> {
        let now = self.runtime.now_ms();
        let stale = {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            match open.get_mut(&binding.target.host_id) {
                Some(entry)
                    if entry.target == binding.target
                        && entry.pin == binding.pin
                        && now.saturating_sub(entry.last_used_ms) <= SESSION_IDLE_MAX_MS =>
                {
                    entry.last_used_ms = now;
                    return Ok(entry.session.clone());
                }
                Some(_) => open.remove(&binding.target.host_id),
                None => None,
            }
        };
        if let Some(entry) = stale {
            self.transport.disconnect(&entry.session).await;
        }
        let session = self.open(binding).await?;
        let (kept, replaced) = {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            match open.get_mut(&binding.target.host_id) {
                Some(entry) if entry.target == binding.target && entry.pin == binding.pin => {
                    entry.last_used_ms = now;
                    (Some(entry.session.clone()), None)
                }
                // No entry, or one for an older target or pin, which no call
                // of this binding uses: replace it.
                _ => {
                    let replaced = open.insert(
                        binding.target.host_id.clone(),
                        Entry {
                            session: session.clone(),
                            target: binding.target.clone(),
                            pin: binding.pin.clone(),
                            last_used_ms: now,
                        },
                    );
                    (None, replaced)
                }
            }
        };
        if let Some(entry) = replaced {
            self.transport.disconnect(&entry.session).await;
        }
        match kept {
            Some(existing) => {
                // Another first use stored its session while this one
                // connected: use that one and close the session nobody holds.
                self.transport.disconnect(&session).await;
                Ok(existing)
            }
            None => Ok(session),
        }
    }

    fn touch(&self, session: &HostSession) {
        let now = self.runtime.now_ms();
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = open.get_mut(session.host_id())
            && &entry.session == session
        {
            entry.last_used_ms = entry.last_used_ms.max(now);
        }
    }

    fn forget(&self, session: &HostSession) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open
            .get(session.host_id())
            .is_some_and(|entry| &entry.session == session)
        {
            open.remove(session.host_id());
        }
    }
}
