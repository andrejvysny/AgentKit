//! Regressions for the AK-R.1 review: session races and idle sessions,
//! stale journal updates, ownership by root, `abandon` and replay rules,
//! connect-phase failures, and calls dropped before they settle.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agentkit_hosts::{
    Effect, HostBinding, HostCredential, HostCredentialSource, HostError, HostId, HostIdentityPin,
    HostKeyAlgorithm, HostOperation, HostOperationRepository, HostService, HostTarget,
    InsertOutcome, NewOperation, NotStartedReason, OperationId, OperationKind, OperationOutcome,
    OperationPhase, OperationUpdate, RelPath, RemoteRoot, RepositoryError, RunCommand,
    SESSION_IDLE_MAX_MS, Sha256,
};
use agentkit_testkit::{
    FakeHostConfig, FakeHostTransport, HostProgram, HostProgramEnd,
    InMemoryHostOperationRepository, ManualClock,
};
use async_trait::async_trait;

const HOST: &str = "build.example";
const HELLO: &str = "printf 'hello\\n'";
const SLEEP: &str = "sleep 600";

/// How the test key store answers.
#[derive(Clone, Copy)]
enum Keys {
    /// At once.
    Ready,
    /// After yielding once, so concurrent first uses interleave.
    Yielding,
    /// Never: the connect phase hangs.
    Hanging,
    /// With a fault that is not in `nothing_sent()`.
    Broken,
}

#[async_trait]
impl HostCredentialSource for Keys {
    async fn credential(&self, host: &HostId) -> Result<HostCredential, HostError> {
        match self {
            Keys::Ready => {}
            Keys::Yielding => tokio::task::yield_now().await,
            Keys::Hanging => std::future::pending::<()>().await,
            Keys::Broken => {
                return Err(HostError::Disconnected {
                    host_id: host.clone(),
                    context: "key store connection reset".to_owned(),
                });
            }
        }
        Ok(HostCredential::ed25519(b"right key".to_vec()))
    }
}

fn pin() -> HostIdentityPin {
    HostIdentityPin {
        algorithm: HostKeyAlgorithm::Ed25519,
        fingerprint: Sha256::of(b"host key"),
    }
}

fn binding(root: &str) -> HostBinding {
    HostBinding {
        target: HostTarget::new(HostId::parse("host-1").unwrap(), HOST, 22, "agent").unwrap(),
        pin: pin(),
        root: RemoteRoot::parse(root).unwrap(),
    }
}

fn fake() -> Arc<FakeHostTransport> {
    let fake = Arc::new(FakeHostTransport::new());
    fake.add_host(FakeHostConfig {
        hostname: HOST.to_owned(),
        key: pin(),
        username: "agent".to_owned(),
        authorized_key: b"right key".to_vec(),
    });
    fake.mkdir(HOST, "/srv/app");
    fake.mkdir(HOST, "/srv/other");
    fake.script(HOST, HELLO, HostProgram::exits(b"hello\n".to_vec(), 0));
    fake.script(
        HOST,
        SLEEP,
        HostProgram {
            end: HostProgramEnd::Hang,
            ..HostProgram::exits(Vec::new(), 0)
        },
    );
    fake
}

struct Setup {
    fake: Arc<FakeHostTransport>,
    journal: Arc<dyn HostOperationRepository>,
    clock: Arc<ManualClock>,
    service: Arc<HostService>,
}

fn setup_with(keys: Keys, journal: Arc<dyn HostOperationRepository>) -> Setup {
    let fake = fake();
    let clock = ManualClock::new(1_000);
    let service = Arc::new(HostService::new(
        fake.clone(),
        journal.clone(),
        Arc::new(keys),
        clock.clone(),
    ));
    Setup {
        fake,
        journal,
        clock,
        service,
    }
}

fn setup(keys: Keys) -> Setup {
    setup_with(keys, Arc::new(InMemoryHostOperationRepository::new()))
}

fn id(text: &str) -> OperationId {
    OperationId::parse(text).unwrap()
}

fn run(op: &str, command: &str) -> RunCommand {
    RunCommand {
        operation_id: id(op),
        args_digest: Sha256::of(format!("{op}:{command}").as_bytes()),
        cwd: RelPath::root(),
        command: command.to_owned(),
        timeout_ms: None,
        effect: Effect::Changing,
    }
}

async fn row(s: &Setup, op: &str) -> HostOperation {
    s.journal.operation(&id(op)).await.unwrap().expect("row")
}

#[tokio::test]
async fn racing_first_uses_keep_the_session_already_stored() {
    let s = setup(Keys::Yielding);
    let b = binding("/srv/app");
    let other = binding("/srv/other");
    let (first, second) = tokio::join!(
        s.service.run(&b, run("a", HELLO)),
        s.service.run(&other, run("b", HELLO)),
    );
    first.unwrap();
    second.unwrap();
    assert_eq!(s.fake.connects(), 2, "both first uses connected");
    assert_eq!(
        s.fake.open_sessions(),
        [1],
        "the session stored first stays open; the racer closed its own"
    );
}

#[tokio::test]
async fn an_idle_session_is_reopened_before_use() {
    let s = setup(Keys::Ready);
    let b = binding("/srv/app");
    s.service.run(&b, run("a", HELLO)).await.unwrap();
    s.clock.advance(SESSION_IDLE_MAX_MS);
    s.service.run(&b, run("b", HELLO)).await.unwrap();
    assert_eq!(
        s.fake.connects(),
        1,
        "a session used within the limit is reused"
    );
    s.clock.advance(SESSION_IDLE_MAX_MS + 1);
    s.service.run(&b, run("c", HELLO)).await.unwrap();
    assert_eq!(s.fake.connects(), 2, "an idle session is replaced");
    assert_eq!(s.fake.open_sessions(), [2], "the idle session was closed");
}

