//! Sandbox-bound `Coding` at the executor (ADR 0050 section 1,
//! acceptance 4): no permission host, frozen broker limits reach the plan,
//! and the init frame's tool surface fails the attempt closed.

use super::*;

const BINDING: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// The CLI-visible name of [`broker_spec`]'s one tool.
const BROKER_TOOL: &str = "mcp__onemind__note_search";

fn bound_target() -> NativeExecutionTarget {
    let mut target = native_target(NativeProfile::Coding, false);
    target
        .capabilities
        .flags
        .insert("sandboxed-coding".into(), supported());
    target.coding = Some(agentkit_native::CodingPolicy {
        workspace: "/workspace/code/s1".into(),
        permission_mode: agentkit_native::CodingPermissionMode::Ask,
        tools: vec![],
        deny: vec![],
        sandbox: Some(agentkit_native::CodingSandbox {
            binding_identity: BINDING.into(),
        }),
    });
    target
}

/// The bound stanza freezes its own effect timeout (ADR 0050 section 2).
fn bound_spec() -> BrokerSpec {
    BrokerSpec {
        limits: Some(BrokerLimitsSpec {
            max_calls: 1_000,
            max_args_bytes: 6 * 1024 * 1024,
            max_result_bytes: 1024 * 1024,
            call_timeout_ms: 680_000,
        }),
        ..broker_spec()
    }
}

async fn run_bound(h: &Harness, task: &str, input: &TurnInput) -> HostResult<()> {
    h.submit(task, &payload(&bound_target(), input, Some(&bound_spec())))
        .await;
    let claimed = h.claim(task).await;
    h.executor()
        .execute(h.context(&claimed, CancellationToken::new(), CancellationToken::new()))
        .await
}

async fn assert_surface_failure(h: &Harness, task: &str, err: HostError) {
    let (code, retryable) = Harness::failure(err);
    assert_eq!(code.as_deref(), Some("native_tool_surface_mismatch"));
    assert_eq!(retryable, Some(false));
    let failed = h.event_data(task, "native.failed").await.unwrap();
    assert_eq!(failed["class"], "tool_surface_mismatch");
    let types = h.event_types(task).await;
    assert!(!types.iter().any(|t| t == "native.completed"), "{types:?}");
    let broker = h.factory.started.lock().unwrap().last().unwrap().clone();
    assert_eq!(broker.live_calls(), 0, "no tool ran");
    // The evidence is durable before the failure: the init event, with
    // whatever surface it reported, precedes `native.failed`.
    let events = h.store.events(task, None, 4096).await.unwrap();
    let init_at = events.iter().position(|e| {
        e.event["type"] == "native.event" && e.event["data"]["event"]["type"] == "init"
    });
    let failed_at = events
        .iter()
        .position(|e| e.event["type"] == "native.failed")
        .expect("failed event");
    if let Some(init_at) = init_at {
        assert!(init_at < failed_at, "evidence first");
    }
}

#[tokio::test]
async fn a_bound_turn_with_only_broker_tools_completes_without_a_permission_host() {
    let h = harness();
    h.shared.queue(&[&format!(
        r#"{{"e":"init","s":"vendor-b","mcp":{{"onemind":"connected"}},"tools":["{BROKER_TOOL}"]}}"#
    )]);
    h.shared.set_outcome(Shared::completed("vendor-b", "done"));
    run_bound(&h, "b1", &fresh_input())
        .await
        .expect("a bound turn whose surface is the broker's completes");
    assert_eq!(*h.factory.prompts.lock().unwrap(), [false]);
    let seen = h.shared.seen_mcp.lock().unwrap().clone().unwrap().unwrap();
    assert_eq!(seen.permission_prompt_tool, None);
    assert_eq!(seen.broker_tool_names, [BROKER_TOOL]);
    assert_eq!(
        *h.shared.seen_call_timeout.lock().unwrap(),
        Some(Some(680_000)),
        "the frozen limits reach the plan"
    );
    assert!(h.shared.interrupts.lock().unwrap().is_empty());
    // The surface evidence is durable.
    let events = h.store.events("b1", None, 4096).await.unwrap();
    let init = events
        .iter()
        .find(|e| e.event["type"] == "native.event" && e.event["data"]["event"]["type"] == "init")
        .expect("init evidence");
    assert_eq!(
        init.event["data"]["event"]["observedTools"],
        json!([BROKER_TOOL])
    );
}

