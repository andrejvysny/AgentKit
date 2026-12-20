use super::*;
use agentkit_store::{ClaimInput, SqliteStore, SubmitTask};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

struct Clock;
impl crate::Runtime for Clock {
    fn now_ms(&self) -> i64 {
        1000
    }
    fn id(&self) -> String {
        "test".into()
    }
}

/// A context over an in-memory store carrying one session chat; resolves
/// the budget exactly as the turn executor does.
async fn fixture(metadata: Value) -> (SqliteStore, ExecutionContext) {
    let store = SqliteStore::memory(2).unwrap();
    store
        .create_chat("chat", None, metadata, 1000)
        .await
        .unwrap();
    store
        .submit(SubmitTask {
            task_id: "run".into(),
            kind: crate::CHAT_TURN_TASK_KIND.into(),
            scope_id: "chat".into(),
            payload: json!({}),
            priority: 0,
            now: 1000,
            available_at: None,
            depends_on: vec![],
            parent_task_id: None,
            exclusive_scope: false,
        })
        .await
        .unwrap();
    let claimed = store
        .claim(ClaimInput {
            owner_id: "worker".into(),
            now: 1000,
            ttl_ms: 60_000,
            kinds: vec![],
            busy_scopes: vec![],
            max_attempts: 3,
        })
        .await
        .unwrap()
        .unwrap();
    let context = ExecutionContext {
        task: claimed.task,
        attempt_id: claimed.lease.attempt_id.clone(),
        cancellation: CancellationToken::new(),
        interruption: CancellationToken::new(),
        suspension: Arc::new(Mutex::new(None)),
        store: store.clone(),
        fence: claimed.lease.fence(),
        runtime: Arc::new(Clock),
        event_gate: Arc::new(Mutex::new(())),
    };
    (store, context)
}

#[tokio::test]
async fn frozen_native_model_window_precedes_catalog_with_explicit_task_and_session_bounds() {
    let (store, mut context) = fixture(session(None)).await;
    store
        .set_setting(
            "http.provider-catalog",
            "provider",
            json!([{"modelId":"model","contextWindowTokens":32768}]),
        )
        .await
        .unwrap();
    context.task.payload = json!({"providerSnapshot":{"model":"model","connection":{"config":{"models":[{"id":"model","context_window_tokens":256}]}}}});
    let budget = ContextBudget::resolve(&context, "chat", "provider", "model")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(budget.window, 256);
    assert_eq!(budget.source, "model");
    context.task.payload["sessionDescriptor"] =
        session(Some(json!({"windowTokens":512})))["agentkit.session"].clone();
    assert_eq!(
        ContextBudget::resolve(&context, "chat", "provider", "model")
            .await
            .unwrap()
            .unwrap()
            .window,
        512
    );
    context.task.payload["contextWindowTokens"] = json!(128);
    assert_eq!(
        ContextBudget::resolve(&context, "chat", "provider", "model")
            .await
            .unwrap()
            .unwrap()
            .window,
        128
    );
}

#[tokio::test]
async fn frozen_context_windows_emit_contract_valid_admission_events() {
    let (_, mut context) = fixture(json!({})).await;
    for (payload, expected) in [
        (json!({"contextWindowTokens":256}), "descriptor"),
        (
            json!({"providerSnapshot":{"model":"model","connection":{"config":{"models":[{"id":"model","context_window_tokens":256}]}}}}),
            "model",
        ),
    ] {
        context.task.payload = payload;
        let budget = ContextBudget::resolve(&context, "chat", "provider", "model")
            .await
            .unwrap()
            .unwrap();
        let data = budget
            .admit(
                &mut ChatRequest::default(),
                "request".into(),
                true,
                ToolLane::ChatCompletions,
                "test",
                None,
            )
            .unwrap();
        let event = json!({"type":"run.context.admitted","runId":"run","timestamp":"2026-11-05T12:00:00.000Z","contractVersion":"0.7.0","eventId":"event","seq":0,"data":data});
        let event: agentkit_contracts::AiRunEvent = serde_json::from_value(event)
            .expect("the emitted admission event must satisfy the shared wire contract");
        let roundtrip = serde_json::to_value(event).unwrap();
        assert_eq!(roundtrip["data"]["windowSource"], expected);
        assert_eq!(roundtrip["data"]["windowTokens"].as_f64(), Some(256.0));
    }
}

