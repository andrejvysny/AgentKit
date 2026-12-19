//! Sessions and commands.

use std::sync::Arc;

use agentkit_hosts::{
    CommandState, Containment, CoordinationClaim, HostError, HostIdentityPin, Sha256,
};

use super::{HostHarness, commands, op_id};
use crate::conformance::case_support::port;

pub(super) async fn describe_claims_no_containment(h: Arc<HostHarness>) {
    let descriptor = h.transport.describe();
    assert_eq!(descriptor.containment, Containment::None);
    assert_eq!(descriptor.coordination, CoordinationClaim::Cooperative);
    assert_eq!(h.transport.describe(), descriptor, "describe is stable");
}

pub(super) async fn probe_presents_the_host_key(h: Arc<HostHarness>) {
    let presented = port(h.transport.probe(&h.target).await);
    assert_eq!(presented.key, h.pin);
}

pub(super) async fn connect_refuses_another_pin(h: Arc<HostHarness>) {
    let other = HostIdentityPin {
        algorithm: h.pin.algorithm,
        fingerprint: Sha256::of(b"some other host"),
    };
    match h
        .transport
        .connect(&h.target, &other, h.credential.clone())
        .await
    {
        Err(HostError::IdentityChanged {
            host_id,
            expected,
            presented,
        }) => {
            assert_eq!(host_id, h.target.host_id);
            assert_eq!(expected, other);
            assert_eq!(presented, h.pin);
        }
        answer => panic!("expected IdentityChanged, got {answer:?}"),
    }
}

pub(super) async fn connect_refuses_a_wrong_credential(h: Arc<HostHarness>) {
    let answer = h
        .transport
        .connect(&h.target, &h.pin, h.wrong_credential.clone())
        .await;
    assert!(
        matches!(answer, Err(HostError::AuthFailed { .. })),
        "{answer:?}"
    );
}

pub(super) async fn closed_session_is_not_connected(h: Arc<HostHarness>) {
    let session = h.session().await;
    h.transport.disconnect(&session).await;
    h.transport.disconnect(&session).await;
    let answer = h
        .transport
        .dispatch(&session, &h.command("a", commands::HELLO))
        .await;
    assert!(
        matches!(answer, Err(HostError::NotConnected { .. })),
        "{answer:?}"
    );
}

pub(super) async fn exit_code_and_output_are_observed(h: Arc<HostHarness>) {
    let session = h.session().await;
    let (state, output) = h
        .run_to_end(&session, &h.command("hello", commands::HELLO))
        .await;
    assert_eq!(state, CommandState::Exited(0));
    assert_eq!(output, b"hello\n");
    let (state, output) = h
        .run_to_end(&session, &h.command("exit", commands::EXIT_3))
        .await;
    assert_eq!(state, CommandState::Exited(3));
    assert!(output.is_empty());
}

pub(super) async fn command_starts_in_the_root(h: Arc<HostHarness>) {
    let session = h.session().await;
    let (state, output) = h
        .run_to_end(&session, &h.command("pwd", commands::PWD))
        .await;
    assert_eq!(state, CommandState::Exited(0));
    assert_eq!(output, format!("{}\n", h.root).into_bytes());
}

pub(super) async fn replayed_dispatch_runs_once(h: Arc<HostHarness>) {
    let session = h.session().await;
    let request = h.command("append", commands::APPEND);
    let first = port(h.transport.dispatch(&session, &request).await);
    assert!(!first.replayed);
    h.wait(&session, &request.operation_id).await;
    let again = port(h.transport.dispatch(&session, &request).await);
    assert!(again.replayed);
    assert_eq!(again.state, CommandState::Exited(0));
    let chunk = port(
        h.transport
            .read_file(
                &session,
                &agentkit_hosts::ReadFile {
                    root: h.root.clone(),
                    path: super::rel("appended.txt"),
                    offset: 0,
                    limit_bytes: 1024,
                },
            )
            .await,
    );
    assert_eq!(chunk.bytes, b"x", "the effect landed once");
}

pub(super) async fn dispatch_with_another_digest_conflicts(h: Arc<HostHarness>) {
    let session = h.session().await;
    let request = h.command("same", commands::HELLO);
    h.run_to_end(&session, &request).await;
    let mut other = request.clone();
    other.args_digest = Sha256::of(b"other arguments");
    assert_eq!(
        h.transport.dispatch(&session, &other).await,
        Err(HostError::OperationConflict(request.operation_id.clone()))
    );
}

pub(super) async fn unknown_operation_is_unknown(h: Arc<HostHarness>) {
    let session = h.session().await;
    let observation = port(
        h.transport
            .observe(&session, &op_id("never"), 0, 1024)
            .await,
    );
    assert_eq!(observation.state, CommandState::Unknown);
    assert!(observation.output.is_empty());
    port(h.transport.cancel(&session, &op_id("never")).await);
}

pub(super) async fn later_session_observes_an_earlier_command(h: Arc<HostHarness>) {
    let first = h.session().await;
    let request = h.command("hello", commands::HELLO);
    port(h.transport.dispatch(&first, &request).await);
    h.transport.disconnect(&first).await;
    let second = h.session().await;
    let (state, output) = h.wait(&second, &request.operation_id).await;
    assert_eq!(state, CommandState::Exited(0));
    assert_eq!(output, b"hello\n");
}

pub(super) async fn cancel_ends_a_running_command(h: Arc<HostHarness>) {
    let session = h.session().await;
    let request = h.command("sleep", commands::SLEEP);
    port(h.transport.dispatch(&session, &request).await);
    let observation = port(
        h.transport
            .observe(&session, &request.operation_id, 0, 1024)
            .await,
    );
    assert_eq!(
        observation.state,
        CommandState::Running,
        "observe never waits"
    );
    port(h.transport.cancel(&session, &request.operation_id).await);
    let (state, _) = h.wait(&session, &request.operation_id).await;
    assert_eq!(state, CommandState::Cancelled);
    port(h.transport.cancel(&session, &request.operation_id).await);
}

pub(super) async fn timeout_kills_the_command(h: Arc<HostHarness>) {
    let session = h.session().await;
    let mut request = h.command("sleep", commands::SLEEP);
    request.timeout_ms = 1_000;
    port(h.transport.dispatch(&session, &request).await);
    h.driver.elapse(1_500).await;
    let (state, _) = h.wait(&session, &request.operation_id).await;
    assert_eq!(state, CommandState::TimedOut);
}

pub(super) async fn output_is_bounded_per_observe(h: Arc<HostHarness>) {
    let session = h.session().await;
    let request = h.command("big", commands::BIG);
    port(h.transport.dispatch(&session, &request).await);
    let (state, output) = h.wait(&session, &request.operation_id).await;
    assert_eq!(state, CommandState::Exited(0));
    assert_eq!(output.len(), commands::BIG_BYTES);
    let small = port(
        h.transport
            .observe(&session, &request.operation_id, 10, 100)
            .await,
    );
    assert_eq!(small.output.len(), 100);
    assert_eq!(small.next_seq, 110);
    assert!(!small.eof);
}
