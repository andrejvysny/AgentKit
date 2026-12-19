//! Conformance suite for `agentkit_hosts::HostTransport` (ADR 0058). It
//! runs on the fake now ([`fake_harness`]) and on `agentkit-ssh` against a
//! real `sshd` in AK-R.3.
//!
//! A case sees the transport only through the port and a [`HostDriver`].
//! Commands are real POSIX shell text ([`commands`]); the fake maps the
//! same text to scripted programs. Setup goes through the port too (writes,
//! and commands for folders and links), so a real host runs the suite
//! unchanged. Each case needs a harness built fresh: an empty root folder
//! the account can write.

use std::future::Future;
use std::sync::Arc;

use agentkit_hosts::{
    CommandRequest, CommandState, HostCredential, HostId, HostIdentityPin, HostKeyAlgorithm,
    HostSession, HostTarget, HostTransport, OBSERVE_CHUNK_MAX_BYTES, Observation, OperationId,
    RelPath, RemoteRoot, Sha256, WriteExpectation, WriteFile,
};
use async_trait::async_trait;

use super::case_support::{Case, CaseFuture, port, run_cases};
use crate::host_transport::{
    FakeHostConfig, FakeHostTransport, HostEffect, HostProgram, HostProgramEnd,
};

mod command_cases;
mod file_cases;

/// What only a test harness can do to a host.
#[async_trait]
pub trait HostDriver: Send + Sync {
    /// Let `ms` milliseconds of host time pass. A real host sleeps; the
    /// fake advances its clock.
    async fn elapse(&self, ms: u64);
}

/// One transport under test, a host it reaches, and the driver.
pub struct HostHarness {
    /// The port under test.
    pub transport: Arc<dyn HostTransport>,
    /// Moves host time on.
    pub driver: Arc<dyn HostDriver>,
    /// The host and account.
    pub target: HostTarget,
    /// The key the host presents.
    pub pin: HostIdentityPin,
    /// A key the account accepts.
    pub credential: HostCredential,
    /// A key the account refuses.
    pub wrong_credential: HostCredential,
    /// An empty folder the account can write.
    pub root: RemoteRoot,
}

impl HostHarness {
    async fn session(&self) -> HostSession {
        port(
            self.transport
                .connect(&self.target, &self.pin, self.credential.clone())
                .await,
        )
    }

    fn command(&self, id: &str, command: &str) -> CommandRequest {
        CommandRequest {
            operation_id: op_id(id),
            args_digest: Sha256::of(format!("{id}:{command}").as_bytes()),
            root: self.root.clone(),
            cwd: RelPath::root(),
            command: command.to_owned(),
            timeout_ms: 30_000,
        }
    }

    /// Dispatch and observe until the command ends; the whole output.
    async fn run_to_end(
        &self,
        session: &HostSession,
        request: &CommandRequest,
    ) -> (CommandState, Vec<u8>) {
        port(self.transport.dispatch(session, request).await);
        self.wait(session, &request.operation_id).await
    }

    async fn wait(&self, session: &HostSession, id: &OperationId) -> (CommandState, Vec<u8>) {
        let mut output = Vec::new();
        let mut seq = 0;
        for _ in 0..600 {
            let observation: Observation = port(
                self.transport
                    .observe(session, id, seq, OBSERVE_CHUNK_MAX_BYTES)
                    .await,
            );
            assert!(observation.output.len() as u64 <= OBSERVE_CHUNK_MAX_BYTES);
            output.extend_from_slice(&observation.output);
            seq = observation.next_seq;
            if observation.state.is_terminal() && observation.eof {
                return (observation.state, output);
            }
            self.driver.elapse(50).await;
        }
        panic!("operation {id} did not end");
    }

    async fn write(
        &self,
        session: &HostSession,
        path: &str,
        bytes: &[u8],
        expect: WriteExpectation,
    ) {
        port(
            self.transport
                .write_file(session, &self.write_request(path, bytes, expect))
                .await,
        );
    }

    fn write_request(&self, path: &str, bytes: &[u8], expect: WriteExpectation) -> WriteFile {
        WriteFile {
            operation_id: op_id(&format!("write-{}", path.replace('/', "_"))),
            args_digest: Sha256::of(bytes),
            root: self.root.clone(),
            path: rel(path),
            bytes: bytes.to_vec(),
            expect,
        }
    }
}

fn op_id(id: &str) -> OperationId {
    OperationId::parse(id).expect("operation id")
}

fn rel(path: &str) -> RelPath {
    RelPath::parse(path).expect("relative path")
}

/// The shell text of every command the suite runs.
pub mod commands {
    /// Prints `hello` and exits 0.
    pub const HELLO: &str = "printf 'hello\\n'";
    /// Exits 3 with no output.
    pub const EXIT_3: &str = "exit 3";
    /// Prints the working folder.
    pub const PWD: &str = "pwd";
    /// Appends one `x` to `appended.txt` in the working folder.
    pub const APPEND: &str = "printf x >> appended.txt";
    /// Runs until killed.
    pub const SLEEP: &str = "sleep 600";
    /// Prints three million `a` bytes.
    pub const BIG: &str = "head -c 3000000 /dev/zero | tr '\\000' a";
    /// Creates `src/deep` and `docs` below the working folder.
    pub const MKDIRS: &str = "mkdir -p src/deep docs";
    /// Creates `escape`, a link to `/etc`, out of the root.
    pub const LINK_OUT: &str = "ln -s /etc escape";
    /// Creates `inside`, a link to `docs` in the root.
    pub const LINK_IN: &str = "ln -s docs inside";
    /// Size of [`BIG`]'s output.
    pub const BIG_BYTES: usize = 3_000_000;
}