fn session(context: Option<Value>) -> Value {
    let mut descriptor = json!({
        "version": 1,
        "profile": { "id": "p" },
        "createdAt": "2026-01-01T00:00:00.000Z",
    });
    if let Some(context) = context {
        descriptor["context"] = context;
    }
    json!({ "agentkit.session": descriptor })
}

fn model_row(model_id: &str, window: Option<u64>) -> Value {
    json!({
        "providerId": "p1",
        "modelId": model_id,
        "displayName": null,
        "fetchedAt": "2026-01-01T00:00:00.000Z",
        "contextWindowTokens": window,
    })
}

#[tokio::test]
async fn stored_catalogue_window_decides_admission_not_the_fallback() {
    let (store, context) = fixture(session(None)).await;
    // The provider-store door (`providers.replaceModels`): a persisted
    // 64-token model must admit against 64, never the 32,768 fallback.
    store
        .set_setting(
            agentkit_store::PROVIDER_MODELS_NAMESPACE,
            "p1",
            json!([model_row("tiny", Some(64)), model_row("unlisted", None)]),
        )
        .await
        .unwrap();
    let budget = ContextBudget::resolve(&context, "chat", "p1", "tiny")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (budget.window, budget.source, budget.reserve),
        (64, "model", 32)
    );
    // A model NEITHER catalogue documents keeps the honest fallback.
    let budget = ContextBudget::resolve(&context, "chat", "p1", "unlisted")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((budget.window, budget.source), (32768, "fallback"));
    // And the HTTP management plane's committed copy is honored too —
    // with the compat rows taking precedence when both exist.
    store
        .set_setting(
            "http.provider-catalog",
            "p1",
            json!([{"modelId": "tiny", "contextWindowTokens": 4096}]),
        )
        .await
        .unwrap();
    let budget = ContextBudget::resolve(&context, "chat", "p1", "tiny")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((budget.window, budget.source), (64, "model"));
    store
        .set_setting(
            "http.provider-catalog",
            "p2",
            json!([{"modelId": "m", "contextWindowTokens": 256}]),
        )
        .await
        .unwrap();
    let budget = ContextBudget::resolve(&context, "chat", "p2", "m")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((budget.window, budget.source), (256, "model"));
}

#[tokio::test]
async fn descriptor_window_still_overrides_the_stored_catalogue() {
    let (store, context) = fixture(session(Some(json!({"windowTokens": 128})))).await;
    store
        .set_setting(
            agentkit_store::PROVIDER_MODELS_NAMESPACE,
            "p1",
            json!([model_row("tiny", Some(64))]),
        )
        .await
        .unwrap();
    let budget = ContextBudget::resolve(&context, "chat", "p1", "tiny")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((budget.window, budget.source), (128, "descriptor"));
}

#[tokio::test]
async fn budget_refuses_overflow_and_bounds_forwarded_output() {
    let budget = ContextBudget {
        window: 20,
        source: "descriptor",
        reserve: 5,
        explicit_reserve: false,
        rho: 1.0,
        output_raise: Default::default(),
    };
    let mut request = ChatRequest {
        messages: vec![ChatMessage::text("user", &"x".repeat(64))],
        ..Default::default()
    };
    assert_eq!(
        budget
            .admit(
                &mut request,
                "one".into(),
                true,
                ToolLane::ChatCompletions,
                "test",
                None
            )
            .unwrap_err()
            .code,
        "context_overflow"
    );
    request.messages[0] = ChatMessage::text("user", "12345678");
    request.max_output_tokens = Some(8);
    let event = budget
        .admit(
            &mut request,
            "two".into(),
            true,
            ToolLane::ChatCompletions,
            "test",
            None,
        )
        .unwrap();
    assert_eq!(request.max_output_tokens, Some(5));
    assert_eq!(event["maxOutputTokens"], 5);
    assert_eq!(event["composition"]["messages"], 2);
}