#[tokio::test]
async fn an_init_listing_a_builtin_fails_closed_with_a_quarantine_interrupt() {
    let h = harness();
    h.shared.queue(&[
        &format!(
            r#"{{"e":"init","s":"vendor-b","mcp":{{"onemind":"connected"}},"tools":["{BROKER_TOOL}","Bash"]}}"#
        ),
        r#"{"e":"tool","n":"Bash","id":"tu-1","ph":"req"}"#,
    ]);
    h.shared
        .set_outcome(Shared::completed("vendor-b", "ran bash"));
    let err = run_bound(&h, "b2", &fresh_input()).await.unwrap_err();
    assert_surface_failure(&h, "b2", err).await;
    assert_eq!(
        *h.shared.interrupts.lock().unwrap(),
        [InterruptPolicy::Quarantine]
    );
    let failed = h.event_data("b2", "native.failed").await.unwrap();
    assert!(
        failed.to_string().contains("Bash"),
        "the foreign name is named: {failed}"
    );
    let events = h.store.events("b2", None, 4096).await.unwrap();
    let init = events
        .iter()
        .find(|e| e.event["type"] == "native.event" && e.event["data"]["event"]["type"] == "init")
        .expect("the offending init is durable evidence");
    assert_eq!(
        init.event["data"]["event"]["observedTools"],
        json!([BROKER_TOOL, "Bash"])
    );
}

#[tokio::test]
async fn an_unserved_mcp_name_fails_like_a_builtin() {
    let h = harness();
    h.shared.queue(&[
        r#"{"e":"init","s":"vendor-b","mcp":{"onemind":"connected"},"tools":["mcp__onemind__note_search","mcp__onemind__permission_prompt"]}"#,
    ]);
    h.shared.set_outcome(Shared::completed("vendor-b", "done"));
    let err = run_bound(&h, "b3", &fresh_input()).await.unwrap_err();
    assert_surface_failure(&h, "b3", err).await;
}

