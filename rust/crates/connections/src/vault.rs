//! Hardware independent scoped secret handles and use-time grants.
//!
//! The provider is deliberately an injected port. The in-memory implementation
//! is for tests and ephemeral use only; it does not claim at-rest protection.
use crate::Secret;
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use thiserror::Error;
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SecretScope {
    pub owner: String,
    pub origin: String,
    pub tool: String,
    pub method: String,
    pub path: String,
}

impl SecretScope {
    pub fn new(
        owner: impl Into<String>,
        origin: impl Into<String>,
        tool: impl Into<String>,
        method: impl Into<String>,
        path: impl Into<String>,
    ) -> Result<Self, VaultError> {
        let scope = Self {
            owner: owner.into(),
            origin: origin.into(),
            tool: tool.into(),
            method: method.into(),
            path: path.into(),
        };
        scope.validate()?;
        Ok(scope)
    }

    fn validate(&self) -> Result<(), VaultError> {
        if self.owner.is_empty()
            || self.tool.is_empty()
            || self.method.is_empty()
            || self.path.is_empty()
        {
            return Err(VaultError::InvalidScope);
        }
        let url = url::Url::parse(&self.origin).map_err(|_| VaultError::InvalidScope)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || url.path() != "/"
            || url.username() != ""
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !self.path.starts_with('/')
            || self.path.chars().any(char::is_control)
            || self.method.bytes().any(|b| !b.is_ascii_uppercase())
        {
            return Err(VaultError::InvalidScope);
        }
        Ok(())
    }
}