#[test]
fn smaller_profile_ceiling_admits_only_safe_complete_requests() {
    let mut budget = ContextBudget {
        window: 32_768,
        source: "fallback",
        reserve: 16_384,
        explicit_reserve: false,
        rho: 1.1,
        output_raise: Default::default(),
    };
    let request = ChatRequest {
        model: "qwen4-35b-a3b-openrouter".into(),
        messages: vec![ChatMessage::text("user", &"fixture ".repeat(9_000))],
        profile: agentkit_core::builtin_profile("qwen4-35b-a3b-openrouter").map(Arc::new),
        ..Default::default()
    };
    let observed = Some(PromptObservation {
        estimated: 17_000,
        actual: 17_000,
    });
    let mut near = request.clone();
    let event = budget
        .admit(
            &mut near,
            "near".into(),
            true,
            ToolLane::ChatCompletions,
            "test",
            observed,
        )
        .unwrap();
    assert_eq!(near.messages[0].content, request.messages[0].content);
    assert_eq!(near.max_output_tokens, Some(4_096));
    assert_eq!(event["requestedReserveTokens"], 16_384);
    assert_eq!(event["replyBudgetReason"], "profile_output_ceiling");
    assert_eq!(event["windowTokens"], 32_768);
    assert!(event["extraTokens"].as_u64().unwrap() >= 2_056);

    let mut explicit = request.clone();
    explicit.max_output_tokens = Some(2_000);
    budget
        .admit(
            &mut explicit,
            "explicit".into(),
            true,
            ToolLane::ChatCompletions,
            "test",
            observed,
        )
        .unwrap();
    assert_eq!(explicit.max_output_tokens, Some(2_000));
    explicit.max_output_tokens = Some(8_192);
    assert_eq!(
        budget
            .admit(
                &mut explicit,
                "large-cap".into(),
                true,
                ToolLane::ChatCompletions,
                "test",
                observed
            )
            .unwrap_err()
            .code,
        "context_overflow"
    );
    assert_eq!(explicit.max_output_tokens, Some(8_192));

    let assert_refused = |budget: &ContextBudget, mut request: ChatRequest, implicit, lane| {
        assert_eq!(
            budget
                .admit(
                    &mut request,
                    "refused".into(),
                    implicit,
                    lane,
                    "test",
                    observed
                )
                .unwrap_err()
                .code,
            "context_overflow"
        );
        assert_eq!(request.max_output_tokens, None);
    };
    assert_refused(&budget, request.clone(), false, ToolLane::ChatCompletions);
    assert_refused(&budget, request.clone(), true, ToolLane::Responses);
    let mut wrong_model = request.clone();
    wrong_model.model = "other-model".into();
    assert_refused(&budget, wrong_model, true, ToolLane::ChatCompletions);
    budget.explicit_reserve = true;
    assert_refused(&budget, request.clone(), true, ToolLane::ChatCompletions);
    budget.explicit_reserve = false;
    budget.rho = 1.6;
    assert_refused(&budget, request.clone(), true, ToolLane::ChatCompletions);
    budget.rho = 1.0;
    let mut oversized = request.clone();
    oversized.messages[0] = ChatMessage::text("user", &"fixture ".repeat(16_384));
    assert_refused(&budget, oversized, true, ToolLane::ChatCompletions);

    let mut ordinary = request;
    ordinary.messages[0] = ChatMessage::text("user", "Small original input.");
    let event = budget
        .admit(
            &mut ordinary,
            "ordinary".into(),
            true,
            ToolLane::ChatCompletions,
            "test",
            observed,
        )
        .unwrap();
    assert_eq!(ordinary.max_output_tokens, Some(16_384));
    assert!(event.get("replyBudgetReason").is_none());
}

