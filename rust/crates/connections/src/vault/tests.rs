use super::*;
fn scope(owner: &str, origin: &str, path: &str) -> SecretScope {
    SecretScope::new(owner, origin, "http.fetch", "GET", path).unwrap()
}
#[test]
fn grants_are_exact_expiring_and_revocable_at_use() {
    let store = Arc::new(MemoryScopedSecretProvider::default());
    let broker = SecretGrantBroker::new(store);
    let s = scope("owner-a", "https://example.test", "/v1/data");
    let h = broker
        .insert(s.clone(), Secret::new("synthetic-canary-value"))
        .unwrap();
    let g = broker.grant(&h, &s, 50).unwrap();
    assert_eq!(
        broker.resolve(&h, &g, &s, 49).unwrap().expose(),
        "synthetic-canary-value"
    );
    assert!(matches!(
        broker.resolve(
            &h,
            &g,
            &scope("owner-b", "https://example.test", "/v1/data"),
            49
        ),
        Err(VaultError::GrantDenied)
    ));
    assert!(matches!(
        broker.resolve(
            &h,
            &g,
            &scope("owner-a", "https://other.test", "/v1/data"),
            49
        ),
        Err(VaultError::GrantDenied)
    ));
    assert!(matches!(
        broker.resolve(&h, &g, &s, 50),
        Err(VaultError::GrantDenied)
    ));
    broker.revoke(&g).unwrap();
    assert!(matches!(
        broker.resolve(&h, &g, &s, 49),
        Err(VaultError::GrantDenied)
    ));
    assert!(
        broker
            .audit()
            .unwrap()
            .iter()
            .all(|e| !format!("{e:?}").contains("synthetic-canary-value"))
    );
}

#[test]
fn synthetic_broker_strips_auth_rejects_scope_changes_and_never_follows_redirects() {
    let provider = Arc::new(MemoryScopedSecretProvider::default());
    let broker = SecretGrantBroker::new(provider);
    let approved = SecretScope::new(
        "owner",
        "https://api.example.test",
        "weather.lookup",
        "GET",
        "/v1/current",
    )
    .unwrap();
    let handle = broker
        .insert(
            approved.clone(),
            Secret::new("broker-canary-not-for-output"),
        )
        .unwrap();
    let grant = broker.grant(&handle, &approved, 100).unwrap();
    let request = || SyntheticToolRequest {
        method: "GET".into(),
        url: "https://api.example.test/v1/current".into(),
        headers: BTreeMap::from([
            ("Authorization".into(), "Bearer attacker-controlled".into()),
            ("X-Api-Key".into(), "untrusted-key".into()),
            ("Accept".into(), "application/json".into()),
        ]),
    };

    let transport = SyntheticBrokerTransport::new(302);
    let result = broker
        .dispatch_synthetic(&handle, &grant, &approved, 99, request(), &transport)
        .unwrap();
    assert_eq!(result.outcome, SyntheticDispatchOutcome::RedirectRefused);
    let records = transport.records().unwrap();
    assert_eq!(records.len(), 1);
    assert!(records[0].authorization_attached);
    assert_eq!(records[0].header_names, ["accept", "authorization"]);
    assert!(!format!("{result:?}{records:?}").contains("broker-canary-not-for-output"));

    let changed_path = SyntheticToolRequest {
        url: "https://api.example.test/v1/other".into(),
        ..request()
    };
    assert!(matches!(
        broker.dispatch_synthetic(&handle, &grant, &approved, 99, changed_path, &transport),
        Err(VaultError::RequestDenied)
    ));
    assert_eq!(transport.records().unwrap().len(), 1);

    broker.revoke(&grant).unwrap();
    assert!(matches!(
        broker.dispatch_synthetic(&handle, &grant, &approved, 99, request(), &transport),
        Err(VaultError::GrantDenied)
    ));
    assert_eq!(transport.records().unwrap().len(), 1);
}

#[test]
fn migration_is_resumable_and_leaves_source_on_copy_failure() {
    let legacy = MemoryScopedSecretProvider::default();
    let vault = MemoryScopedSecretProvider::default();
    let old = Uuid::new_v4();
    let new = Uuid::new_v4();
    let s = scope("owner", "https://example.test", "/secret");
    legacy
        .write(old, &s, Secret::new("migration-fixture-value"))
        .unwrap();
    assert_eq!(
        migrate_secret(&legacy, Uuid::new_v4(), &vault, new, &s),
        Err(VaultError::MigrationFailed)
    );
    assert_eq!(
        legacy.read(old, &s).unwrap().expose(),
        "migration-fixture-value"
    );
    migrate_secret(&legacy, old, &vault, new, &s).unwrap();
    assert!(legacy.read(old, &s).is_err());
    assert_eq!(
        vault.read(new, &s).unwrap().expose(),
        "migration-fixture-value"
    );
}

