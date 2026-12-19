//! `HostService` over the fake transport and the in-memory journal: the
//! journal is written before anything is sent, a lost link leaves an
//! operation uncertain until evidence or the owner settles it, and a
//! refusal before sending settles it as not started (ADR 0058 §2, §4).

use std::sync::Arc;

use agentkit_hosts::{
    Effect, HostBinding, HostCredential, HostCredentialSource, HostError, HostId, HostIdentityPin,
    HostKeyAlgorithm, HostOperationRepository, HostService, HostTarget, NotStartedReason,
    OBSERVE_CHUNK_MAX_BYTES, OperationId, OperationOutcome, OperationPhase, RelPath, RemoteRoot,
    RunCommand, Sha256, WriteExpectation, WriteRequest,
};
use agentkit_testkit::{
    FakeHostConfig, FakeHostTransport, HostProgram, HostProgramEnd,
    InMemoryHostOperationRepository, ManualClock,
};
use async_trait::async_trait;

const HOST: &str = "build.example";
const HELLO: &str = "printf 'hello\\n'";
const SLEEP: &str = "sleep 600";

struct Keys;

#[async_trait]
impl HostCredentialSource for Keys {
    async fn credential(&self, _host: &HostId) -> Result<HostCredential, HostError> {
        Ok(HostCredential::ed25519(b"right key".to_vec()))
    }
}

struct Fixture {
    fake: Arc<FakeHostTransport>,
    journal: Arc<InMemoryHostOperationRepository>,
    clock: Arc<ManualClock>,
    service: HostService,
    binding: HostBinding,
}

fn pin(seed: &[u8]) -> HostIdentityPin {
    HostIdentityPin {
        algorithm: HostKeyAlgorithm::Ed25519,
        fingerprint: Sha256::of(seed),
    }
}

fn binding(host_id: &str, root: &str) -> HostBinding {
    HostBinding {
        target: HostTarget::new(HostId::parse(host_id).unwrap(), HOST, 22, "agent").unwrap(),
        pin: pin(b"host key"),
        root: RemoteRoot::parse(root).unwrap(),
    }
}

fn fixture() -> Fixture {
    let fake = Arc::new(FakeHostTransport::new());
    fake.add_host(FakeHostConfig {
        hostname: HOST.to_owned(),
        key: pin(b"host key"),
        username: "agent".to_owned(),
        authorized_key: b"right key".to_vec(),
    });
    fake.mkdir(HOST, "/srv/app/sub");
    fake.script(HOST, HELLO, HostProgram::exits(b"hello\n".to_vec(), 0));
    fake.script(
        HOST,
        SLEEP,
        HostProgram {
            end: HostProgramEnd::Hang,
            ..HostProgram::exits(Vec::new(), 0)
        },
    );
    let journal = Arc::new(InMemoryHostOperationRepository::new());
    let clock = ManualClock::new(1_000);
    let service = HostService::new(fake.clone(), journal.clone(), Arc::new(Keys), clock.clone());
    Fixture {
        fake,
        journal,
        clock,
        service,
        binding: binding("host-1", "/srv/app"),
    }
}

fn id(text: &str) -> OperationId {
    OperationId::parse(text).unwrap()
}

fn run(op: &str, command: &str, effect: Effect) -> RunCommand {
    RunCommand {
        operation_id: id(op),
        args_digest: Sha256::of(format!("{op}:{command}").as_bytes()),
        cwd: RelPath::root(),
        command: command.to_owned(),
        timeout_ms: None,
        effect,
    }
}

async fn row(f: &Fixture, op: &str) -> agentkit_hosts::HostOperation {
    f.journal
        .operation(&id(op))
        .await
        .unwrap()
        .expect("journal row")
}

#[tokio::test]
async fn a_finished_command_is_settled_and_its_output_observed() {
    let f = fixture();
    let dispatched = f
        .service
        .run(&f.binding, run("a", HELLO, Effect::Changing))
        .await
        .unwrap();
    assert!(!dispatched.replayed);
    assert_eq!(dispatched.operation.phase, OperationPhase::Finished);
    assert_eq!(
        dispatched.operation.outcome,
        Some(OperationOutcome::Exited(0))
    );
    let observed = f
        .service
        .observe(&f.binding, &id("a"), 0, OBSERVE_CHUNK_MAX_BYTES)
        .await
        .unwrap();
    assert_eq!(observed.output, b"hello\n");
    assert!(observed.eof);
}