#[tokio::test]
async fn final_usage_guards_later_requests_in_the_same_turn() {
    let (_, context) = fixture(json!({})).await;
    let tracker = super::super::calibration::Tracker::new(context, "chat", RECOVERY_PROFILE, 1.0);
    let budget = ContextBudget {
        window: 32_768,
        source: "fallback",
        reserve: 16_384,
        explicit_reserve: false,
        rho: 1.0,
        output_raise: Default::default(),
    };
    let request = |estimated: usize| ChatRequest {
        model: RECOVERY_PROFILE.into(),
        profile: agentkit_core::builtin_profile(RECOVERY_PROFILE).map(Arc::new),
        messages: vec![ChatMessage::text("user", &"x".repeat(4 * estimated))],
        ..Default::default()
    };
    let admit = |mut input: ChatRequest| {
        let result = budget.admit(
            &mut input,
            "pressure".into(),
            true,
            ToolLane::ChatCompletions,
            "test",
            tracker.latest_prompt(),
        );
        (result, input.max_output_tokens)
    };

    // Ordinary traffic before any provider usage uses the existing cap.
    let (ordinary, cap) = admit(request(4_800));
    assert!(ordinary.is_ok());
    assert_eq!(cap, Some(16_384));
    assert_eq!(
        admit(request(16_600)).0.unwrap_err().code,
        "context_overflow"
    );

    // Safe near-window growth backed by a settled provider observation.
    tracker.note_estimate(15_900);
    tracker
        .observe(&json!({"promptTokens":16_000,"finalForCall":false}))
        .await;
    assert!(tracker.latest_prompt().is_none());
    tracker
        .observe(&json!({"promptTokens":16_000,"finalForCall":true}))
        .await;
    let (near, cap) = admit(request(16_600));
    let near = near.unwrap();
    assert_eq!(cap, Some(4_096));
    assert_eq!(near["observedPromptTokens"], 16_000);
    assert!(
        near["estimatedInputTokens"].as_u64().unwrap()
            + near["extraTokens"].as_u64().unwrap()
            + near["reserveTokens"].as_u64().unwrap()
            <= budget.window
    );

    // A small earlier prompt is insufficient assurance for the jump
    // into Round 5's heavy pressure region.
    tracker.note_estimate(4_800);
    tracker
        .observe(&json!({"promptTokens":5_128,"finalForCall":true}))
        .await;
    let (large_jump, cap) = admit(request(18_600));
    assert_eq!(large_jump.unwrap_err().code, "context_overflow");
    assert_eq!(cap, None);

    // The provider outcounted the host estimate on the preceding call.
    // Another non-shrinking request cannot spend its reply budget on top.
    tracker.note_estimate(16_000);
    tracker
        .observe(&json!({"input_uncached":30_000,"cache_read":402,"finalForCall":true}))
        .await;
    let (after_underestimate, cap) = admit(request(16_001));
    let error = after_underestimate.unwrap_err();
    assert_eq!(error.code, "context_overflow");
    assert!(error.message.contains("usage-adjusted"));
    assert_eq!(cap, None);

    // A smaller prompt cannot use stale larger-request usage to recover
    // above the ordinary boundary. Small ordinary requests still fit.
    tracker.note_estimate(22_000);
    tracker
        .observe(&json!({"promptTokens":30_402,"finalForCall":true}))
        .await;
    assert_eq!(
        admit(request(16_600)).0.unwrap_err().code,
        "context_overflow"
    );
    let (reduced, cap) = admit(request(4_800));
    assert!(reduced.is_ok());
    assert_eq!(cap, Some(16_384));

    // A dispatched request with absent or zero final usage supersedes
    // the earlier observation and provides no recovery authority.
    tracker.note_estimate(15_900);
    assert!(tracker.latest_prompt().is_none());
    assert_eq!(
        admit(request(16_600)).0.unwrap_err().code,
        "context_overflow"
    );
    tracker
        .observe(&json!({"promptTokens":0,"finalForCall":true}))
        .await;
    assert!(tracker.latest_prompt().is_none());
    assert_eq!(
        admit(request(16_600)).0.unwrap_err().code,
        "context_overflow"
    );
}

