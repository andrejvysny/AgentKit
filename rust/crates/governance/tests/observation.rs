//! Exercise the real staging path with inert tools and no authorization from the observer.
use agentkit_core::{
    CancellationToken, CoreError, Tool, ToolContext, ToolDefinition, ToolLimits, ToolRegistry,
    ToolResult,
};
use agentkit_governance::{
    CallObserver, CallStage, GovernanceResult, GuardDisposition, StaticToolContributor,
    ToolContributionContext, ToolGuard, ToolGuardContext, ToolGuardVerdict, stage_tools,
    stage_tools_observed,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct Inert(ToolDefinition, AtomicUsize);
#[async_trait]
impl Tool for Inert {
    fn definition(&self) -> &ToolDefinition {
        &self.0
    }
    async fn execute(&self, _: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        self.1.fetch_add(1, Ordering::Relaxed);
        Err(CoreError::new("probe", "inert"))
    }
}

struct Policy;
#[async_trait]
impl ToolGuard for Policy {
    async fn can_execute(&self, ctx: &ToolGuardContext) -> GovernanceResult<ToolGuardVerdict> {
        Ok(match ctx.arguments.as_ref().and_then(|v| v.as_str()) {
            Some("allow") => ToolGuardVerdict::Allowed,
            Some("ask") => ToolGuardVerdict::AwaitingHuman(Default::default()),
            Some("stall") => std::future::pending().await,
            _ => ToolGuardVerdict::Refused("private denial".into()),
        })
    }
}

fn context() -> ToolContext {
    ToolContext {
        run_id: "run".into(),
        tool_call_id: Some("call".into()),
        attempt_id: Some("attempt".into()),
        chat_id: None,
        scope_id: None,
        user_id: None,
        bindings: vec![],
        limits: ToolLimits {
            profile: "small".into(),
            max_bytes: 4096,
            max_items: None,
        },
        cancellation: CancellationToken::new(),
        dispatch_guard: None,
        metadata: Default::default(),
        suspension: None,
    }
}

async fn staged(sink: Option<Arc<CallObserver>>) -> (Arc<dyn Tool>, Arc<Inert>) {
    let mut registry = ToolRegistry::new();
    let tool=Arc::new(Inert(serde_json::from_value(json!({"name":"demo","version":"1","effect":"read","capability":"demo.read","description":"Inert probe","inputSchema":{"type":"string"}})).unwrap(),AtomicUsize::new(0)));
    registry.register(tool.clone()).unwrap();
    let ctx = ToolContributionContext {
        durable: None,
        chat_id: None,
        run_id: "run".into(),
        scope_id: None,
        actor: Value::Null,
        actor_id: None,
        bindings: vec![],
        limits: context().limits,
        cancellation: CancellationToken::new(),
        has_primary_binding: true,
        timeout_ms: 30000,
    };
    let contrib: Vec<Arc<dyn agentkit_governance::ToolContributor>> =
        vec![Arc::new(StaticToolContributor::new(Arc::new(registry)))];
    let guards: Vec<Arc<dyn ToolGuard>> = vec![Arc::new(Policy)];
    let result = if sink.is_some() {
        stage_tools_observed(&contrib, &guards, ctx, sink).await
    } else {
        stage_tools(&contrib, &guards, ctx).await
    }
    .unwrap();
    (result.registry.get("demo").unwrap(), tool)
}

#[tokio::test]
async fn no_consumer_or_full_queue_never_changes_decisions() {
    let (sink, mut queue) = CallObserver::channel();
    let (on, inner) = staged(Some(sink.clone())).await;
    let (off, control) = staged(None).await;
    for i in 0..300 {
        let value = json!(["allow", "ask", "deny"][i % 3]);
        let a = on.execute(context(), value.clone()).await;
        let b = off.execute(context(), value).await;
        match (a, b) {
            (Ok(a), Ok(b)) => assert_eq!(
                serde_json::to_value(a).unwrap(),
                serde_json::to_value(b).unwrap()
            ),
            (Err(a), Err(b)) => assert_eq!(a.message, b.message),
            _ => panic!("observer changed execution"),
        }
    }
    assert_eq!((sink.started(), sink.missed()), (300, 44));
    for disposition in [
        GuardDisposition::Allow,
        GuardDisposition::Ask,
        GuardDisposition::Deny,
    ] {
        assert_eq!(sink.count(disposition), 100);
    }
    assert_eq!(inner.1.load(Ordering::Relaxed), 100);
    assert_eq!(control.1.load(Ordering::Relaxed), 100);
    for i in 0..256 {
        let a = queue.try_recv().unwrap();
        assert_eq!(a.sequence, i);
        assert_eq!(a.call_id.as_deref(), Some("call"));
        assert_eq!(
            (a.policy, a.stage),
            [
                (GuardDisposition::Allow, CallStage::Dispatch),
                (GuardDisposition::Ask, CallStage::ApprovalStopped),
                (GuardDisposition::Deny, CallStage::GuardRefusal)
            ][i as usize % 3]
        );
    }
    drop(queue);
    assert!(on.execute(context(), json!("allow")).await.is_err());
    assert_eq!(inner.1.load(Ordering::Relaxed), 101);
    assert_eq!(sink.missed(), 45);
}

#[tokio::test]
async fn aborted_and_invalid_calls_survive_accounting() {
    let (sink, mut queue) = CallObserver::channel();
    let (tool, inner) = staged(Some(sink.clone())).await;
    let mut bad = context();
    bad.run_id = "other".into();
    assert!(!tool.execute(bad, Value::Null).await.unwrap().ok);
    tool.record_schema_refusal(&context(), &Value::Null, "malformed")
        .await;
    let mut hung = Box::pin(tool.execute(context(), json!("stall")));
    tokio::select! {biased; _=&mut hung=>panic!("expected a pending guard"), _=std::future::ready(())=>{} }
    drop(hung);
    for stage in [
        CallStage::InvalidContext,
        CallStage::SchemaRefusal,
        CallStage::Interrupted,
    ] {
        let e = queue.try_recv().unwrap();
        assert_eq!((e.policy, e.stage), (GuardDisposition::NotReached, stage));
    }
    assert_eq!(inner.1.load(Ordering::Relaxed), 0);
    assert_eq!((sink.started(), sink.missed()), (3, 0));
}

#[tokio::test]
async fn concurrent_attempts_and_early_cancellation_have_separate_denominators() {
    let (sink, mut rx) = CallObserver::channel();
    let (tool, inner) = staged(Some(sink.clone())).await;
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..128 {
        let tool = tool.clone();
        let mut ctx = context();
        ctx.attempt_id = Some(i.to_string());
        if i % 2 == 0 {
            ctx.cancellation.cancel();
        }
        tasks.spawn(async move {
            assert!(tool.execute(ctx, json!("allow")).await.is_err());
        });
    }
    while let Some(outcome) = tasks.join_next().await {
        outcome.unwrap();
    }
    let mut attempts = std::collections::BTreeSet::new();
    let mut sequences = std::collections::BTreeSet::new();
    while let Ok(event) = rx.try_recv() {
        let i = event.attempt_id.unwrap().parse::<usize>().unwrap();
        assert!(attempts.insert(i));
        assert!(sequences.insert(event.sequence));
        assert_eq!(
            event.policy,
            if i % 2 == 0 {
                GuardDisposition::NotReached
            } else {
                GuardDisposition::Allow
            }
        );
        assert_eq!(
            event.stage,
            if i % 2 == 0 {
                CallStage::Interrupted
            } else {
                CallStage::Dispatch
            }
        );
    }
    assert_eq!((attempts.len(), sequences.len()), (128, 128));
    assert_eq!(inner.1.load(Ordering::Relaxed), 64);
    assert_eq!(
        (
            sink.started(),
            sink.missed(),
            sink.count(GuardDisposition::Allow)
        ),
        (128, 0, 64)
    );
}