#[test]
fn migration_retries_safely_after_verified_copy_but_failed_source_delete() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct FailFirstDelete {
        inner: MemoryScopedSecretProvider,
        fail: AtomicBool,
    }
    impl ScopedSecretProvider for FailFirstDelete {
        fn write(&self, id: Uuid, scope: &SecretScope, secret: Secret) -> Result<(), VaultError> {
            self.inner.write(id, scope, secret)
        }
        fn read(&self, id: Uuid, scope: &SecretScope) -> Result<Secret, VaultError> {
            self.inner.read(id, scope)
        }
        fn delete(&self, id: Uuid) -> Result<(), VaultError> {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(VaultError::ProviderUnavailable);
            }
            self.inner.delete(id)
        }
        fn delete_if_matches(
            &self,
            id: Uuid,
            scope: &SecretScope,
            value: &str,
        ) -> Result<(), VaultError> {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(VaultError::ProviderUnavailable);
            }
            self.inner.delete_if_matches(id, scope, value)
        }
    }

    let legacy = FailFirstDelete {
        inner: MemoryScopedSecretProvider::default(),
        fail: AtomicBool::new(true),
    };
    let vault = MemoryScopedSecretProvider::default();
    let old = Uuid::new_v4();
    let new = Uuid::new_v4();
    let s = scope("owner", "https://example.test", "/secret");
    legacy
        .write(old, &s, Secret::new("migration-recovery-fixture"))
        .unwrap();

    assert_eq!(
        migrate_secret(&legacy, old, &vault, new, &s),
        Err(VaultError::MigrationFailed)
    );
    assert_eq!(
        legacy.read(old, &s).unwrap().expose(),
        "migration-recovery-fixture"
    );
    assert_eq!(
        vault.read(new, &s).unwrap().expose(),
        "migration-recovery-fixture"
    );

    migrate_secret(&legacy, old, &vault, new, &s).unwrap();
    assert!(legacy.read(old, &s).is_err());
    assert_eq!(
        vault.read(new, &s).unwrap().expose(),
        "migration-recovery-fixture"
    );
}

#[test]
fn encrypted_records_survive_provider_restart_and_bind_every_scope_field() {
    let records = Arc::new(MemorySealedSecretRecordStore::default());
    let id = Uuid::new_v4();
    let s = scope("owner", "https://example.test", "/secret");
    let provider =
        EncryptedScopedSecretProvider::new(records.clone(), Some(OperatorKey::new([0x5a; 32])))
            .unwrap();
    provider
        .write(id, &s, Secret::new("encrypted-fixture"))
        .unwrap();
    drop(provider);

    let reopened =
        EncryptedScopedSecretProvider::new(records.clone(), Some(OperatorKey::new([0x5a; 32])))
            .unwrap();
    assert_eq!(reopened.read(id, &s).unwrap().expose(), "encrypted-fixture");
    for altered in [
        scope("other-owner", "https://example.test", "/secret"),
        scope("owner", "https://other.test", "/secret"),
        SecretScope::new(
            "owner",
            "https://example.test",
            "other.tool",
            "GET",
            "/secret",
        )
        .unwrap(),
        SecretScope::new(
            "owner",
            "https://example.test",
            "http.fetch",
            "POST",
            "/secret",
        )
        .unwrap(),
        scope("owner", "https://example.test", "/other"),
    ] {
        assert!(matches!(
            reopened.read(id, &altered),
            Err(VaultError::IntegrityCheckFailed)
        ));
    }
    let wrong_key =
        EncryptedScopedSecretProvider::new(records, Some(OperatorKey::new([0xa5; 32]))).unwrap();
    assert!(matches!(
        wrong_key.read(id, &s),
        Err(VaultError::IntegrityCheckFailed)
    ));
}

#[test]
fn encrypted_records_fail_closed_and_rotation_is_verified_and_restartable() {
    let records = Arc::new(MemorySealedSecretRecordStore::default());
    assert!(matches!(
        EncryptedScopedSecretProvider::new(records.clone(), None),
        Err(VaultError::OperatorKeyUnavailable)
    ));
    let id = Uuid::new_v4();
    let s = scope("owner", "https://example.test", "/secret");
    let old =
        EncryptedScopedSecretProvider::new(records.clone(), Some(OperatorKey::new([0x11; 32])))
            .unwrap();
    old.write(id, &s, Secret::new("rotate-fixture")).unwrap();
    let rotated = old
        .rotate_record(id, &s, OperatorKey::new([0x22; 32]))
        .unwrap();
    assert_eq!(rotated.read(id, &s).unwrap().expose(), "rotate-fixture");
    assert!(matches!(
        old.read(id, &s),
        Err(VaultError::IntegrityCheckFailed)
    ));
    drop(rotated);
    let after_restart =
        EncryptedScopedSecretProvider::new(records.clone(), Some(OperatorKey::new([0x22; 32])))
            .unwrap();
    assert_eq!(
        after_restart.read(id, &s).unwrap().expose(),
        "rotate-fixture"
    );

    let before_tamper = records.get(id).unwrap();
    let mut tampered = before_tamper.clone();
    *tampered.last_mut().unwrap() ^= 1;
    records
        .compare_and_put(id, &before_tamper, tampered)
        .unwrap();
    assert!(matches!(
        after_restart.read(id, &s),
        Err(VaultError::IntegrityCheckFailed)
    ));
}

#[test]
fn migration_preserves_existing_destination_and_original_on_collision() {
    let source = MemoryScopedSecretProvider::default();
    let destination = MemoryScopedSecretProvider::default();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let owner = scope("owner", "https://example.test", "/secret");
    let other = scope("other", "https://example.test", "/secret");
    source.write(a, &owner, Secret::new("source")).unwrap();
    destination.write(b, &other, Secret::new("other")).unwrap();
    assert_eq!(
        migrate_secret(&source, a, &destination, b, &owner),
        Err(VaultError::MigrationFailed)
    );
    assert_eq!(source.read(a, &owner).unwrap().expose(), "source");
    assert_eq!(destination.read(b, &other).unwrap().expose(), "other");
}