#[test]
fn account_omits_implicit_limit_but_retains_explicit_limit() {
    let budget = ContextBudget {
        window: 20,
        source: "fallback",
        reserve: 5,
        explicit_reserve: false,
        rho: 1.0,
        output_raise: Default::default(),
    };
    let mut request = ChatRequest::default();
    let event = budget
        .admit(
            &mut request,
            "one".into(),
            false,
            ToolLane::ChatCompletions,
            "test",
            None,
        )
        .unwrap();
    assert_eq!(request.max_output_tokens, None);
    assert!(event.get("maxOutputTokens").is_none());
    request.max_output_tokens = Some(4);
    budget
        .admit(
            &mut request,
            "two".into(),
            false,
            ToolLane::ChatCompletions,
            "test",
            None,
        )
        .unwrap();
    assert_eq!(request.max_output_tokens, Some(4));
}
#[test]
fn selected_content_tools_and_reply_reserve_share_the_exact_estimate_boundary() {
    let mut request = ChatRequest { messages:vec![ChatMessage::text("user","abcd")],selected_content:vec![ChatMessage::text("system","skill")],tools:vec![serde_json::from_value(json!({"name":"t","version":"1","effect":"read","capability":"read","description":"","inputSchema":{}})).unwrap()],max_output_tokens:Some(99),..Default::default() };
    // UTF-16/4 estimates: canonical 1, selection 2, tool schema 25, reply 8.
    assert_eq!(serde_json::to_string(&request.tools).unwrap().len(), 98);
    let budget = ContextBudget {
        window: 36,
        source: "descriptor",
        reserve: 8,
        explicit_reserve: false,
        rho: 1.0,
        output_raise: Default::default(),
    };
    assert!(
        budget
            .admit(
                &mut request,
                "fit".into(),
                true,
                ToolLane::ChatCompletions,
                "test",
                None
            )
            .is_ok()
    );
    assert_eq!(request.max_output_tokens, Some(8));
    request.selected_content[0].content = "skillxxxx".into();
    assert_eq!(
        budget
            .admit(
                &mut request,
                "over".into(),
                true,
                ToolLane::ChatCompletions,
                "test",
                None
            )
            .unwrap_err()
            .code,
        "context_overflow"
    );
    assert_eq!(request.messages[0].content, "abcd");
    assert_eq!(request.selected_content[0].content, "skillxxxx");
}
#[tokio::test]
async fn admitted_context_survives_removed_live_session_metadata() {
    for full_snapshot in [true, false] {
        let metadata = session(Some(json!({"windowTokens":128,"reserveTokens":32})));
        let (store, mut context) = fixture(metadata.clone()).await;
        context.task.payload["sessionContext"] = json!({"windowTokens":128,"reserveTokens":32});
        if full_snapshot {
            context.task.payload["sessionDescriptor"] = metadata["agentkit.session"].clone();
        }
        store
            .mutate_chat("chat", 1001, |chat| {
                chat.metadata = json!({});
                Ok(())
            })
            .await
            .unwrap();
        let budget = ContextBudget::resolve(&context, "chat", "provider", "model")
            .await
            .unwrap()
            .unwrap();
        assert_eq!((budget.window, budget.reserve), (128, 32));
    }
}

#[test]
fn sent_back_reasoning_counts_toward_message_tokens() {
    let plain = ChatMessage::text("assistant", "abcd");
    let mut with = plain.clone();
    with.metadata = Some(
        json!({"reasoningContent": "x".repeat(400)})
            .as_object()
            .unwrap()
            .clone(),
    );
    assert_eq!(message_tokens(&plain), 1);
    assert_eq!(message_tokens(&with), 101);
}

#[test]
fn calibration_scales_the_message_budget_by_one_over_rho() {
    let budget = |rho| ContextBudget {
        window: 1000,
        source: "descriptor",
        reserve: 200,
        explicit_reserve: false,
        rho,
        output_raise: Default::default(),
    };
    assert_eq!(budget(1.0).message_budget(&[]), 800);
    // chars/4 is low by half: only 400 estimated tokens fit.
    assert_eq!(budget(2.0).message_budget(&[]), 400);
    // chars/4 is high by half: 1600 estimated tokens fit.
    assert_eq!(budget(0.5).message_budget(&[]), 1600);
    // Tools come off the room before it is scaled: (1000 - 200 - 300) / 2.
    assert_eq!(budget(2.0).room_after(300), 250);
}

