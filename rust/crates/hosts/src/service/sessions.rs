//! Open sessions, one per connection, reused across calls. A session the
//! transport reports closed is dropped and reopened once; a session whose
//! link dropped is dropped and the error returned, because the call may
//! have reached the host.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use crate::credential::HostCredentialSource;
use crate::error::HostError;
use crate::ids::{HostId, HostIdentityPin};
use crate::target::{HostSession, HostTarget};
use crate::transport::HostTransport;

use super::HostBinding;

struct Entry {
    session: HostSession,
    target: HostTarget,
    pin: HostIdentityPin,
}

pub(super) struct Sessions {
    transport: Arc<dyn HostTransport>,
    credentials: Arc<dyn HostCredentialSource>,
    open: Mutex<HashMap<HostId, Entry>>,
}

impl Sessions {
    pub(super) fn new(
        transport: Arc<dyn HostTransport>,
        credentials: Arc<dyn HostCredentialSource>,
    ) -> Self {
        Self {
            transport,
            credentials,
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
    ) -> Result<T, HostError>
    where
        F: Fn(HostSession) -> Fut,
        Fut: Future<Output = Result<T, HostError>>,
    {
        let session = self.current(binding).await?;
        match call(session.clone()).await {
            Err(HostError::NotConnected { .. }) => {
                self.forget(&session);
                let session = self.current(binding).await?;
                let answer = call(session.clone()).await;
                if matches!(
                    answer,
                    Err(HostError::NotConnected { .. } | HostError::Disconnected { .. })
                ) {
                    self.forget(&session);
                }
                answer
            }
            Err(error @ HostError::Disconnected { .. }) => {
                self.forget(&session);
                Err(error)
            }
            answer => answer,
        }
    }

    /// The shared session, opened when there is none or when the binding's
    /// target or pin changed since it was opened.
    async fn current(&self, binding: &HostBinding) -> Result<HostSession, HostError> {
        let stale = {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            match open.get(&binding.target.host_id) {
                Some(entry) if entry.target == binding.target && entry.pin == binding.pin => {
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
        let replaced = {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            open.insert(
                binding.target.host_id.clone(),
                Entry {
                    session: session.clone(),
                    target: binding.target.clone(),
                    pin: binding.pin.clone(),
                },
            )
        };
        // Two first calls raced and both connected: keep the newer one.
        if let Some(entry) = replaced {
            self.transport.disconnect(&entry.session).await;
        }
        Ok(session)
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