/// A journal on which another caller settles a row between the service's
/// read and its update, as a concurrent observer would.
struct SettledMeanwhile {
    inner: InMemoryHostOperationRepository,
    armed: AtomicBool,
}

#[async_trait]
impl HostOperationRepository for SettledMeanwhile {
    async fn insert_operation(
        &self,
        new: &NewOperation,
        now: i64,
    ) -> Result<InsertOutcome, RepositoryError> {
        self.inner.insert_operation(new, now).await
    }

    async fn operation(&self, id: &OperationId) -> Result<Option<HostOperation>, RepositoryError> {
        self.inner.operation(id).await
    }

    async fn update_operation(
        &self,
        id: &OperationId,
        update: &OperationUpdate,
        now: i64,
    ) -> Result<HostOperation, RepositoryError> {
        if update.phase != OperationPhase::Finished && self.armed.swap(false, Ordering::SeqCst) {
            self.inner
                .update_operation(
                    id,
                    &OperationUpdate::finished(OperationOutcome::Exited(0)),
                    now,
                )
                .await?;
        }
        self.inner.update_operation(id, update, now).await
    }

    async fn open_operations(
        &self,
        host: Option<&HostId>,
    ) -> Result<Vec<HostOperation>, RepositoryError> {
        self.inner.open_operations(host).await
    }
}

#[tokio::test]
async fn a_stale_state_never_turns_a_settled_result_into_an_error() {
    let journal = Arc::new(SettledMeanwhile {
        inner: InMemoryHostOperationRepository::new(),
        armed: AtomicBool::new(true),
    });
    let s = setup_with(Keys::Ready, journal);
    let dispatched = s
        .service
        .run(&binding("/srv/app"), run("long", SLEEP))
        .await
        .expect("the dispatch succeeded; the late `Running` is dropped");
    assert_eq!(dispatched.operation.phase, OperationPhase::Finished);
    assert_eq!(
        dispatched.operation.outcome,
        Some(OperationOutcome::Exited(0))
    );
}

#[tokio::test]
async fn an_operation_of_another_root_is_not_found() {
    let s = setup(Keys::Ready);
    s.service
        .run(&binding("/srv/app"), run("long", SLEEP))
        .await
        .unwrap();
    let other = binding("/srv/other");
    assert_eq!(
        s.service.observe(&other, &id("long"), 0, 1024).await,
        Err(HostError::OperationNotFound(id("long")))
    );
    assert_eq!(
        s.service.cancel(&other, &id("long")).await,
        Err(HostError::OperationNotFound(id("long")))
    );
    assert_eq!(row(&s, "long").await.phase, OperationPhase::Running);
}

#[tokio::test]
async fn abandon_refuses_a_row_that_may_still_be_dispatching() {
    let s = setup(Keys::Ready);
    let new = NewOperation {
        id: id("in-flight"),
        host_id: HostId::parse("host-1").unwrap(),
        root: RemoteRoot::parse("/srv/app").unwrap(),
        kind: OperationKind::Command,
        effect: Effect::Changing,
        args_digest: Sha256::of(b"x"),
    };
    s.journal.insert_operation(&new, 1).await.unwrap();
    assert!(matches!(
        s.service.abandon(&id("in-flight")).await,
        Err(HostError::Repository(RepositoryError::InvalidTransition {
            from: OperationPhase::Dispatching,
            ..
        }))
    ));
    assert_eq!(
        row(&s, "in-flight").await.phase,
        OperationPhase::Dispatching
    );
    s.service.recover().await.unwrap();
    s.service.abandon(&id("in-flight")).await.unwrap();
}

#[tokio::test]
async fn a_replay_of_a_not_started_operation_is_refused() {
    let s = setup(Keys::Ready);
    let b = binding("/srv/app");
    s.fake.set_reachable(HOST, false);
    assert!(matches!(
        s.service.run(&b, run("a", HELLO)).await,
        Err(HostError::Unreachable { .. })
    ));
    s.fake.set_reachable(HOST, true);
    assert_eq!(
        s.service.run(&b, run("a", HELLO)).await,
        Err(HostError::NotStarted(id("a"))),
        "the replay reports that nothing ran instead of a successful dispatch"
    );
    assert_eq!(s.fake.started_commands(), 0);
    s.service.run(&b, run("a-retry", HELLO)).await.unwrap();
}

#[tokio::test]
async fn a_connect_phase_fault_settles_the_operation_as_not_started() {
    let s = setup(Keys::Broken);
    let b = binding("/srv/app");
    let answer = s.service.run(&b, run("a", HELLO)).await;
    assert!(
        matches!(answer, Err(HostError::Disconnected { .. })),
        "the key store's error is reported as is: {answer:?}"
    );
    assert_eq!(
        row(&s, "a").await.outcome,
        Some(OperationOutcome::NotStarted(NotStartedReason::Refused))
    );
    assert!(
        s.journal.open_operations(None).await.unwrap().is_empty(),
        "nothing holds the root"
    );
}

#[tokio::test]
async fn a_call_dropped_before_it_settles_leaves_the_row_uncertain() {
    let s = setup(Keys::Hanging);
    let b = binding("/srv/app");
    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        s.service.run(&b, run("a", HELLO)),
    )
    .await;
    assert!(dropped.is_err(), "the call hung in the connect phase");
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        row(&s, "a").await.phase,
        OperationPhase::Uncertain,
        "the drop guard settled the orphaned row"
    );
    assert_eq!(s.fake.started_commands(), 0);
}