struct FakeDriver(Arc<FakeHostTransport>);

#[async_trait]
impl HostDriver for FakeDriver {
    async fn elapse(&self, ms: u64) {
        self.0.elapse(ms);
    }
}

/// A fresh fake host with every suite command scripted.
pub fn fake_harness() -> HostHarness {
    let fake = Arc::new(FakeHostTransport::new());
    let pin = HostIdentityPin {
        algorithm: HostKeyAlgorithm::Ed25519,
        fingerprint: Sha256::of(b"fake host key"),
    };
    fake.add_host(FakeHostConfig {
        hostname: "build.example".to_owned(),
        key: pin.clone(),
        username: "agent".to_owned(),
        authorized_key: b"right key".to_vec(),
    });
    fake.mkdir("build.example", "/home/agent/work");
    let host = "build.example";
    fake.script(
        host,
        commands::HELLO,
        HostProgram::exits(b"hello\n".to_vec(), 0),
    );
    fake.script(host, commands::EXIT_3, HostProgram::exits(Vec::new(), 3));
    fake.script(
        host,
        commands::PWD,
        HostProgram {
            print_cwd: true,
            ..HostProgram::exits(Vec::new(), 0)
        },
    );
    let with_effects = |effects: Vec<HostEffect>| HostProgram {
        effects,
        ..HostProgram::exits(Vec::new(), 0)
    };
    fake.script(
        host,
        commands::APPEND,
        with_effects(vec![HostEffect::Append(
            "appended.txt".to_owned(),
            b"x".to_vec(),
        )]),
    );
    fake.script(
        host,
        commands::SLEEP,
        HostProgram {
            end: HostProgramEnd::Hang,
            ..HostProgram::exits(Vec::new(), 0)
        },
    );
    fake.script(
        host,
        commands::BIG,
        HostProgram::exits(vec![b'a'; commands::BIG_BYTES], 0),
    );
    fake.script(
        host,
        commands::MKDIRS,
        with_effects(vec![
            HostEffect::Mkdir("src/deep".to_owned()),
            HostEffect::Mkdir("docs".to_owned()),
        ]),
    );
    fake.script(
        host,
        commands::LINK_OUT,
        with_effects(vec![HostEffect::Symlink(
            "escape".to_owned(),
            "/etc".to_owned(),
        )]),
    );
    fake.script(
        host,
        commands::LINK_IN,
        with_effects(vec![HostEffect::Symlink(
            "inside".to_owned(),
            "docs".to_owned(),
        )]),
    );
    HostHarness {
        transport: fake.clone(),
        driver: Arc::new(FakeDriver(fake)),
        target: HostTarget::new(
            HostId::parse("host-1").expect("host id"),
            "build.example",
            22,
            "agent",
        )
        .expect("target"),
        pin,
        credential: HostCredential::ed25519(b"right key".to_vec()),
        wrong_credential: HostCredential::ed25519(b"wrong key".to_vec()),
        root: RemoteRoot::parse("/home/agent/work").expect("root"),
    }
}

macro_rules! host_cases {
    ($($name:ident),+ $(,)?) => {
        /// Names of every case, in run order.
        pub const CASES: &[&str] = &[$(stringify!($name)),+];

        fn cases() -> Vec<Case<HostHarness>> {
            vec![$((
                stringify!($name),
                (|harness| Box::pin($name(harness)))
                    as fn(Arc<HostHarness>) -> CaseFuture,
            )),+]
        }
    };
}

use command_cases::{
    cancel_ends_a_running_command, closed_session_is_not_connected, command_starts_in_the_root,
    connect_refuses_a_wrong_credential, connect_refuses_another_pin,
    describe_claims_no_containment, dispatch_with_another_digest_conflicts,
    exit_code_and_output_are_observed, later_session_observes_an_earlier_command,
    output_is_bounded_per_observe, probe_presents_the_host_key, replayed_dispatch_runs_once,
    timeout_kills_the_command, unknown_operation_is_unknown,
};
use file_cases::{
    find_matches_globs_below_a_folder, links_out_of_the_root_are_refused,
    links_within_the_root_are_followed, list_is_sorted_and_does_not_follow_links,
    missing_paths_are_not_found, read_is_bounded_and_reports_eof, search_finds_fixed_strings,
    write_preconditions_are_checked, write_then_read_round_trips,
};

host_cases!(
    describe_claims_no_containment,
    probe_presents_the_host_key,
    connect_refuses_another_pin,
    connect_refuses_a_wrong_credential,
    closed_session_is_not_connected,
    exit_code_and_output_are_observed,
    command_starts_in_the_root,
    replayed_dispatch_runs_once,
    dispatch_with_another_digest_conflicts,
    unknown_operation_is_unknown,
    later_session_observes_an_earlier_command,
    cancel_ends_a_running_command,
    timeout_kills_the_command,
    output_is_bounded_per_observe,
    write_then_read_round_trips,
    write_preconditions_are_checked,
    read_is_bounded_and_reports_eof,
    missing_paths_are_not_found,
    list_is_sorted_and_does_not_follow_links,
    links_out_of_the_root_are_refused,
    links_within_the_root_are_followed,
    find_matches_globs_below_a_folder,
    search_finds_fixed_strings,
);

/// Runs every case against a harness built fresh by `make`.
pub async fn run<F, Fut>(make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = HostHarness>,
{
    run_cases("host transport", cases(), make).await;
}