#[test]
fn composition_splits_a_request_by_segment() {
    let mut system = ChatMessage::text("system", "abcd");
    system.metadata = json!({"agentkit.segment": "S2"}).as_object().cloned();
    let mut memory = ChatMessage::text("system", "abcdefgh");
    memory.metadata = json!({"agentkit.segment": "S4"}).as_object().cloned();
    let tool = |name: &str| -> agentkit_core::ToolDefinition {
        serde_json::from_value(json!({"name":name,"version":"1","effect":"read","capability":"read","description":"","inputSchema":{}})).unwrap()
    };
    let request = ChatRequest {
        messages: vec![system, memory, ChatMessage::text("user", "abcdefghijkl")],
        selected_content: vec![ChatMessage::text("system", "skill!!!")],
        tools: vec![tool("core.read"), tool("mcp.exa.search")],
        ..Default::default()
    };
    let parts = composition(&request);
    assert_eq!(parts["system"], 1);
    assert_eq!(parts["memory"], 2);
    assert_eq!(parts["rules"], 0);
    assert_eq!(parts["selected"], 2);
    assert_eq!(parts["messages"], 3);
    assert_eq!(parts["tools"]["count"], 2);
    assert_eq!(parts["tools"]["mcpCount"], 1);
    let tools = parts["tools"]["tokens"].as_u64().unwrap();
    assert!(tools > 0 && parts["tools"]["mcpTokens"].as_u64().unwrap() < tools);
    assert_eq!(
        parts["estimatedInputTokens"].as_u64().unwrap(),
        tools + 1 + 2 + 2 + 3
    );
}

#[test]
fn an_authorized_raise_respects_the_model_limit_and_an_unforwarded_limit() {
    let budget = ContextBudget {
        window: 100_000,
        source: "descriptor",
        reserve: 1_000,
        explicit_reserve: false,
        rho: 1.0,
        output_raise: Default::default(),
    };
    let admit = |request: &mut ChatRequest, implicit: bool| {
        budget
            .admit(
                request,
                "id".into(),
                implicit,
                ToolLane::ChatCompletions,
                "test",
                None,
            )
            .unwrap()
    };
    let mut profile = agentkit_core::builtin_profile("qwen4-35b-a3b-openrouter").unwrap();
    profile.limits.max_output = 4_096.0;
    let mut request = ChatRequest {
        messages: vec![ChatMessage::text("user", "hello")],
        profile: Some(Arc::new(profile)),
        max_output_tokens: Some(500),
        ..Default::default()
    };
    let raise = budget.output_raise.authorize(Some(50_000));
    let event = admit(&mut request, false);
    assert_eq!(request.max_output_tokens, Some(4_096), "the model's limit");
    assert_eq!(event["initialOutputTokens"], 500);
    // Nothing forwarded a limit: the cut was the provider's default.
    let mut request = ChatRequest {
        messages: vec![ChatMessage::text("user", "hello")],
        ..Default::default()
    };
    let event = admit(&mut request, false);
    assert_eq!(request.max_output_tokens, None);
    assert!(event.get("authorizedOutputTokens").is_none());
    drop(raise);
    let mut request = ChatRequest {
        messages: vec![ChatMessage::text("user", "hello")],
        max_output_tokens: Some(500),
        ..Default::default()
    };
    admit(&mut request, false);
    assert_eq!(
        request.max_output_tokens,
        Some(500),
        "cleared after the pass"
    );
}

#[test]
fn an_authorized_raise_charges_the_calibrated_prompt() {
    let budget = ContextBudget {
        window: 10_000,
        source: "descriptor",
        reserve: 1_000,
        explicit_reserve: false,
        rho: 2.0,
        output_raise: Default::default(),
    };
    let _raise = budget.output_raise.authorize(Some(1_000_000));
    let mut request = ChatRequest {
        messages: vec![ChatMessage::text("user", &"x".repeat(8_000))],
        max_output_tokens: Some(500),
        ..Default::default()
    };
    let event = budget
        .admit(
            &mut request,
            "id".into(),
            false,
            ToolLane::ChatCompletions,
            "test",
            None,
        )
        .unwrap();
    let estimated = event["estimatedInputTokens"].as_u64().unwrap();
    let raised = request.max_output_tokens.unwrap();
    assert!(raised > 500, "raised");
    assert!(
        raised + 2 * estimated + 256 <= budget.window,
        "{raised} + 2 x {estimated} must fit {}",
        budget.window
    );
}

#[test]
fn a_cancelled_rescue_pass_clears_its_raise() {
    use futures::FutureExt;
    let raise = Arc::new(OutputRaise::default());
    let mut pass = Box::pin(async {
        let _raise = raise.authorize(Some(9_000));
        std::future::pending::<()>().await;
    });
    assert!(pass.as_mut().now_or_never().is_none());
    assert_eq!(
        raise.ceiling(),
        Some(9_000),
        "authorized while the pass runs"
    );
    drop(pass);
    assert_eq!(
        raise.ceiling(),
        None,
        "a dropped pass leaves no raise behind"
    );
}