/// Opaque reference only; credential contents never appear in handles.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScopedSecretHandle {
    id: Uuid,
    scope: SecretScope,
}
impl ScopedSecretHandle {
    pub fn id(&self) -> Uuid {
        self.id
    }
    pub fn scope(&self) -> &SecretScope {
        &self.scope
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UseGrant {
    id: Uuid,
    handle_id: Uuid,
    scope: SecretScope,
    expires_at: u64,
}
impl UseGrant {
    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretAuditEvent {
    pub handle_id: Uuid,
    pub owner: String,
    pub tool: String,
    pub origin: String,
    pub method: String,
    pub path: String,
    pub outcome: AuditOutcome,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuditOutcome {
    Granted,
    Denied,
    Revoked,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum VaultError {
    #[error("invalid secret scope")]
    InvalidScope,
    #[error("secret handle is unknown")]
    UnknownHandle,
    #[error("secret grant is missing, expired, revoked, or out of scope")]
    GrantDenied,
    #[error("secret provider is unavailable")]
    ProviderUnavailable,
    #[error("secret migration source or destination is unavailable")]
    MigrationFailed,
    #[error("broker request is invalid or outside the approved HTTPS scope")]
    RequestDenied,
    #[error("synthetic broker transport is unavailable")]
    TransportUnavailable,
    #[error("operator key is unavailable")]
    OperatorKeyUnavailable,
    #[error("sealed secret record is missing")]
    RecordMissing,
    #[error("sealed secret record failed authentication")]
    IntegrityCheckFailed,
    #[error("sealed secret record storage failed")]
    RecordStorageFailed,
    #[error("secure randomness is unavailable")]
    RandomUnavailable,
}

pub trait ScopedSecretProvider: Send + Sync {
    /// Create only. A collision, including another owner's ID, must not replace a record.
    fn write(&self, id: Uuid, scope: &SecretScope, secret: Secret) -> Result<(), VaultError>;
    fn read(&self, id: Uuid, scope: &SecretScope) -> Result<Secret, VaultError>;
    fn delete(&self, id: Uuid) -> Result<(), VaultError>;
    fn delete_if_matches(
        &self,
        id: Uuid,
        scope: &SecretScope,
        value: &str,
    ) -> Result<(), VaultError>;
}

/// Durable storage for authenticated ciphertext records. `put` must atomically
/// create a new record and refuse any existing ID. For replacement use compare_and_put.
/// Existing records remain available during migration and callers should keep the prior operator key
/// until a rotation has been verified after reopening the provider.
pub trait SealedSecretRecordStore: Send + Sync {
    fn get(&self, id: Uuid) -> Result<Vec<u8>, VaultError>;
    fn put(&self, id: Uuid, record: Vec<u8>) -> Result<(), VaultError>;
    /// Replace only if the stored bytes still match `expected`.
    fn compare_and_put(&self, id: Uuid, expected: &[u8], record: Vec<u8>)
    -> Result<(), VaultError>;
    fn compare_and_delete(&self, id: Uuid, expected: &[u8]) -> Result<(), VaultError>;
    fn delete(&self, id: Uuid) -> Result<(), VaultError>;
}

/// Volatile ciphertext-record store for tests and explicitly ephemeral use.
#[derive(Default)]
pub struct MemorySealedSecretRecordStore {
    records: Mutex<BTreeMap<Uuid, Vec<u8>>>,
}

impl SealedSecretRecordStore for MemorySealedSecretRecordStore {
    fn get(&self, id: Uuid) -> Result<Vec<u8>, VaultError> {
        self.records
            .lock()
            .map_err(|_| VaultError::RecordStorageFailed)?
            .get(&id)
            .cloned()
            .ok_or(VaultError::RecordMissing)
    }

    fn put(&self, id: Uuid, record: Vec<u8>) -> Result<(), VaultError> {
        let mut entries = self
            .records
            .lock()
            .map_err(|_| VaultError::RecordStorageFailed)?;
        let std::collections::btree_map::Entry::Vacant(slot) = entries.entry(id) else {
            return Err(VaultError::RecordStorageFailed);
        };
        slot.insert(record);
        Ok(())
    }

    fn compare_and_put(
        &self,
        id: Uuid,
        expected: &[u8],
        record: Vec<u8>,
    ) -> Result<(), VaultError> {
        let mut records = self
            .records
            .lock()
            .map_err(|_| VaultError::RecordStorageFailed)?;
        match records.get(&id) {
            Some(current) if current.as_slice() == expected => {
                records.insert(id, record);
                Ok(())
            }
            _ => Err(VaultError::RecordStorageFailed),
        }
    }

    fn compare_and_delete(&self, id: Uuid, expected: &[u8]) -> Result<(), VaultError> {
        let mut records = self
            .records
            .lock()
            .map_err(|_| VaultError::RecordStorageFailed)?;
        match records.get(&id) {
            Some(current) if current.as_slice() == expected => {
                records.remove(&id);
                Ok(())
            }
            _ => Err(VaultError::RecordStorageFailed),
        }
    }

    fn delete(&self, id: Uuid) -> Result<(), VaultError> {
        self.records
            .lock()
            .map_err(|_| VaultError::RecordStorageFailed)?
            .remove(&id);
        Ok(())
    }
}

/// Operator-held 256-bit key. It is injected at startup and zeroized on drop;
/// no key derivation or plaintext fallback is performed here.
pub struct OperatorKey(Zeroizing<[u8; 32]>);

impl OperatorKey {
    pub fn new(key: [u8; 32]) -> Self {
        Self(Zeroizing::new(key))
    }
}

/// AES-256-GCM secret provider backed by an injected durable record store.
/// Scope fields are authenticated as associated data, along with the handle ID.
pub struct EncryptedScopedSecretProvider {
    records: Arc<dyn SealedSecretRecordStore>,
    key: Arc<OperatorKey>,
}

impl EncryptedScopedSecretProvider {
    pub fn new(
        records: Arc<dyn SealedSecretRecordStore>,
        key: Option<OperatorKey>,
    ) -> Result<Self, VaultError> {
        Ok(Self {
            records,
            key: Arc::new(key.ok_or(VaultError::OperatorKeyUnavailable)?),
        })
    }

    /// Atomically re-seal one record with `new_key`, verify it through a fresh
    /// provider, and return that provider. Keep the old key until the caller
    /// has reopened and verified every record it owns.
    pub fn rotate_record(
        &self,
        id: Uuid,
        scope: &SecretScope,
        new_key: OperatorKey,
    ) -> Result<Self, VaultError> {
        let original = self.records.get(id)?;
        let value = self.open(id, scope, &original)?;
        let rotated = Self {
            records: Arc::clone(&self.records),
            key: Arc::new(new_key),
        };
        let sealed = rotated.seal(id, scope, value.expose())?;
        self.records
            .compare_and_put(id, &original, sealed.clone())?;
        let verified_record = self.records.get(id)?;
        if verified_record != sealed {
            return Err(VaultError::IntegrityCheckFailed);
        }
        let verified_value = rotated.open(id, scope, &verified_record)?;
        if verified_value.expose() != value.expose() {
            return Err(VaultError::IntegrityCheckFailed);
        }
        Ok(rotated)
    }

    fn seal(&self, id: Uuid, scope: &SecretScope, value: &str) -> Result<Vec<u8>, VaultError> {
        scope.validate()?;
        let key = aead_key(&self.key)?;
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| VaultError::RandomUnavailable)?;
        let mut ciphertext = value.as_bytes().to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(scope_aad(id, scope)),
            &mut ciphertext,
        )
        .map_err(|_| VaultError::IntegrityCheckFailed)?;
        let mut record = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
        record.push(RECORD_VERSION);
        record.extend_from_slice(&nonce);
        record.extend_from_slice(&ciphertext);
        Ok(record)
    }

    fn open(&self, id: Uuid, scope: &SecretScope, record: &[u8]) -> Result<Secret, VaultError> {
        scope.validate()?;
        if record.len() < RECORD_HEADER_LEN + TAG_LEN || record[0] != RECORD_VERSION {
            return Err(VaultError::IntegrityCheckFailed);
        }
        let nonce: [u8; NONCE_LEN] = record[1..RECORD_HEADER_LEN]
            .try_into()
            .map_err(|_| VaultError::IntegrityCheckFailed)?;
        let key = aead_key(&self.key)?;
        let mut ciphertext = Zeroizing::new(record[RECORD_HEADER_LEN..].to_vec());
        let plaintext = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(scope_aad(id, scope)),
                &mut ciphertext,
            )
            .map_err(|_| VaultError::IntegrityCheckFailed)?;
        let value =
            String::from_utf8(plaintext.to_vec()).map_err(|_| VaultError::IntegrityCheckFailed)?;
        Ok(Secret::new(value))
    }
}

const RECORD_VERSION: u8 = 1;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const RECORD_HEADER_LEN: usize = 1 + NONCE_LEN;

fn aead_key(key: &OperatorKey) -> Result<LessSafeKey, VaultError> {
    UnboundKey::new(&AES_256_GCM, key.0.as_ref())
        .map(LessSafeKey::new)
        .map_err(|_| VaultError::OperatorKeyUnavailable)
}

fn scope_aad(id: Uuid, scope: &SecretScope) -> Vec<u8> {
    let mut aad = b"agentkit-scoped-secret-v1\0".to_vec();
    aad.extend_from_slice(id.as_bytes());
    for field in [
        scope.owner.as_str(),
        scope.origin.as_str(),
        scope.tool.as_str(),
        scope.method.as_str(),
        scope.path.as_str(),
    ] {
        aad.extend_from_slice(&(field.len() as u64).to_be_bytes());
        aad.extend_from_slice(field.as_bytes());
    }
    aad
}

impl ScopedSecretProvider for EncryptedScopedSecretProvider {
    fn write(&self, id: Uuid, scope: &SecretScope, secret: Secret) -> Result<(), VaultError> {
        self.records.put(id, self.seal(id, scope, secret.expose())?)
    }

    fn read(&self, id: Uuid, scope: &SecretScope) -> Result<Secret, VaultError> {
        let record = self.records.get(id)?;
        self.open(id, scope, &record)
    }

    fn delete(&self, id: Uuid) -> Result<(), VaultError> {
        self.records.delete(id)
    }

    fn delete_if_matches(
        &self,
        id: Uuid,
        scope: &SecretScope,
        value: &str,
    ) -> Result<(), VaultError> {
        let record = self.records.get(id)?;
        let opened = self.open(id, scope, &record)?;
        if opened.expose() != value {
            return Err(VaultError::RecordStorageFailed);
        }
        self.records.compare_and_delete(id, &record)
    }
}

/// A tool supplied request description. Authentication headers are always
/// discarded by the broker before credential insertion.
pub struct SyntheticToolRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyntheticDispatchOutcome {
    Sent { status: u16 },
    RedirectRefused,
}

/// Deliberately bodyless result: response text cannot echo a credential into
/// tool output, logs, or transcripts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticDispatchResult {
    pub outcome: SyntheticDispatchOutcome,
    pub request_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticDispatchRecord {
    pub request_id: Uuid,
    pub method: String,
    pub origin: String,
    pub path: String,
    pub header_names: Vec<String>,
    pub authorization_attached: bool,
}

/// Fake transport used to exercise the broker boundary without network access.
/// It retains only request metadata and can simulate redirect status codes.
pub struct SyntheticBrokerTransport {
    response_status: u16,
    records: Mutex<Vec<SyntheticDispatchRecord>>,
}

impl SyntheticBrokerTransport {
    pub fn new(response_status: u16) -> Self {
        Self {
            response_status,
            records: Mutex::new(Vec::new()),
        }
    }
    pub fn records(&self) -> Result<Vec<SyntheticDispatchRecord>, VaultError> {
        Ok(self
            .records
            .lock()
            .map_err(|_| VaultError::TransportUnavailable)?
            .clone())
    }
    fn send(
        &self,
        record: SyntheticDispatchRecord,
        authorization: &str,
    ) -> Result<SyntheticDispatchOutcome, VaultError> {
        if !authorization.starts_with("Bearer ") {
            return Err(VaultError::TransportUnavailable);
        }
        self.records
            .lock()
            .map_err(|_| VaultError::TransportUnavailable)?
            .push(record);
        if (300..400).contains(&self.response_status) {
            Ok(SyntheticDispatchOutcome::RedirectRefused)
        } else {
            Ok(SyntheticDispatchOutcome::Sent {
                status: self.response_status,
            })
        }
    }
}

/// Fake, volatile provider for conformance and recovery tests.
#[derive(Default)]
pub struct MemoryScopedSecretProvider {
    values: Mutex<BTreeMap<Uuid, (SecretScope, Secret)>>,
}
impl ScopedSecretProvider for MemoryScopedSecretProvider {
    fn write(&self, id: Uuid, scope: &SecretScope, secret: Secret) -> Result<(), VaultError> {
        let mut entries = self
            .values
            .lock()
            .map_err(|_| VaultError::ProviderUnavailable)?;
        let std::collections::btree_map::Entry::Vacant(slot) = entries.entry(id) else {
            return Err(VaultError::RecordStorageFailed);
        };
        slot.insert((scope.clone(), secret));
        Ok(())
    }
    fn read(&self, id: Uuid, scope: &SecretScope) -> Result<Secret, VaultError> {
        self.values
            .lock()
            .map_err(|_| VaultError::ProviderUnavailable)?
            .get(&id)
            .filter(|(stored_scope, _)| stored_scope == scope)
            .map(|(_, secret)| Secret::new(secret.expose()))
            .ok_or(VaultError::RecordMissing)
    }
    fn delete(&self, id: Uuid) -> Result<(), VaultError> {
        self.values
            .lock()
            .map_err(|_| VaultError::ProviderUnavailable)?
            .remove(&id);
        Ok(())
    }
    fn delete_if_matches(
        &self,
        id: Uuid,
        scope: &SecretScope,
        value: &str,
    ) -> Result<(), VaultError> {
        let mut values = self
            .values
            .lock()
            .map_err(|_| VaultError::ProviderUnavailable)?;
        match values.get(&id) {
            Some((stored_scope, secret)) if stored_scope == scope && secret.expose() == value => {
                values.remove(&id);
                Ok(())
            }
            _ => Err(VaultError::ProviderUnavailable),
        }
    }
}

struct BrokerState {
    handles: BTreeMap<Uuid, SecretScope>,
    grants: BTreeMap<Uuid, UseGrant>,
    revoked: BTreeMap<Uuid, bool>,
    audit: Vec<SecretAuditEvent>,
}
/// Revocation is checked at the actual resolution call, so it blocks the next use.
pub struct SecretGrantBroker {
    provider: Arc<dyn ScopedSecretProvider>,
    state: Mutex<BrokerState>,
}
impl SecretGrantBroker {
    pub fn new(provider: Arc<dyn ScopedSecretProvider>) -> Self {
        Self {
            provider,
            state: Mutex::new(BrokerState {
                handles: BTreeMap::new(),
                grants: BTreeMap::new(),
                revoked: BTreeMap::new(),
                audit: Vec::new(),
            }),
        }
    }
    pub fn insert(
        &self,
        scope: SecretScope,
        secret: Secret,
    ) -> Result<ScopedSecretHandle, VaultError> {
        let handle = ScopedSecretHandle {
            id: Uuid::new_v4(),
            scope: scope.clone(),
        };
        self.provider.write(handle.id, &scope, secret)?;
        self.state
            .lock()
            .map_err(|_| VaultError::ProviderUnavailable)?
            .handles
            .insert(handle.id, scope);
        Ok(handle)
    }
    pub fn grant(
        &self,
        handle: &ScopedSecretHandle,
        scope: &SecretScope,
        expires_at: u64,
    ) -> Result<UseGrant, VaultError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| VaultError::ProviderUnavailable)?;
        if state.handles.get(&handle.id) != Some(scope) || handle.scope != *scope {
            return Err(VaultError::GrantDenied);
        }
        let grant = UseGrant {
            id: Uuid::new_v4(),
            handle_id: handle.id,
            scope: scope.clone(),
            expires_at,
        };
        state.grants.insert(grant.id, grant.clone());
        state.revoked.insert(grant.id, false);
        state.audit.push(event(handle, AuditOutcome::Granted));
        Ok(grant)
    }
    pub fn revoke(&self, grant: &UseGrant) -> Result<(), VaultError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| VaultError::ProviderUnavailable)?;
        if !state.grants.contains_key(&grant.id) {
            return Err(VaultError::GrantDenied);
        }
        state.revoked.insert(grant.id, true);
        if let Some(scope) = state.handles.get(&grant.handle_id).cloned() {
            state
                .audit
                .push(event_for(grant.handle_id, &scope, AuditOutcome::Revoked));
        }
        Ok(())
    }
    pub fn resolve(
        &self,
        handle: &ScopedSecretHandle,
        grant: &UseGrant,
        requested: &SecretScope,
        now: u64,
    ) -> Result<Secret, VaultError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| VaultError::ProviderUnavailable)?;
        let allowed = state.handles.get(&handle.id) == Some(requested)
            && handle.scope == *requested
            && grant.handle_id == handle.id
            && grant.scope == *requested
            && state.grants.get(&grant.id) == Some(grant)
            && !state.revoked.get(&grant.id).copied().unwrap_or(true)
            && now < grant.expires_at;
        if !allowed {
            state.audit.push(event(handle, AuditOutcome::Denied));
            return Err(VaultError::GrantDenied);
        }
        drop(state);
        self.provider.read(handle.id, requested)
    }

    /// Simulates API-key insertion at the host broker. It accepts only the
    /// exact HTTPS origin/path and method in the grant, strips caller-supplied
    /// authentication headers, then rechecks the grant immediately before the
    /// fake transport dispatch. No response body or secret value is returned.
    pub fn dispatch_synthetic(
        &self,
        handle: &ScopedSecretHandle,
        grant: &UseGrant,
        approved: &SecretScope,
        now: u64,
        request: SyntheticToolRequest,
        transport: &SyntheticBrokerTransport,
    ) -> Result<SyntheticDispatchResult, VaultError> {
        if approved.origin != canonical_https_origin(&approved.origin)?
            || request.method != approved.method
        {
            return Err(VaultError::RequestDenied);
        }
        let url = url::Url::parse(&request.url).map_err(|_| VaultError::RequestDenied)?;
        if url.scheme() != "https"
            || url.origin().ascii_serialization() != approved.origin
            || url.path() != approved.path
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(VaultError::RequestDenied);
        }

        // Drop all caller-controlled auth and credential-like fields. The
        // credential itself is consumed here and never inserted into a record.
        let mut names = Vec::new();
        for name in request.headers.keys() {
            let lower = name.to_ascii_lowercase();
            if !valid_header_name(name) {
                return Err(VaultError::RequestDenied);
            }
            if is_sensitive_header(&lower) {
                continue;
            }
            names.push(lower);
        }
        names.push("authorization".to_owned());
        names.sort();
        names.dedup();

        // This is the use-time fence; revoked/expired/wrong-scope grants do
        // not reach even the synthetic transport.
        let secret = self.resolve(handle, grant, approved, now)?;
        let bearer_header = format!("Bearer {}", secret.expose());
        let request_id = Uuid::new_v4();
        let record = SyntheticDispatchRecord {
            request_id,
            method: request.method,
            origin: approved.origin.clone(),
            path: approved.path.clone(),
            header_names: names,
            authorization_attached: true,
        };
        let outcome = transport.send(record, &bearer_header)?;
        Ok(SyntheticDispatchResult {
            outcome,
            request_id,
        })
    }
    pub fn audit(&self) -> Result<Vec<SecretAuditEvent>, VaultError> {
        Ok(self
            .state
            .lock()
            .map_err(|_| VaultError::ProviderUnavailable)?
            .audit
            .clone())
    }
}

