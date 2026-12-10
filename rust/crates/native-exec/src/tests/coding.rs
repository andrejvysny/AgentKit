//! `Coding` profile at the executor (ADR 0043, AGENTKIT-199): every Coding
//! attempt runs behind a broker that serves the permission prompt tool.

use super::*;

fn coding_target() -> NativeExecutionTarget {
    let mut target = native_target(NativeProfile::Coding, false);
    target.coding = Some(agentkit_native::CodingPolicy {
        workspace: "/tmp/workspace".into(),
        permission_mode: agentkit_native::CodingPermissionMode::FullAuto,
        tools: vec!["Read".into(), "Edit".into(), "Bash".into()],
        deny: vec![],
        sandbox: None,
    });
    target
}

/// A Coding broker stanza with no governed tools: the broker exists for
/// the permission host alone.
fn prompt_only_spec() -> BrokerSpec {
    BrokerSpec {
        tools: vec![],
        ..broker_spec()
    }
}

async fn run_coding(
    h: &Harness,
    broker: Option<&BrokerSpec>,
    executor: NativeAgentExecutor<SqliteStore>,
) -> HostResult<()> {
    h.submit("c1", &payload(&coding_target(), &fresh_input(), broker))
        .await;
    let claimed = h.claim("c1").await;
    executor
        .execute(h.context(&claimed, CancellationToken::new(), CancellationToken::new()))
        .await
}

fn script_coding_turn(h: &Harness) {
    h.shared.queue(&[
        r#"{"e":"init","s":"vendor-c","mcp":{"onemind":"connected"}}"#,
        r#"{"e":"tool","n":"Read","id":"tu-1","ph":"req"}"#,
        r#"{"e":"tool","n":"Read","id":"tu-1","ph":"res"}"#,
        r#"{"e":"tool","n":"Bash","id":"tu-2","ph":"req"}"#,
        r#"{"e":"tool","n":"Bash","id":"tu-2","ph":"res"}"#,
    ]);
    h.shared
        .set_outcome(Shared::completed("vendor-c", "edited"));
}

#[tokio::test]
async fn coding_runs_behind_a_broker_with_the_permission_host() {
    let h = harness();
    script_coding_turn(&h);
    run_coding(&h, Some(&prompt_only_spec()), h.executor())
        .await
        .expect("a Coding turn with built-in tool use completes");
    assert_eq!(*h.factory.prompts.lock().unwrap(), [true]);
    let contexts = h.factory.contexts.lock().unwrap().clone();
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].3, 0, "an empty governed catalog is admitted");
    let seen = h.shared.seen_mcp.lock().unwrap().clone().unwrap().unwrap();
    assert_eq!(seen.server_name, "onemind");
    assert!(
        seen.permission_prompt_tool
            .as_deref()
            .is_some_and(|tool| tool.starts_with("mcp__onemind__")),
        "the plan gets the prompt tool: {seen:?}"
    );
    let types = h.event_types("c1").await;
    assert!(types.iter().any(|t| t == "native.completed"), "{types:?}");
}

#[tokio::test]
async fn chat_profiles_never_ask_for_the_permission_host() {
    let h = harness();
    h.shared
        .queue(&[r#"{"e":"init","s":"vendor-1","mcp":{"onemind":"connected"}}"#]);
    h.shared.set_outcome(Shared::completed("vendor-1", "ok"));
    h.submit(
        "t1",
        &payload(
            &native_target(NativeProfile::OwnedMcpChat, false),
            &fresh_input(),
            Some(&broker_spec()),
        ),
    )
    .await;
    let claimed = h.claim("t1").await;
    h.executor()
        .execute(h.context(&claimed, CancellationToken::new(), CancellationToken::new()))
        .await
        .expect("owned chat completes");
    assert_eq!(*h.factory.prompts.lock().unwrap(), [false]);
}

#[tokio::test]
async fn coding_without_a_broker_stanza_is_refused() {
    let h = harness();
    let (code, retryable) = Harness::failure(run_coding(&h, None, h.executor()).await.unwrap_err());
    assert_eq!(code.as_deref(), Some("broker_catalog_missing"));
    assert_eq!(retryable, Some(false));
    assert!(h.factory.contexts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn coding_without_a_factory_is_refused() {
    let h = harness();
    let mut executor = h.executor();
    executor.broker_factory = None;
    let (code, retryable) = Harness::failure(
        run_coding(&h, Some(&prompt_only_spec()), executor)
            .await
            .unwrap_err(),
    );
    assert_eq!(code.as_deref(), Some("broker_unavailable"));
    assert_eq!(retryable, Some(false));
}

#[tokio::test]
async fn a_broker_without_the_permission_host_is_refused_before_spawn() {
    let h = harness();
    h.factory
        .ignore_permission_prompt
        .store(true, Ordering::SeqCst);
    script_coding_turn(&h);
    // A governed catalog keeps the broker itself from refusing to start,
    // so the executor's own check is what fails the run.
    let (code, retryable) = Harness::failure(
        run_coding(&h, Some(&broker_spec()), h.executor())
            .await
            .unwrap_err(),
    );
    assert_eq!(code.as_deref(), Some("permission_host_unavailable"));
    assert_eq!(retryable, Some(false));
    assert!(
        h.shared.seen_mcp.lock().unwrap().is_none(),
        "no plan, no spawn"
    );
    let broker = h.factory.started.lock().unwrap()[0].clone();
    assert_eq!(broker.live_calls(), 0);
}

#[tokio::test]
async fn a_prompt_only_broker_without_the_host_never_starts() {
    let h = harness();
    h.factory
        .ignore_permission_prompt
        .store(true, Ordering::SeqCst);
    let err = run_coding(&h, Some(&prompt_only_spec()), h.executor())
        .await
        .unwrap_err();
    assert!(
        Harness::failure_message(&err).contains("catalog is empty"),
        "{err:?}"
    );
    assert!(h.shared.seen_mcp.lock().unwrap().is_none(), "no spawn");
}

#[tokio::test]
async fn a_coding_turn_that_ends_uncertain_is_never_blindly_replayed() {
    let h = harness();
    h.shared.queue(&[
        r#"{"e":"init","s":"vendor-c","mcp":{"onemind":"connected"}}"#,
        r#"{"e":"tool","n":"Edit","id":"tu-1","ph":"req"}"#,
    ]);
    let err = run_coding(&h, Some(&prompt_only_spec()), h.executor())
        .await
        .unwrap_err();
    let HostError::Failure(failure) = err else {
        panic!("expected an execution failure, got {err:?}");
    };
    // The runner parks an unknown outcome for a human recovery decision:
    // a run that may have edited the workspace is never replayed blindly.
    assert_eq!(failure.retry_safety, RetrySafety::UnknownOutcome);
}