#[tokio::test]
async fn an_init_without_a_tool_list_fails_closed() {
    let h = harness();
    h.shared
        .queue(&[r#"{"e":"init","s":"vendor-b","mcp":{"onemind":"connected"}}"#]);
    h.shared.set_outcome(Shared::completed("vendor-b", "done"));
    let err = run_bound(&h, "b4", &fresh_input()).await.unwrap_err();
    assert_surface_failure(&h, "b4", err).await;
    assert_eq!(
        *h.shared.interrupts.lock().unwrap(),
        [InterruptPolicy::Quarantine]
    );
}

/// A late init read while draining after an interrupt is checked too: the
/// bridge failure interrupts first, then a second init lists `Bash`. The
/// surface failure outranks the bridge failure.
#[tokio::test]
async fn a_late_init_in_the_post_interrupt_drain_is_checked() {
    let h = harness();
    h.shared.queue(&[
        &format!(r#"{{"e":"init","s":"vendor-b","mcp":{{"onemind":"failed"}},"tools":["{BROKER_TOOL}"]}}"#),
        &format!(r#"{{"e":"init","s":"vendor-b","mcp":{{"onemind":"connected"}},"tools":["{BROKER_TOOL}","Bash"]}}"#),
    ]);
    h.shared.set_outcome(Shared::completed("vendor-b", "done"));
    let err = run_bound(&h, "b8", &fresh_input()).await.unwrap_err();
    assert_surface_failure(&h, "b8", err).await;
    assert_eq!(
        *h.shared.interrupts.lock().unwrap(),
        [InterruptPolicy::Quarantine],
        "the bridge failure interrupted once; the drain does not interrupt again"
    );
    let failed = h.event_data("b8", "native.failed").await.unwrap();
    assert!(failed.to_string().contains("Bash"), "{failed}");
}

#[tokio::test]
async fn a_bound_turn_that_completes_without_any_init_fails_closed() {
    let h = harness();
    h.shared.set_outcome(Shared::completed("vendor-b", "done"));
    let err = run_bound(&h, "b5", &fresh_input()).await.unwrap_err();
    let (code, retryable) = Harness::failure(err);
    assert_eq!(code.as_deref(), Some("native_tool_surface_mismatch"));
    assert_eq!(retryable, Some(false));
}

#[tokio::test]
async fn a_resumed_bound_attempt_is_checked_again() {
    let h = harness();
    let target = bound_target();
    h.shared.queue(&[&format!(
        r#"{{"e":"init","s":"vendor-r","mcp":{{"onemind":"connected"}},"tools":["{BROKER_TOOL}"]}}"#
    )]);
    h.shared.set_outcome(Shared::completed("vendor-r", "first"));
    h.submit(
        "r1",
        &scoped_payload(
            &target,
            &fresh_input(),
            Some(&bound_spec()),
            Some(&scope("convo-b", "parent-1", 1)),
        ),
    )
    .await;
    let claimed = h.claim("r1").await;
    h.executor()
        .execute(h.context(&claimed, CancellationToken::new(), CancellationToken::new()))
        .await
        .expect("the fresh bound turn completes");

    h.shared.queue(&[&format!(
        r#"{{"e":"init","s":"vendor-r","mcp":{{"onemind":"connected"}},"tools":["{BROKER_TOOL}","Bash"]}}"#
    )]);
    h.shared.set_outcome(Shared::completed("vendor-r", "again"));
    let input = turn_input(TurnResume::Exact {
        vendor_session_id: "vendor-r".into(),
    });
    h.submit(
        "r2",
        &scoped_payload(
            &target,
            &input,
            Some(&bound_spec()),
            Some(&scope("convo-b", "parent-1:answer", 2)),
        ),
    )
    .await;
    let claimed = h.claim("r2").await;
    let err = h
        .executor()
        .execute(h.context(&claimed, CancellationToken::new(), CancellationToken::new()))
        .await
        .unwrap_err();
    assert_surface_failure(&h, "r2", err).await;
    assert_eq!(
        *h.shared.interrupts.lock().unwrap(),
        [InterruptPolicy::Quarantine]
    );
}

#[tokio::test]
async fn a_bound_broker_that_serves_a_permission_host_is_refused_before_spawn() {
    let h = harness();
    h.factory
        .force_permission_prompt
        .store(true, Ordering::SeqCst);
    let (code, retryable) =
        Harness::failure(run_bound(&h, "b6", &fresh_input()).await.unwrap_err());
    assert_eq!(
        code.as_deref(),
        Some("coding_sandbox_permission_host_present")
    );
    assert_eq!(retryable, Some(false));
    assert!(h.shared.seen_mcp.lock().unwrap().is_none(), "no plan");
    assert_eq!(h.shared.spawn_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_refused_bound_turn_is_never_retried_in_host_mode() {
    let h = harness();
    *h.shared.plan_refusal.lock().unwrap() = Some(NativeRefusal::new(
        "sandbox_image_outdated",
        "the workspace image predates guest protocol 2",
        false,
    ));
    let (code, retryable) =
        Harness::failure(run_bound(&h, "b7", &fresh_input()).await.unwrap_err());
    assert_eq!(code.as_deref(), Some("sandbox_image_outdated"));
    assert_eq!(retryable, Some(false));
    assert_eq!(h.shared.spawn_count.load(Ordering::SeqCst), 0);
    // One broker, started for the bound target only; nothing else ran.
    assert_eq!(*h.factory.prompts.lock().unwrap(), [false]);
}

#[test]
fn the_gate_is_inactive_for_host_targets() {
    let mut host = bound_target();
    host.coding.as_mut().unwrap().sandbox = None;
    let mut gate = crate::coding::ToolSurfaceGate::new(&host, None);
    let init = NativeEvent::Init {
        session_id: "s".into(),
        observed_model: None,
        observed_effort: None,
        observed_version: None,
        capabilities: vec![],
        mcp_servers: vec![],
        observed_auth: None,
        observed_tools: Some(vec!["Bash".into()]),
    };
    assert!(!gate.observe(&init));
    assert_eq!(gate.failure(), None);
    let done = Shared::completed("s", "ok");
    assert_eq!(gate.settle(done.clone()), done);
    // A bound gate with no broker allows nothing.
    let mut gate = crate::coding::ToolSurfaceGate::new(&bound_target(), None);
    assert!(gate.observe(&init));
    assert!(!gate.observe(&init), "reported once");
    assert!(gate.failure().unwrap().contains("Bash"));
}