fn canonical_https_origin(origin: &str) -> Result<String, VaultError> {
    let url = url::Url::parse(origin).map_err(|_| VaultError::RequestDenied)?;
    if url.scheme() != "https"
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(VaultError::RequestDenied);
    }
    let canonical = url.origin().ascii_serialization();
    if canonical != origin {
        return Err(VaultError::RequestDenied);
    }
    Ok(canonical)
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name,
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
    ) || [
        "auth",
        "token",
        "secret",
        "password",
        "api-key",
        "apikey",
        "credential",
    ]
    .iter()
    .any(|marker| name.contains(marker))
}
fn event(handle: &ScopedSecretHandle, outcome: AuditOutcome) -> SecretAuditEvent {
    event_for(handle.id, &handle.scope, outcome)
}
fn event_for(id: Uuid, scope: &SecretScope, outcome: AuditOutcome) -> SecretAuditEvent {
    SecretAuditEvent {
        handle_id: id,
        owner: scope.owner.clone(),
        tool: scope.tool.clone(),
        origin: scope.origin.clone(),
        method: scope.method.clone(),
        path: scope.path.clone(),
        outcome,
    }
}

/// Copy, verify, then remove the legacy value. If removal fails, retry is safe:
/// the destination is overwritten with the same source value before deletion.
pub fn migrate_secret(
    source: &dyn ScopedSecretProvider,
    source_id: Uuid,
    destination: &dyn ScopedSecretProvider,
    destination_id: Uuid,
    scope: &SecretScope,
) -> Result<(), VaultError> {
    if source_id == destination_id {
        return Err(VaultError::MigrationFailed);
    }
    let value = source
        .read(source_id, scope)
        .map_err(|_| VaultError::MigrationFailed)?;
    match destination.read(destination_id, scope) {
        Ok(existing) if existing.expose() == value.expose() => {}
        Err(VaultError::RecordMissing) => destination
            .write(destination_id, scope, Secret::new(value.expose()))
            .map_err(|_| VaultError::MigrationFailed)?,
        _ => return Err(VaultError::MigrationFailed),
    }
    let copied = destination
        .read(destination_id, scope)
        .map_err(|_| VaultError::MigrationFailed)?;
    if copied.expose() != value.expose() {
        return Err(VaultError::MigrationFailed);
    }
    source
        .delete_if_matches(source_id, scope, value.expose())
        .map_err(|_| VaultError::MigrationFailed)
}

#[cfg(test)]
mod tests;