#[tokio::test]
async fn a_replay_sends_nothing() {
    let f = fixture();
    f.service
        .run(&f.binding, run("a", HELLO, Effect::Changing))
        .await
        .unwrap();
    let again = f
        .service
        .run(&f.binding, run("a", HELLO, Effect::Changing))
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(f.fake.started_commands(), 1);
    let mut other = run("a", HELLO, Effect::Changing);
    other.args_digest = Sha256::of(b"other");
    assert_eq!(
        f.service.run(&f.binding, other).await,
        Err(HostError::OperationConflict(id("a")))
    );
}

#[tokio::test]
async fn a_link_lost_after_sending_is_uncertain_until_the_host_answers() {
    let f = fixture();
    f.fake.drop_link_after_next_dispatch();
    assert_eq!(
        f.service
            .run(&f.binding, run("long", SLEEP, Effect::Changing))
            .await,
        Err(HostError::Uncertain(id("long")))
    );
    assert_eq!(row(&f, "long").await.phase, OperationPhase::Uncertain);
    assert_eq!(
        f.service
            .run(&f.binding, run("next", HELLO, Effect::Changing))
            .await,
        Err(HostError::Busy { holder: id("long") }),
        "an uncertain change keeps its root"
    );
    f.clock.advance(5);
    let observed = f
        .service
        .observe(&f.binding, &id("long"), 0, 1024)
        .await
        .unwrap();
    assert_eq!(observed.state, agentkit_hosts::CommandState::Running);
    assert_eq!(row(&f, "long").await.phase, OperationPhase::Running);
    f.service.cancel(&f.binding, &id("long")).await.unwrap();
    f.service
        .observe(&f.binding, &id("long"), 0, 1024)
        .await
        .unwrap();
    let settled = row(&f, "long").await;
    assert_eq!(settled.outcome, Some(OperationOutcome::Cancelled));
    assert_eq!(settled.updated_at, 1_005);
    f.service
        .run(&f.binding, run("next", HELLO, Effect::Changing))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_link_lost_before_sending_stays_uncertain_until_abandoned() {
    let f = fixture();
    f.fake.drop_link_before_next_dispatch();
    assert_eq!(
        f.service
            .run(&f.binding, run("a", HELLO, Effect::Changing))
            .await,
        Err(HostError::Uncertain(id("a")))
    );
    let observed = f
        .service
        .observe(&f.binding, &id("a"), 0, 1024)
        .await
        .unwrap();
    assert_eq!(observed.state, agentkit_hosts::CommandState::Unknown);
    assert_eq!(
        row(&f, "a").await.phase,
        OperationPhase::Uncertain,
        "no evidence settles nothing"
    );
    assert_eq!(
        f.service
            .run(&f.binding, run("a", HELLO, Effect::Changing))
            .await,
        Err(HostError::Uncertain(id("a"))),
        "a replay of an uncertain operation is refused"
    );
    assert_eq!(
        f.fake.started_commands(),
        0,
        "an uncertain operation is never re-run"
    );
    let abandoned = f.service.abandon(&id("a")).await.unwrap();
    assert_eq!(abandoned.outcome, Some(OperationOutcome::Abandoned));
    f.service
        .run(&f.binding, run("b", HELLO, Effect::Changing))
        .await
        .unwrap();
}

#[tokio::test]
async fn an_unreachable_host_settles_the_operation_as_not_started() {
    let f = fixture();
    f.fake.set_reachable(HOST, false);
    let answer = f
        .service
        .run(&f.binding, run("a", HELLO, Effect::Changing))
        .await;
    assert!(
        matches!(answer, Err(HostError::Unreachable { .. })),
        "{answer:?}"
    );
    assert_eq!(
        row(&f, "a").await.outcome,
        Some(OperationOutcome::NotStarted(NotStartedReason::Unreachable))
    );
    assert_eq!(
        f.service.observe(&f.binding, &id("a"), 0, 1024).await,
        Err(HostError::NotStarted(id("a")))
    );
}

#[tokio::test]
async fn a_changed_host_key_sends_nothing() {
    let f = fixture();
    f.fake.rotate_host_key(HOST, pin(b"impostor"));
    let answer = f
        .service
        .run(&f.binding, run("a", HELLO, Effect::Changing))
        .await;
    assert!(
        matches!(answer, Err(HostError::IdentityChanged { .. })),
        "{answer:?}"
    );
    assert_eq!(
        row(&f, "a").await.outcome,
        Some(OperationOutcome::NotStarted(
            NotStartedReason::IdentityChanged
        ))
    );
    assert_eq!(f.fake.started_commands(), 0);
}

#[tokio::test]
async fn a_closed_session_is_reopened_once() {
    let f = fixture();
    f.service
        .run(&f.binding, run("a", HELLO, Effect::Changing))
        .await
        .unwrap();
    f.fake.close_sessions();
    f.service
        .run(&f.binding, run("b", HELLO, Effect::Changing))
        .await
        .unwrap();
    assert_eq!(f.fake.started_commands(), 2);
}

#[tokio::test]
async fn recovery_makes_open_operations_uncertain() {
    let f = fixture();
    f.service
        .run(&f.binding, run("long", SLEEP, Effect::Changing))
        .await
        .unwrap();
    assert_eq!(row(&f, "long").await.phase, OperationPhase::Running);
    let restarted = HostService::new(
        f.fake.clone(),
        f.journal.clone(),
        Arc::new(Keys),
        f.clock.clone(),
    );
    let moved = restarted.recover().await.unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(row(&f, "long").await.phase, OperationPhase::Uncertain);
    restarted
        .observe(&f.binding, &id("long"), 0, 1024)
        .await
        .unwrap();
    assert_eq!(
        row(&f, "long").await.phase,
        OperationPhase::Running,
        "the host's evidence settles it"
    );
}

#[tokio::test]
async fn read_only_commands_run_beside_a_change() {
    let f = fixture();
    f.service
        .run(&f.binding, run("long", SLEEP, Effect::Changing))
        .await
        .unwrap();
    f.service
        .run(&f.binding, run("look", HELLO, Effect::ReadOnly))
        .await
        .unwrap();
    let inner = binding("host-1", "/srv/app/sub");
    assert_eq!(
        f.service
            .run(&inner, run("inner", HELLO, Effect::Changing))
            .await,
        Err(HostError::Busy { holder: id("long") })
    );
    let other_host = binding("host-2", "/srv/app");
    f.service
        .run(&other_host, run("elsewhere", HELLO, Effect::Changing))
        .await
        .unwrap();
}

#[tokio::test]
async fn writes_are_journaled_and_a_failed_precondition_did_not_start() {
    let f = fixture();
    let write = |op: &str, expect: WriteExpectation| WriteRequest {
        operation_id: id(op),
        args_digest: Sha256::of(op.as_bytes()),
        path: RelPath::parse("note.txt").unwrap(),
        bytes: b"hello".to_vec(),
        expect,
    };
    let written = f
        .service
        .write(&f.binding, write("w1", WriteExpectation::Absent))
        .await
        .unwrap();
    assert_eq!(
        written.operation.outcome,
        Some(OperationOutcome::Written {
            size: 5,
            sha256: Sha256::of(b"hello"),
        })
    );
    assert_eq!(
        f.service
            .write(&f.binding, write("w2", WriteExpectation::Absent))
            .await,
        Err(HostError::WriteConflict(
            RelPath::parse("note.txt").unwrap()
        ))
    );
    assert_eq!(
        row(&f, "w2").await.outcome,
        Some(OperationOutcome::NotStarted(NotStartedReason::Refused))
    );
    let chunk = f
        .service
        .read_file(&f.binding, RelPath::parse("note.txt").unwrap(), 0, 100)
        .await
        .unwrap();
    assert_eq!(chunk.bytes, b"hello");
}

#[tokio::test]
async fn an_operation_of_another_host_is_not_found() {
    let f = fixture();
    f.service
        .run(&f.binding, run("a", HELLO, Effect::Changing))
        .await
        .unwrap();
    let other = binding("host-2", "/srv/app");
    assert_eq!(
        f.service.observe(&other, &id("a"), 0, 1024).await,
        Err(HostError::OperationNotFound(id("a")))
    );
    assert_eq!(
        f.service.cancel(&other, &id("a")).await,
        Err(HostError::OperationNotFound(id("a")))
    );
}

#[tokio::test]
async fn invalid_input_records_nothing() {
    let f = fixture();
    let answer = f
        .service
        .run(&f.binding, run("a", "   ", Effect::Changing))
        .await;
    assert!(
        matches!(answer, Err(HostError::InvalidInput(_))),
        "{answer:?}"
    );
    assert_eq!(f.journal.operation(&id("a")).await.unwrap(), None);
    assert!(matches!(
        f.service.observe(&f.binding, &id("a"), 0, 0).await,
        Err(HostError::LimitExceeded { .. })
    ));
}

#[tokio::test]
async fn the_descriptor_claims_no_containment() {
    let f = fixture();
    let descriptor = f.service.describe();
    assert_eq!(descriptor.containment, agentkit_hosts::Containment::None);
    assert_eq!(
        descriptor.coordination,
        agentkit_hosts::CoordinationClaim::Cooperative
    );
    f.service.test(&f.binding).await.unwrap();
    f.service.close_all().await;
}
