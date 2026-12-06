//! Session approvals end-to-end: a remembered approval runs later identical
//! calls until it is revoked, a plan approval escalates the session's
//! execution mode (or is vetoed by the policy), and an approval whose call
//! arguments changed is refused on the record — never silently run.

use agentkit_chat::*;
use agentkit_core::{
    ChatProvider, ChatRequest, CoreError, ProviderEvent, ProviderStream, Tool, ToolContext,
    ToolDefinition, ToolRegistry, ToolResult,
};
use agentkit_engine::{
    SharedRuntime, SystemRuntime, TaskExecutor, VerificationHook, VerificationReport,
};
use agentkit_governance::*;
use agentkit_governance::{
    ApprovalAsk, ContributedTool, GovernanceResult, StandingApprovalPolicy,
    ToolContributionContext, ToolContributor, ToolGuard, ToolGuardContext, ToolGuardVerdict,
};
use agentkit_sessions::*;
use agentkit_store::{
    AgentInputKind, AgentInputQuery, AgentInputStatus, ClaimInput, CreateAgentInput,
    ExecutionReceiptAdmission, ExecutionReceiptStatus, RecoveryMode, SettleTask, SqliteStore,
    TaskStatus,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

const ARGS_A: &str = "{\"path\":\"a.txt\"}";

/// Asks (one mutating call) while `ask` is set; answers otherwise.
struct Scripted {
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    ask: Arc<AtomicBool>,
    tool: &'static str,
    /// The verbatim JSON the provider declares; the numeric-spelling tests
    /// use it to keep the model-visible text outside any host re-parse.
    arguments_json: &'static str,
}

#[async_trait]
impl ChatProvider for Scripted {
    fn id(&self) -> &str {
        "test"
    }
    fn stream_chat(&self, input: ChatRequest, _: CancellationToken) -> ProviderStream {
        self.requests.lock().unwrap().push(input);
        let calls = if self.ask.load(Ordering::SeqCst) {
            vec![agentkit_core::ToolCall {
                id: "call-1".into(),
                name: self.tool.into(),
                arguments_json: self.arguments_json.into(),
            }]
        } else {
            vec![]
        };
        Box::pin(futures::stream::iter(vec![Ok(ProviderEvent::Completed {
            content: if calls.is_empty() { "done" } else { "" }.into(),
            finish_reason: if calls.is_empty() {
                "stop"
            } else {
                "tool_calls"
            }
            .into(),
            tool_calls: calls,
        })]))
    }
}

/// A body the same-run uncertainty test can stop between admission and
/// result: when armed, the tool enters, marks itself seen, and waits for
/// the test to pull the process down (abort the attempt) — the honest
/// crash residue of an admitted-without-result receipt.
struct Gate {
    armed: AtomicBool,
    entered: AtomicBool,
    release: AtomicBool,
}

impl Gate {
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
        self.entered.store(false, Ordering::SeqCst);
        self.release.store(false, Ordering::SeqCst);
    }

    fn release(&self) {
        self.release.store(true, Ordering::SeqCst);
    }
}

struct Mutate {
    definition: ToolDefinition,
    hits: Arc<AtomicUsize>,
    gate: Arc<Gate>,
    context_revision: Arc<AtomicUsize>,
}

struct CountingVerifier(Arc<AtomicUsize>);
#[async_trait]
impl VerificationHook<agentkit_store::SqliteStore> for CountingVerifier {
    async fn verify(
        &self,
        _: ExecutionContext,
    ) -> agentkit_engine::EngineResult<VerificationReport, agentkit_store::StoreError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(VerificationReport {
            status: "pass".into(),
            deficiencies: vec![],
        })
    }
}

#[async_trait]
impl Tool for Mutate {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    fn effect_context(&self) -> Option<Value> {
        let revision = self.context_revision.load(Ordering::SeqCst);
        (revision != 0).then(|| json!({"revision": revision}))
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        if self.gate.armed.load(Ordering::SeqCst) {
            self.gate.entered.store(true, Ordering::SeqCst);
            while !self.gate.release.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        }
        Ok(ToolResult {
            ok: true,
            data: Some(json!({"done": true})),
            sources: vec![],
            warnings: vec![],
            truncated: false,
            limits: context.limits,
            model_data: None,
            summary: None,
            status: None,

            model_content: None,
        })
    }
}

struct WriterContributor {
    tool: Arc<dyn Tool>,
    legacy: Vec<agentkit_core::LegacyName>,
}

#[async_trait]
impl ToolContributor for WriterContributor {
    fn namespace(&self) -> &str {
        "coding"
    }
    fn legacy_names(&self) -> Vec<agentkit_core::LegacyName> {
        self.legacy.clone()
    }
    async fn contribute(
        &self,
        _: &ToolContributionContext,
    ) -> GovernanceResult<Vec<ContributedTool>> {
        Ok(vec![ContributedTool::DirectWrite(self.tool.clone())])
    }
}

struct AskGuard {
    tool: &'static str,
    requested_mode: Option<&'static str>,
    /// What the guard shows the owner (`memory_forget` shows the record).
    preview: Option<&'static str>,
}

#[async_trait]
impl ToolGuard for AskGuard {
    async fn can_execute(&self, context: &ToolGuardContext) -> GovernanceResult<ToolGuardVerdict> {
        if context.tool.name != self.tool {
            return Ok(ToolGuardVerdict::Allowed);
        }
        Ok(ToolGuardVerdict::AwaitingHuman(ApprovalAsk {
            reason: format!("approval_required: {}", self.tool),
            preview: self.preview.map(str::to_owned),
            requested_mode: self.requested_mode.map(str::to_owned),
            uncertainty_generation: None,
        }))
    }
}

/// Covers exactly `write_file` with these args, the ordinary
/// `approval_required:` surface only.
struct KeyPolicy;

#[async_trait]
impl StandingApprovalPolicy for KeyPolicy {
    async fn key_for(
        &self,
        context: &ToolGuardContext,
        reasons: &[String],
    ) -> GovernanceResult<Option<(String, String)>> {
        if context.tool.name != "write_file"
            || !reasons
                .iter()
                .all(|reason| reason.starts_with("approval_required:"))
        {
            return Ok(None);
        }
        let arguments = context.arguments.clone().unwrap_or(Value::Null);
        Ok(Some((args_sha256(&arguments), "write a.txt".into())))
    }
}

struct ModePolicy {
    tool: &'static str,
    granted: &'static str,
    deny_with: Mutex<Option<String>>,
}

#[async_trait]
impl PlanApprovalPolicy for ModePolicy {
    fn tool_names(&self) -> Vec<String> {
        vec![self.tool.into()]
    }
    async fn granted_mode(&self, _: &str) -> agentkit_sessions::SessionsResult<String> {
        Ok(self.granted.into())
    }
    async fn authorize(
        &self,
        _: &PlanGrantIntent<'_>,
    ) -> agentkit_sessions::SessionsResult<PlanAuthorization> {
        Ok(match self.deny_with.lock().unwrap().clone() {
            None => PlanAuthorization::Allowed,
            Some(reason) => PlanAuthorization::Denied(Some(reason)),
        })
    }
}

struct Fixture {
    store: SqliteStore,
    host: AgentHost,
    service: AgentSessionService<SqliteStore>,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    ask: Arc<AtomicBool>,
    gate: Arc<Gate>,
    context_revision: Arc<AtomicUsize>,
}

async fn fixture(
    tool: &'static str,
    standing: bool,
    plan: Option<Arc<dyn PlanApprovalPolicy>>,
) -> Fixture {
    fixture_with(tool, ARGS_A, tool, standing, plan).await
}

/// `guarded` is the tool name the ask-everything guard intercepts; pass a
/// non-matching name (e.g. `"other"`) to let the call through the guard
/// chain so only the durable gate's own ask remains.
async fn fixture_with(
    tool: &'static str,
    arguments_json: &'static str,
    guarded: &'static str,
    standing: bool,
    plan: Option<Arc<dyn PlanApprovalPolicy>>,
) -> Fixture {
    fixture_with_options(
        tool,
        arguments_json,
        guarded,
        standing,
        plan,
        HostOptions::default(),
    )
    .await
}

async fn fixture_with_options(
    tool: &'static str,
    arguments_json: &'static str,
    guarded: &'static str,
    standing: bool,
    plan: Option<Arc<dyn PlanApprovalPolicy>>,
    options: HostOptions,
) -> Fixture {
    fixture_shaped(
        tool,
        arguments_json,
        guarded,
        standing,
        plan,
        options,
        Shape::default(),
    )
    .await
}

/// What a fixture varies beyond the tool name: its input schema (aliases and
/// conversions need declared properties), the retired names its contributor
/// offers, the name the provider emits, and the session's classification
/// (a deferred tool is only reachable through `tool_call`).
struct Shape {
    schema: Value,
    legacy: Vec<agentkit_core::LegacyName>,
    emit: Option<&'static str>,
    classification: Option<agentkit_core::Classification>,
    /// The preview the ask-everything guard shows with its ask.
    guard_preview: Option<&'static str>,
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            schema: json!({"type": "object"}),
            legacy: vec![],
            emit: None,
            classification: None,
            guard_preview: None,
        }
    }
}

async fn fixture_shaped(
    tool: &'static str,
    arguments_json: &'static str,
    guarded: &'static str,
    standing: bool,
    plan: Option<Arc<dyn PlanApprovalPolicy>>,
    options: HostOptions,
    shape: Shape,
) -> Fixture {
    let store = SqliteStore::memory(64).unwrap();
    let runtime: SharedRuntime = Arc::new(SystemRuntime);
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(vec![]));
    let ask = Arc::new(AtomicBool::new(false));
    let context_revision = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Gate {
        armed: AtomicBool::new(false),
        entered: AtomicBool::new(false),
        release: AtomicBool::new(false),
    });

    let definition: ToolDefinition = serde_json::from_value(json!({
        "name": tool, "version": "1", "effect": "write",
        "capability": "fs.write", "description": "mutate",
        "inputSchema": shape.schema,
    }))
    .unwrap();
    let executor: Arc<dyn TaskExecutor<agentkit_store::SqliteStore>> = Arc::new(
        AgentExecutor::new(
            Arc::new(Scripted {
                requests: requests.clone(),
                ask: ask.clone(),
                tool: shape.emit.unwrap_or(tool),
                arguments_json,
            }),
            Arc::new(ToolRegistry::new()),
        )
        .with_options(AgentExecutorOptions {
            verification: options.verification.clone(),
            correction: options
                .verification
                .as_ref()
                .map(|_| CorrectionConfig::default()),
            tool_contributors: vec![Arc::new(WriterContributor {
                tool: Arc::new(Mutate {
                    definition,
                    hits: hits.clone(),
                    gate: gate.clone(),
                    context_revision: context_revision.clone(),
                }),
                legacy: shape.legacy,
            })],
            tool_guards: vec![Arc::new(AskGuard {
                tool: guarded,
                requested_mode: if plan.is_some() {
                    Some("default")
                } else {
                    None
                },
                preview: shape.guard_preview,
            })],
            standing: standing.then(|| Arc::new(KeyPolicy) as Arc<dyn StandingApprovalPolicy>),
            tool_classification: shape.classification,
            ..Default::default()
        }),
    );
    let host = AgentHost::new(
        store.clone(),
        HashMap::from([(CHAT_TURN_TASK_KIND.to_owned(), executor)]),
        runtime.clone(),
        options,
    )
    .unwrap();
    let service = AgentSessionService::new(AgentSessionServiceDeps {
        store: store.clone(),
        runtime,
        plan_approval: plan,
        wake: Some(host.wake_handle()),
    });
    host.set_session_flush_planner(Arc::new(service.clone()))
        .await;
    service
        .create_session(&CreateSessionInput {
            session_id: Some("s1".into()),
            title: None,
            profile_id: "coding".into(),
            profile_digest: None,
            reasoning_effort: None,
            content_selection: None,
            provider_id: None,
            model: Some("model".into()),
            workspace: None,
            context: None,
            skills: None,
            turn_kind: None,
            execution_mode: None,
            metadata: None,
        })
        .await
        .unwrap();
    Fixture {
        store,
        host,
        service,
        hits,
        requests,
        ask,
        gate,
        context_revision,
    }
}

impl Fixture {
    /// The ask flag must be set BEFORE the provider is consulted.
    fn set_ask(&self, ask: bool) {
        self.ask.store(ask, Ordering::SeqCst);
    }

    async fn send(&self, text: &str, id: &str) -> String {
        let result = self
            .service
            .send(
                "s1",
                &SendInput {
                    frozen_payload: None,
                    content: json!(text),
                    input_id: Some(id.into()),
                    when_busy: WhenBusy::Reject,
                    turn_id: None,
                    on_settled: None,
                },
            )
            .await
            .unwrap();
        match result {
            AgentSendResult::Turn { turn_id, .. } => turn_id,
            AgentSendResult::Queued { .. } => panic!("an idle session starts the turn"),
        }
    }

    /// `send` for any session (a fork has its own id).
    async fn send_in(&self, session: &str, text: &str, id: &str) -> String {
        let result = self
            .service
            .send(
                session,
                &SendInput {
                    frozen_payload: None,
                    content: json!(text),
                    input_id: Some(id.into()),
                    when_busy: WhenBusy::Reject,
                    turn_id: None,
                    on_settled: None,
                },
            )
            .await
            .unwrap();
        match result {
            AgentSendResult::Turn { turn_id, .. } => turn_id,
            AgentSendResult::Queued { .. } => panic!("an idle session starts the turn"),
        }
    }

    async fn pending_in(&self, session: &str, turn_id: &str) -> usize {
        self.store
            .list_inputs(AgentInputQuery {
                session_id: session.into(),
                kinds: Some(vec![AgentInputKind::HumanRequest]),
                statuses: Some(vec![AgentInputStatus::Pending]),
                target_task_id: Some(turn_id.to_owned()),
            })
            .await
            .unwrap()
            .len()
    }

    async fn status(&self, turn_id: &str) -> TaskStatus {
        self.store.get_task(turn_id).await.unwrap().unwrap().status
    }

    async fn pending(&self, turn_id: &str) -> Vec<agentkit_store::AgentInputRecord> {
        self.store
            .list_inputs(AgentInputQuery {
                session_id: "s1".into(),
                kinds: Some(vec![AgentInputKind::HumanRequest]),
                statuses: Some(vec![AgentInputStatus::Pending]),
                target_task_id: Some(turn_id.to_owned()),
            })
            .await
            .unwrap()
    }

    /// Crash residue: a run submitted, claimed and settled `failed`, leaving
    /// an admitted-without-result receipt for `call-1` of `tool` under
    /// `arguments_json`. Returns the execution id — the uncertainty
    /// generation an answer must name.
    async fn seed_uncertain(&self, run_id: &str, tool: &str, arguments_json: &str) -> String {
        let result = self
            .service
            .send(
                "s1",
                &SendInput {
                    frozen_payload: None,
                    content: json!("work"),
                    input_id: Some(format!("crash:{run_id}")),
                    when_busy: WhenBusy::Reject,
                    turn_id: None,
                    on_settled: None,
                },
            )
            .await
            .unwrap();
        let AgentSendResult::Turn { turn_id, .. } = result else {
            panic!("an idle session starts the crash fixture turn");
        };
        let run_id = turn_id.as_str();
        let claimed = self
            .store
            .claim(ClaimInput {
                owner_id: "crash".into(),
                now: now_ms(),
                ttl_ms: 600_000,
                kinds: vec![CHAT_TURN_TASK_KIND.into()],
                busy_scopes: vec![],
                max_attempts: 5,
            })
            .await
            .unwrap()
            .expect("the seeded run is queued");
        assert_eq!(claimed.task.task_id, run_id);
        let fence = claimed.lease.fence();
        let execution = agentkit_governance::execution_id(run_id, "call-1", None);
        self.store
            .admit_execution(
                fence.clone(),
                ExecutionReceiptAdmission {
                    execution_id: execution.clone(),
                    run_id: run_id.into(),
                    chat_id: "s1".into(),
                    tool_call_id: "call-1".into(),
                    tool_name: tool.into(),
                    args_sha256: args_sha256(
                        &serde_json::from_str::<Value>(arguments_json).unwrap(),
                    ),
                    ts_args_sha256: Some(ts_args_sha256(
                        &serde_json::from_str::<Value>(arguments_json).unwrap(),
                    )),
                    args_hash_provenance: agentkit_store::ArgsHashProvenance::Canonical,
                    context_sha256: "0".repeat(64),
                    attempt_id: "1".into(),
                    approval_request_id: None,
                    approval_generation: None,
                    now: now_ms(),
                },
            )
            .await
            .unwrap();
        self.store
            .bind_run(
                run_id,
                "s1",
                json!({
                    "providerId": "test",
                    "protocol": "responses",
                    "connectionId": "c1",
                    "generation": 1,
                    "chatId": "s1",
                    "branchId": "b1",
                    "model": "model",
                }),
                fence.clone(),
                now_ms(),
            )
            .await
            .unwrap();
        self.store
            .settle(SettleTask {
                fence,
                now: now_ms(),
                status: TaskStatus::Failed,
                error: Some("simulated process death".into()),
                events: vec![],
                messages: vec![],
            })
            .await
            .unwrap();
        execution
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[tokio::test]
async fn a_remembered_approval_runs_later_calls_until_revoked() {
    let f = fixture("write_file", true, None).await;
    // The provider needs `ask` on BEFORE the stream is consulted; the
    // fixture's Scripted reads the shared flag directly.
    f.set_ask(true);
    let turn = f.send("first", "t1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    let digest = args_sha256(&serde_json::from_str::<Value>(ARGS_A).unwrap());
    assert_eq!(request.content["standing"]["digest"], digest);

    f.service
        .approve(&request.input_id, "ans-1", None, Some(true))
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);

    let grants = f.service.list_approval_grants("s1").await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0]["digest"], digest);
    assert_eq!(grants[0]["grantId"], format!("grant:{}", request.input_id));
    assert!(grants[0].get("revokedAt").is_none_or(Value::is_null));

    // A later identical call runs under the grant: no park, no new request.
    f.set_ask(true);
    let turn2 = f.send("second", "t2").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn2).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 2);
    assert!(f.pending(&turn2).await.is_empty());

    // Revoked: the same call asks again.
    f.service
        .revoke_approval_grant("s1", grants[0]["grantId"].as_str().unwrap())
        .await
        .unwrap();
    let grants = f.service.list_approval_grants("s1").await.unwrap();
    assert!(grants[0]["revokedAt"].is_string(), "revocation is recorded");
    let turn3 = f.send("third", "t3").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn3).await, TaskStatus::WaitingApproval);
    assert_eq!(f.pending(&turn3).await.len(), 1);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        2,
        "the third call has not run"
    );
}

#[tokio::test]
async fn an_approved_plan_escalates_the_sessions_mode() {
    let policy = Arc::new(ModePolicy {
        tool: "submit_plan",
        granted: "default",
        deny_with: Mutex::new(None),
    });
    let f = fixture("submit_plan", false, Some(policy)).await;
    f.set_ask(true);
    let turn = f.send("plan it", "t1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(request.content["kind"], "approval");
    assert_eq!(request.content["toolName"], "submit_plan");
    assert_eq!(request.content["requestedMode"], "default");

    f.service
        .approve(&request.input_id, "ans-1", None, None)
        .await
        .unwrap();
    let execution = f
        .service
        .get_execution("s1")
        .await
        .unwrap()
        .expect("the grant is durable");
    assert_eq!(execution["mode"], "default");
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_plan_vetoed_by_the_policy_is_refused_and_never_runs() {
    let policy = Arc::new(ModePolicy {
        tool: "submit_plan",
        granted: "default",
        deny_with: Mutex::new(Some("role ceiling".into())),
    });
    let f = fixture("submit_plan", false, Some(policy)).await;
    f.set_ask(true);
    let turn = f.send("plan it", "t1").await;
    f.host.run_once().await.unwrap();
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    f.service
        .approve(&request.input_id, "ans-1", None, None)
        .await
        .unwrap();
    assert_eq!(
        f.service.get_execution("s1").await.unwrap().unwrap()["mode"],
        "ask"
    );
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        0,
        "the vetoed plan never ran"
    );
    let last = f.requests.lock().unwrap().last().unwrap().clone();
    let tool = last
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "tool")
        .expect("the veto answers the call");
    let envelope: Value =
        serde_json::from_str(tool.content.as_str().expect("envelope string")).unwrap();
    assert_eq!(envelope["data"]["errorCode"], "approval_denied");
    assert_eq!(
        envelope["data"]["errorMessage"],
        "plan_not_authorized: role ceiling"
    );
}

#[tokio::test]
async fn plan_mode_is_never_a_grantable_destination() {
    let policy = Arc::new(ModePolicy {
        tool: "submit_plan",
        granted: "plan",
        deny_with: Mutex::new(None),
    });
    let f = fixture("submit_plan", false, Some(policy)).await;
    f.set_ask(true);
    let turn = f.send("plan it", "t1").await;
    f.host.run_once().await.unwrap();
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    let error = f
        .service
        .approve(&request.input_id, "ans-1", None, None)
        .await
        .unwrap_err();
    assert_eq!(error.failure_event_code(), "invalid_input");
    // Nothing was consumed: the request still awaits a legitimate answer.
    assert_eq!(f.pending(&turn).await.len(), 1);
}

#[tokio::test]
async fn changed_arguments_are_refused_on_the_record_not_run() {
    let f = fixture("write_file", false, None).await;
    f.set_ask(true);
    let turn = f.send("first", "t1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);

    // A second request for the same call that approves DIFFERENT arguments.
    let changed = json!({"path": "b.txt"});
    f.store
        .create_input(
            CreateAgentInput {
                input_id: "hreq-mismatch".into(),
                session_id: "s1".into(),
                kind: AgentInputKind::HumanRequest,
                content: json!({
                    "kind": "approval",
                    "toolName": "write_file",
                    "argsSha256": args_sha256(&changed),
                    "prompt": "approve the other call?",
                }),
                content_hash: args_sha256(&changed),
                target_task_id: Some(turn.clone()),
                on_settled: None,
                attempt_id: Some("attempt-1".into()),
                tool_call_id: Some("call-1".into()),
                expires_at: None,
            },
            1_700_000_000_000,
        )
        .await
        .unwrap();
    f.service
        .approve("hreq-mismatch", "ans-m", None, None)
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        0,
        "a changed call never runs"
    );

    let last = f.requests.lock().unwrap().last().unwrap().clone();
    let tool = last
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "tool" && message.tool_call_id.as_deref() == Some("call-1"))
        .expect("the mismatch answers the call");
    assert_eq!(tool.content["data"]["errorCode"], "approval_mismatch");

    // The real ask is untouched: its answer is still owed.
    assert_eq!(f.pending(&turn).await.len(), 1);
}

#[tokio::test]
async fn an_uncertain_effect_parks_until_a_generation_bound_approval() {
    // Crash residue leaves `call-1` admitted without a result. The next run
    // of the SAME operation is uncertain: it never re-executes unasked, it
    // parks with a request that names the exact unresolved generation, and
    // only that answer opens the store's pending-execution gate.
    let f = fixture_with("write_file", ARGS_A, "other", false, None).await;
    let generation = f.seed_uncertain("run-old", "write_file", ARGS_A).await;

    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        0,
        "an uncertain effect is never re-executed without an answer"
    );
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(request.content["kind"], "approval");
    assert_eq!(request.content["toolName"], "write_file");
    assert_eq!(request.content["approvalGeneration"], generation);
    assert_eq!(
        request.content["argsSha256"],
        args_sha256(&json!({"path": "a.txt"}))
    );

    f.service
        .approve(&request.input_id, "ans-1", None, None)
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        1,
        "the approved re-run executed"
    );

    // The re-run's receipt completes; the crashed generation stays on the
    // record as admitted evidence — completion is earned, not overwritten.
    let receipts = f.store.list_executions_by_chat("s1".into()).await.unwrap();
    assert!(
        receipts
            .iter()
            .any(|record| record.execution_id == generation
                && record.status == ExecutionReceiptStatus::Admitted),
        "the uncertain generation remains admitted evidence"
    );
    assert!(
        receipts
            .iter()
            .any(|record| record.run_id == turn
                && record.status == ExecutionReceiptStatus::Completed),
        "the approved re-run completed on the record"
    );
}

#[tokio::test]
async fn a_later_uncertainty_requires_a_new_answer() {
    let f = fixture_with("write_file", ARGS_A, "other", false, None).await;
    let first = f.seed_uncertain("run-old", "write_file", ARGS_A).await;
    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;
    f.host.run_once().await.unwrap();
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    f.service
        .approve(&request.input_id, "ans-1", None, None)
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);

    // A second crash leaves the same operation uncertain again, under a NEW
    // generation. The answer that authorized the first re-run is spent and
    // names a different execution: it must not silently open this one.
    let second = f.seed_uncertain("run-old-2", "write_file", ARGS_A).await;
    assert_ne!(first, second);
    f.set_ask(true);
    let turn2 = f.send("mutate again", "t2").await;
    f.host.run_once().await.unwrap();
    assert_eq!(
        f.status(&turn2).await,
        TaskStatus::WaitingApproval,
        "an answered generation cannot authorize a newer uncertainty"
    );
    assert_eq!(f.hits.load(Ordering::SeqCst), 1, "still not executed");
    let request = f.pending(&turn2).await.into_iter().next().unwrap();
    assert_eq!(request.content["approvalGeneration"], second);

    f.service
        .approve(&request.input_id, "ans-2", None, None)
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn2).await, TaskStatus::Completed);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        2,
        "the new answer opened the new generation"
    );
}

/// The same run can present TWO uncertain generations for one tool-call
/// identity: the generation-N execution admitted after the human's answer
/// dies before recording its result, leaving generation N+1 unresolved.
/// Each generation must get its own request row and its own answer: the
/// answered generation-N row must not collide with (and thereby fail the
/// park of) the generation-N+1 ask, and its consumed grant must not
/// authorize the newer uncertainty.
#[tokio::test]
async fn a_second_uncertainty_in_the_same_run_needs_its_own_answer() {
    let verification_calls = Arc::new(AtomicUsize::new(0));
    let f = fixture_with_options(
        "write_file",
        ARGS_A,
        "other",
        false,
        None,
        HostOptions {
            max_attempts: 10,
            verification: Some(Arc::new(CountingVerifier(verification_calls.clone()))),
            ..Default::default()
        },
    )
    .await;
    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;

    // -- generation N: the first execution is admitted and dies before its
    // result, all under THIS run. A real attempt is pulled down mid-body
    // (process death): the receipt stays admitted and NO tool record
    // answers the call — honest crash residue, not a settled failure.
    f.gate.arm();
    let host = f.host.clone();
    let running = tokio::spawn(async move { host.run_once().await });
    let gate = f.gate.clone();
    tokio::time::timeout(std::time::Duration::from_secs(10), async move {
        while !gate.entered.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the first execution started");
    running.abort();
    let first = agentkit_governance::execution_id(&turn, "call-1", None);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        1,
        "the crashed execution entered the body exactly once"
    );
    f.store
        .recover(now_ms() + 601_000, 10, 0, RecoveryMode::Manual)
        .await
        .unwrap();
    f.service.resume("s1", &turn).await.unwrap();

    // The run re-presents the call; the unresolved generation N parks its
    // own request, which names exactly that execution.
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        1,
        "the re-presented call never runs again while its generation is unanswered"
    );
    let request_one = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(request_one.content["approvalGeneration"], first);
    f.service
        .approve(&request_one.input_id, "ans-1", None, None)
        .await
        .unwrap();

    // -- generation N+1: the approved execution is admitted and dies before
    // its result. The attempt is pulled down mid-body, so the admission
    // stays uncertain and NO tool record answers the call.
    f.gate.arm();
    let host = f.host.clone();
    let running = tokio::spawn(async move { host.run_once().await });
    let gate = f.gate.clone();
    tokio::time::timeout(std::time::Duration::from_secs(10), async move {
        while !gate.entered.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the approved execution started");
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        2,
        "the generation-N answer opened exactly one execution"
    );
    running.abort();
    let second = agentkit_governance::execution_id(&turn, "call-1", Some(&request_one.input_id));
    f.store
        .recover(now_ms() + 601_000, 10, 0, RecoveryMode::Manual)
        .await
        .unwrap();
    f.service.resume("s1", &turn).await.unwrap();

    // The SAME run must ask again — its own second row, naming the newer
    // generation. Before the identity fix this park died `park_failed`:
    // the second request reused the answered first row's id with different
    // content, and the store's idempotency gate refused the rewrite.
    let provider_requests_before = f.requests.lock().unwrap().len();
    f.host.run_once().await.unwrap();
    assert_eq!(
        f.status(&turn).await,
        TaskStatus::WaitingApproval,
        "the newer uncertainty re-parks the run for its own answer"
    );
    assert_eq!(f.requests.lock().unwrap().len(), provider_requests_before);
    assert_eq!(verification_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        2,
        "an answered generation cannot authorize a newer uncertainty"
    );
    let requests = f.pending(&turn).await;
    assert_eq!(requests.len(), 1, "the second ask is its own pending row");
    let request_two = &requests[0];
    assert_eq!(request_two.content["approvalGeneration"], second);
    assert_eq!(request_two.content["kind"], "approval");
    assert_ne!(
        request_two.input_id, request_one.input_id,
        "generation N+1 cannot collide with the answered row of generation N"
    );
    assert_ne!(
        request_two.content_hash, request_one.content_hash,
        "each generation's request hashes its own bytes"
    );
    let receipts = f.store.list_executions_by_chat("s1".into()).await.unwrap();
    assert!(
        receipts.iter().any(|record| record.execution_id == second
            && record.status == ExecutionReceiptStatus::Admitted),
        "the crashed generation remains admitted evidence"
    );

    // Only the newer generation's own answer spends a fresh grant.
    f.service
        .approve(&request_two.input_id, "ans-2", None, None)
        .await
        .unwrap();
    f.gate.release();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        3,
        "the new answer opened exactly the new generation"
    );
    let receipts = f.store.list_executions_by_chat("s1".into()).await.unwrap();
    assert!(
        receipts.iter().any(|record| record.execution_id == second
            && record.status == ExecutionReceiptStatus::Admitted),
        "the crashed generation stays on the record — completion is earned, not overwritten"
    );
    assert!(
        receipts
            .iter()
            .any(|record| record.approval_request_id.as_deref()
                == Some(request_two.input_id.as_str())
                && record.status == ExecutionReceiptStatus::Completed),
        "the second answer's grant carried the completing execution"
    );
}

/// A guard that asks on every call (the coding pack in Ask mode) asks again
/// when the approved re-run of an uncertain effect resumes. The answer that
/// names the generation still opens it exactly once: no second,
/// generation-less request is parked (an ask loop no answer could end).
#[tokio::test]
async fn an_uncertain_effect_under_an_asking_guard_runs_after_one_answer() {
    let f = fixture_with("write_file", ARGS_A, "write_file", false, None).await;
    let generation = f.seed_uncertain("run-old", "write_file", ARGS_A).await;
    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(request.content["approvalGeneration"], generation);
    let prompt = request.content["prompt"].as_str().unwrap_or_default();
    assert!(prompt.contains("its effect is unknown"), "{prompt}");

    f.service
        .approve(&request.input_id, "ans-1", None, None)
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(
        f.status(&turn).await,
        TaskStatus::Completed,
        "the guard's second ask is answered by the generation-bound yes"
    );
    assert_eq!(f.hits.load(Ordering::SeqCst), 1, "re-run exactly once");
    assert!(f.pending(&turn).await.is_empty(), "nothing asked again");
}

/// Pull the next attempt down mid-body (process death), then recover and
/// resume the run: the admitted execution stays without a result.
async fn crash_next_attempt(f: &Fixture, turn: &str, hits: usize) {
    f.gate.arm();
    let host = f.host.clone();
    let running = tokio::spawn(async move { host.run_once().await });
    let gate = f.gate.clone();
    tokio::time::timeout(std::time::Duration::from_secs(10), async move {
        while !gate.entered.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the execution started");
    running.abort();
    assert_eq!(f.hits.load(Ordering::SeqCst), hits);
    f.store
        .recover(now_ms() + 601_000, 10, 0, RecoveryMode::Manual)
        .await
        .unwrap();
    f.service.resume("s1", turn).await.unwrap();
}

/// The asking-guard variant of the same-run second uncertainty: the yes to
/// generation N opens exactly one execution although the guard asks again,
/// and when that execution dies too, the spent yes to N never opens N+1.
#[tokio::test]
async fn under_an_asking_guard_a_generation_answer_opens_only_its_generation() {
    let options = HostOptions {
        max_attempts: 10,
        ..Default::default()
    };
    let f = fixture_with_options("write_file", ARGS_A, "write_file", false, None, options).await;
    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;
    f.host.run_once().await.unwrap();
    let ordinary = f.pending(&turn).await.into_iter().next().unwrap();
    f.service
        .approve(&ordinary.input_id, "ans-0", None, None)
        .await
        .unwrap();
    crash_next_attempt(&f, &turn, 1).await;
    let first = agentkit_governance::execution_id(&turn, "call-1", Some(&ordinary.input_id));
    f.host.run_once().await.unwrap();
    let request_n = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(request_n.content["approvalGeneration"], first);
    f.service
        .approve(&request_n.input_id, "ans-1", None, None)
        .await
        .unwrap();
    // The guard asks again on resume; the yes to N still opens N, once.
    crash_next_attempt(&f, &turn, 2).await;
    let second = agentkit_governance::execution_id(&turn, "call-1", Some(&request_n.input_id));
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    assert_eq!(f.hits.load(Ordering::SeqCst), 2, "N's yes never opens N+1");
    let request_next = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(request_next.content["approvalGeneration"], second);
    f.service
        .approve(&request_next.input_id, "ans-2", None, None)
        .await
        .unwrap();
    f.gate.release();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 3);
    assert!(f.pending(&turn).await.is_empty());
}

/// What a `memory_forget`-like guard shows the owner with its ask.
const FORGET_PREVIEW: &str = "Forget this memory?\n[user] the door code is 4711 (m_1a2b)";
const UNCERTAIN_LINE: &str =
    "The previous run of write_file was admitted without a recorded result; its effect is unknown.";

async fn previewing_fixture(options: HostOptions) -> Fixture {
    let shape = Shape {
        guard_preview: Some(FORGET_PREVIEW),
        ..Shape::default()
    };
    fixture_shaped(
        "write_file",
        ARGS_A,
        "write_file",
        false,
        None,
        options,
        shape,
    )
    .await
}

/// The uncertainty card leads with the uncertainty and shows what the
/// guard asked below it: its one yes answers both asks, so the owner sees
/// both before answering — never a hidden record behind a re-run card.
#[tokio::test]
async fn the_uncertainty_card_shows_what_the_other_guards_asked() {
    let f = previewing_fixture(HostOptions::default()).await;
    let generation = f.seed_uncertain("run-old", "write_file", ARGS_A).await;
    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;
    f.host.run_once().await.unwrap();
    let card = f.pending(&turn).await.remove(0);
    assert_eq!(card.content["approvalGeneration"], generation);
    let prompt = card.content["prompt"].as_str().unwrap_or_default();
    assert!(prompt.starts_with(UNCERTAIN_LINE), "{prompt}");
    let shown = prompt
        .find(FORGET_PREVIEW)
        .expect("the guard's preview is on the card");
    assert!(
        shown > UNCERTAIN_LINE.len(),
        "below the uncertainty: {prompt}"
    );
    assert_eq!(card.content["cardKind"], "uncertain");

    f.service
        .approve(&card.input_id, "ans-1", None, None)
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 1, "re-run exactly once");
    assert!(f.pending(&turn).await.is_empty(), "nothing asked again");
}

/// A card parked by the release before the uncertainty card existed: the
/// guard's preview was the prompt and the generation rode along unseen.
/// Its yes never re-runs the uncertain effect; the call asks again on the
/// uncertainty card instead.
#[tokio::test]
async fn a_yes_on_a_card_that_hid_the_uncertainty_never_reruns_it() {
    let f = previewing_fixture(HostOptions::default()).await;
    let generation = f.seed_uncertain("run-old", "write_file", ARGS_A).await;
    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;
    f.host.run_once().await.unwrap();
    let card = f.pending(&turn).await.remove(0);
    let mut legacy = card.content.clone();
    legacy.as_object_mut().unwrap().remove("cardKind");
    legacy["prompt"] = FORGET_PREVIEW.into();
    assert_eq!(legacy["approvalGeneration"], generation);
    f.store
        .create_input(
            CreateAgentInput {
                input_id: format!("hreq:{turn}:call-1:{generation}"),
                session_id: "s1".into(),
                kind: AgentInputKind::HumanRequest,
                content: legacy,
                content_hash: "legacy-card".into(),
                target_task_id: Some(turn.clone()),
                on_settled: None,
                attempt_id: card.attempt_id.clone(),
                tool_call_id: Some("call-1".into()),
                expires_at: None,
            },
            1_700_000_000_001,
        )
        .await
        .unwrap();
    f.service
        .approve(
            &format!("hreq:{turn}:call-1:{generation}"),
            "ans-old",
            None,
            None,
        )
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        0,
        "the hidden uncertainty never re-ran"
    );
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    let pending = f.pending(&turn).await;
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(
        pending[0].input_id, card.input_id,
        "asked on the uncertainty card"
    );
    assert_eq!(pending[0].content["cardKind"], "uncertain");
}

/// The same in production order, end to end: the run's approved execution
/// dies, the release before uncertainty cards parked and the owner answered
/// a card that hid the uncertainty, then this release resumes the run. That
/// answer opens nothing; the uncertainty card's own yes runs the call once.
#[tokio::test]
async fn after_a_hidden_uncertainty_answer_the_uncertainty_card_runs_the_call_once() {
    let f = previewing_fixture(HostOptions {
        max_attempts: 10,
        ..Default::default()
    })
    .await;
    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;
    f.host.run_once().await.unwrap();
    let ordinary = f.pending(&turn).await.remove(0);
    f.service
        .approve(&ordinary.input_id, "ans-0", None, None)
        .await
        .unwrap();
    crash_next_attempt(&f, &turn, 1).await;
    let generation = agentkit_governance::execution_id(&turn, "call-1", Some(&ordinary.input_id));
    // The older release's card: the guard's preview, the generation unseen,
    // its id `hreq:<run>:<call>:<generation>`; answered before this resume.
    let legacy_id = format!("hreq:{turn}:call-1:{generation}");
    let mut legacy = ordinary.content.clone();
    legacy["approvalGeneration"] = generation.clone().into();
    f.store
        .create_input(
            CreateAgentInput {
                input_id: legacy_id.clone(),
                session_id: "s1".into(),
                kind: AgentInputKind::HumanRequest,
                content: legacy,
                content_hash: "legacy-card".into(),
                target_task_id: Some(turn.clone()),
                on_settled: None,
                attempt_id: ordinary.attempt_id.clone(),
                tool_call_id: Some("call-1".into()),
                expires_at: None,
            },
            1_700_000_000_001,
        )
        .await
        .unwrap();
    f.store
        .transition_input(
            legacy_id.clone(),
            vec![AgentInputStatus::Pending],
            AgentInputStatus::Answered,
            agentkit_store::AgentInputPatch {
                applied_task_id: None,
                applied_message_id: Some("approval:ans-old".into()),
                answer_id: Some("ans-old".into()),
            },
            1_700_000_000_002,
        )
        .await
        .unwrap();
    f.gate.release();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        1,
        "the hidden answer opened nothing"
    );
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    let card = f.pending(&turn).await.remove(0);
    assert_ne!(card.input_id, legacy_id);
    assert_eq!(card.content["approvalGeneration"], generation);
    assert_eq!(card.content["cardKind"], "uncertain");
    let prompt = card.content["prompt"].as_str().unwrap_or_default();
    assert!(
        prompt.starts_with(UNCERTAIN_LINE) && prompt.contains(FORGET_PREVIEW),
        "{prompt}"
    );

    f.service
        .approve(&card.input_id, "ans-1", None, None)
        .await
        .unwrap();
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 2, "one yes, one dispatch");
    assert!(f.pending(&turn).await.is_empty());
}

/// A plan tool's uncertain re-run is not a plan approval: the card asks for
/// no mode, and its yes leaves the session's execution mode as it was.
#[tokio::test]
async fn an_uncertainty_card_never_escalates_the_session_mode() {
    let policy = Arc::new(ModePolicy {
        tool: "submit_plan",
        granted: "default",
        deny_with: Mutex::new(None),
    });
    let f = fixture("submit_plan", false, Some(policy)).await;
    f.seed_uncertain("run-old", "submit_plan", ARGS_A).await;
    let before = f.service.get_execution("s1").await.unwrap();
    f.set_ask(true);
    let turn = f.send("plan it", "t1").await;
    f.host.run_once().await.unwrap();
    let card = f.pending(&turn).await.remove(0);
    f.service
        .approve(&card.input_id, "ans-1", None, None)
        .await
        .unwrap();
    assert_eq!(
        f.service.get_execution("s1").await.unwrap(),
        before,
        "the re-run answer escalated nothing"
    );
    assert!(card.content.get("requestedMode").is_none(), "{card:?}");
    assert_eq!(card.content["cardKind"], "uncertain");
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);
}

/// The error code of the tool record that answers `call_id` in `turn`.
async fn tool_error_code(f: &Fixture, turn: &str, call_id: &str) -> Value {
    let record = f
        .store
        .messages("s1", true)
        .await
        .unwrap()
        .into_iter()
        .rfind(|message| {
            message.role == "tool"
                && message.tool_call_id.as_deref() == Some(call_id)
                && message.run_id.as_deref() == Some(turn)
        })
        .expect("a tool record answers the call");
    let envelope = match &record.content {
        Value::String(text) => serde_json::from_str(text).unwrap(),
        other => other.clone(),
    };
    envelope["data"]["errorCode"].clone()
}

/// An other-run uncertainty N, and the approved re-run of N (E1) dies too:
/// one answer names one generation, so no answer can open both. The call
/// ends with the uncertain refusal instead of parking on an ask no answer
/// can lift (it used to re-park on N's answered row: waiting, nothing
/// pending, forever).
async fn two_live_generations_end_the_call(guarded: &'static str) {
    let options = HostOptions {
        max_attempts: 10,
        ..Default::default()
    };
    let f = fixture_with_options("write_file", ARGS_A, guarded, false, None, options).await;
    let other_run = f.seed_uncertain("run-old", "write_file", ARGS_A).await;
    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;
    f.host.run_once().await.unwrap();
    let card = f.pending(&turn).await.remove(0);
    assert_eq!(card.content["approvalGeneration"], other_run);
    f.service
        .approve(&card.input_id, "ans-1", None, None)
        .await
        .unwrap();
    crash_next_attempt(&f, &turn, 1).await;
    f.gate.release();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(
        f.status(&turn).await,
        TaskStatus::Completed,
        "never a stall"
    );
    assert!(
        f.pending(&turn).await.is_empty(),
        "no ask no answer could lift"
    );
    assert_eq!(f.hits.load(Ordering::SeqCst), 1, "one yes, one dispatch");
    assert_eq!(
        tool_error_code(&f, &turn, "call-1").await,
        "tool_result_uncertain"
    );
}

#[tokio::test]
async fn two_live_generations_end_the_call_under_an_asking_guard() {
    two_live_generations_end_the_call("write_file").await;
}

#[tokio::test]
async fn two_live_generations_end_the_call_without_a_guard_ask() {
    two_live_generations_end_the_call("other").await;
}

/// The tool records of one run that answer a given call.
async fn tool_records(store: &SqliteStore, turn: &str, call_id: &str) -> Vec<String> {
    store
        .messages("s1", true)
        .await
        .unwrap()
        .into_iter()
        .filter(|message| {
            message.role == "tool"
                && message.tool_call_id.as_deref() == Some(call_id)
                && message.run_id.as_deref() == Some(turn)
        })
        .map(|message| message.id)
        .collect()
}

/// One tool-call identity can hold TWO answered asks: the approval for
/// generation N, and a fresh one for generation N+1 after the approved
/// execution died mid-body. Resolving per ANSWERED REQUEST dispatched the call
/// once per answer — the durable receipt replayed the single effect, but the
/// run still wrote one tool record and one outcome event PER ANSWER, and the
/// next provider request carried the same result twice. One declaration now
/// resolves to exactly one resumed call, authorized by the newest eligible
/// grant.
#[tokio::test]
async fn two_answered_asks_for_one_call_resume_it_exactly_once() {
    let f = fixture_with_options(
        "write_file",
        ARGS_A,
        "other",
        false,
        None,
        HostOptions {
            max_attempts: 10,
            ..Default::default()
        },
    )
    .await;
    f.set_ask(true);
    let turn = f.send("mutate it", "t1").await;

    // -- generation N: admitted, pulled down mid-body. Admitted-without-result
    // residue, and no tool record answers the call.
    f.gate.arm();
    let host = f.host.clone();
    let running = tokio::spawn(async move { host.run_once().await });
    let gate = f.gate.clone();
    tokio::time::timeout(std::time::Duration::from_secs(10), async move {
        while !gate.entered.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the first execution started");
    running.abort();
    let first = agentkit_governance::execution_id(&turn, "call-1", None);
    f.store
        .recover(now_ms() + 601_000, 10, 0, RecoveryMode::Manual)
        .await
        .unwrap();
    f.service.resume("s1", &turn).await.unwrap();
    f.host.run_once().await.unwrap();
    let request_one = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(request_one.content["approvalGeneration"], first);
    f.service
        .approve(&request_one.input_id, "ans-1", None, None)
        .await
        .unwrap();

    // -- generation N+1: the approved execution is admitted and dies the same
    // way, so its own ask gets its own answer.
    f.gate.arm();
    let host = f.host.clone();
    let running = tokio::spawn(async move { host.run_once().await });
    let gate = f.gate.clone();
    tokio::time::timeout(std::time::Duration::from_secs(10), async move {
        while !gate.entered.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the approved execution started");
    running.abort();
    let second = agentkit_governance::execution_id(&turn, "call-1", Some(&request_one.input_id));
    f.store
        .recover(now_ms() + 601_000, 10, 0, RecoveryMode::Manual)
        .await
        .unwrap();
    f.service.resume("s1", &turn).await.unwrap();
    f.host.run_once().await.unwrap();
    let request_two = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(request_two.content["approvalGeneration"], second);
    f.service
        .approve(&request_two.input_id, "ans-2", None, None)
        .await
        .unwrap();

    // The state the resume must resolve: TWO answered asks naming ONE declared
    // call, with nothing answering it yet.
    let answered = f
        .store
        .list_inputs(AgentInputQuery {
            session_id: "s1".into(),
            kinds: Some(vec![AgentInputKind::HumanRequest]),
            statuses: Some(vec![AgentInputStatus::Answered]),
            target_task_id: Some(turn.clone()),
        })
        .await
        .unwrap();
    assert_eq!(answered.len(), 2, "the run holds two answered asks");
    assert!(
        answered
            .iter()
            .all(|record| record.tool_call_id.as_deref() == Some("call-1")),
        "both asks name the same call identity"
    );
    assert_eq!(
        tool_records(&f.store, &turn, "call-1").await.len(),
        0,
        "crash residue leaves the call unanswered"
    );

    // The newer answer opens exactly one execution.
    let before = f.hits.load(Ordering::SeqCst);
    f.gate.release();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        before + 1,
        "one execution ran, never one per answer"
    );

    let records = tool_records(&f.store, &turn, "call-1").await;
    assert_eq!(
        records.len(),
        1,
        "one declaration, one tool record: {records:?}"
    );
    let log = f
        .store
        .events_after_number(&turn, None, 10_000)
        .await
        .unwrap();
    let outcomes = log
        .iter()
        .filter(|record| {
            matches!(
                record.event["type"].as_str(),
                Some("run.tool.succeeded") | Some("run.tool.failed")
            ) && record.event["data"]["toolCallId"] == "call-1"
        })
        .count();
    assert_eq!(outcomes, 1, "exactly one outcome event for the call");
    // The provider request after the resume carries the RESULT once. The
    // crashed generations' declarations also appear, reconciled as `uncertain
    // side effect` notices (ADR 0020) — those are not results, and a second
    // RESULT would mean the call had been dispatched twice.
    let results = f
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            request
                .messages
                .iter()
                .filter(|message| {
                    message.role == "tool"
                        && message.tool_call_id.as_deref() == Some("call-1")
                        && !message
                            .content
                            .to_string()
                            .contains("tool_effect_uncertain")
                })
                .count()
        })
        .max()
        .unwrap_or_default();
    assert_eq!(
        results, 1,
        "the provider request after the resume carries the result once"
    );
}

#[tokio::test]
async fn approvals_survive_every_javascript_number_spelling() {
    // One JavaScript-semantic parser at every digest site: what the
    // dispatch hashed must be what the resume re-derives, or an unchanged
    // call is refused as `approval_mismatch` — the `1.0` defect.
    for arguments_json in [
        "{\"timeoutSec\":1.0}",
        "{\"z\":-0}",
        "{\"e\":1e2}",
        "{\"big\":1e400}",
        "{\"tiny\":5e-324}",
        "{\"2\":\"b\",\"1\":\"a\",\"x\":{}}",
        "{\"😀key\":true,\"e\u{0301}\":1.0}",
    ] {
        let f = fixture_with("write_file", arguments_json, "write_file", false, None).await;
        f.set_ask(true);
        let turn = f.send("numeric", "t1").await;
        f.host.run_once().await.unwrap();
        assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
        let request = f.pending(&turn).await.into_iter().next().unwrap();
        f.service
            .approve(&request.input_id, "ans-1", None, None)
            .await
            .unwrap();
        f.set_ask(false);
        f.host.run_once().await.unwrap();
        assert_eq!(
            f.status(&turn).await,
            TaskStatus::Completed,
            "{arguments_json}"
        );
        assert_eq!(
            f.hits.load(Ordering::SeqCst),
            1,
            "{arguments_json} is the operation the human approved, unchanged"
        );
    }
}

/// A plan-grant policy with a switch: reachable (`down` false) it grants
/// `granted`, unreachable it errors on both calls and counts every
/// consultation so a test can prove a denial never asks it.
struct WatchPolicy {
    tool: &'static str,
    granted: &'static str,
    down: AtomicBool,
    consulted: AtomicUsize,
}

impl WatchPolicy {
    fn new(tool: &'static str, granted: &'static str, down: bool) -> Self {
        Self {
            tool,
            granted,
            down: AtomicBool::new(down),
            consulted: AtomicUsize::new(0),
        }
    }
    fn unavailable(&self) -> agentkit_sessions::SessionsResult<()> {
        self.consulted.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            return Err(agentkit_sessions::SessionsError::ContentAuthorityCallback(
                "the grant service is down".into(),
            ));
        }
        Ok(())
    }
    fn count(&self) -> usize {
        self.consulted.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PlanApprovalPolicy for WatchPolicy {
    fn tool_names(&self) -> Vec<String> {
        vec![self.tool.into()]
    }
    async fn granted_mode(&self, _: &str) -> agentkit_sessions::SessionsResult<String> {
        self.unavailable()?;
        Ok(self.granted.into())
    }
    async fn authorize(
        &self,
        _: &PlanGrantIntent<'_>,
    ) -> agentkit_sessions::SessionsResult<PlanAuthorization> {
        self.unavailable()?;
        Ok(PlanAuthorization::Allowed)
    }
}

/// The denial half of a plan request is the human's own decision: it must
/// persist — note included — with the grant service unreachable. Consulting
/// the escalation policy for a denial turns "no" into an error, which leaves
/// the request pending and the parked turn waiting forever.
#[tokio::test]
async fn a_denied_plan_request_is_recorded_with_the_grant_policy_down() {
    let policy = Arc::new(WatchPolicy::new("submit_plan", "default", true));
    let f = fixture("submit_plan", false, Some(policy.clone())).await;
    f.set_ask(true);
    let turn = f.send("plan it", "t1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(request.content["toolName"], "submit_plan");

    let receipt = f
        .service
        .deny(&request.input_id, "ans-1", Some("not from this plan"))
        .await
        .expect("a denial never depends on the grant service");
    assert!(!receipt.duplicate);
    assert_eq!(
        policy.count(),
        0,
        "a denial is not an escalation: neither granted_mode nor authorize ran"
    );

    // The request is answered, durably, with the human's note.
    assert!(f.pending(&turn).await.is_empty());
    let answered = f
        .store
        .get_input(request.input_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answered.status, AgentInputStatus::Answered);
    assert_eq!(answered.answer_id.as_deref(), Some("ans-1"));
    let answer_record_id = answered.applied_message_id.clone().unwrap_or_default();
    let record = f
        .store
        .messages("s1", false)
        .await
        .unwrap()
        .into_iter()
        .find(|message| message.id == answer_record_id)
        .expect("the answer appended its tool record");
    let envelope: Value =
        serde_json::from_str(record.content.as_str().unwrap()).expect("an answer envelope");
    assert_eq!(envelope["data"]["errorCode"], "approval_denied");
    assert_eq!(envelope["data"]["errorMessage"], "not from this plan");

    // The turn is re-admitted: nothing awaits an answer any more, and the
    // denied call never runs.
    assert_eq!(f.status(&turn).await, TaskStatus::Queued);
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 0, "a denial is final");
}

/// Fail-closed stays fail-closed: an APPROVAL still needs the grant policy,
/// so with it down the answer is refused and the request keeps awaiting a
/// legitimate decision.
#[tokio::test]
async fn an_approved_plan_request_still_refuses_a_down_grant_policy() {
    let policy = Arc::new(WatchPolicy::new("submit_plan", "default", true));
    let f = fixture("submit_plan", false, Some(policy.clone())).await;
    f.set_ask(true);
    let turn = f.send("plan it", "t1").await;
    f.host.run_once().await.unwrap();
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    let error = f
        .service
        .approve(&request.input_id, "ans-1", None, None)
        .await
        .unwrap_err();
    assert_eq!(error.failure_event_code(), "invalid_input");
    assert!(policy.count() > 0, "an approval does consult the policy");
    assert_eq!(
        f.pending(&turn).await.len(),
        1,
        "the request still awaits a decision"
    );
    assert_eq!(
        f.service.get_execution("s1").await.unwrap().unwrap()["mode"],
        "ask"
    );
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
}

/// A replayed or stale answer is an observation: it never re-spends the
/// one-shot grant and never depends on the grant policy still being
/// reachable.
#[tokio::test]
async fn a_replayed_plan_answer_never_consults_the_grant_policy() {
    let policy = Arc::new(WatchPolicy::new("submit_plan", "default", false));
    let f = fixture("submit_plan", false, Some(policy.clone())).await;
    f.set_ask(true);
    let turn = f.send("plan it", "t1").await;
    f.host.run_once().await.unwrap();
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    f.service
        .approve(&request.input_id, "ans-1", None, None)
        .await
        .unwrap();
    let before = policy.count();
    assert!(before > 0, "the answer itself consulted the policy");

    policy.down.store(true, Ordering::SeqCst);
    let replay = f
        .service
        .answer(&AnswerInput {
            request_id: request.input_id.clone(),
            answer_id: "ans-1".into(),
            response: json!({"decision": "approve"}),
        })
        .await
        .expect("a replay is an observation, not a new grant");
    assert!(replay.duplicate);
    assert_eq!(
        policy.count(),
        before,
        "the replay consulted the policy not at all"
    );
}

#[tokio::test]
async fn changed_effect_context_cannot_spend_an_approval() {
    let f = fixture("write_file", false, None).await;
    f.set_ask(true);
    let turn = f.send("first", "t1").await;
    f.host.run_once().await.unwrap();
    let request = f.pending(&turn).await.remove(0);
    assert!(
        request.content["contextSha256"]
            .as_str()
            .is_some_and(|hash| hash.len() == 64)
    );
    f.service
        .approve(&request.input_id, "answer", None, None)
        .await
        .unwrap();
    f.context_revision.store(1, Ordering::SeqCst);
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.hits.load(Ordering::SeqCst), 0);
    assert!(
        f.store
            .list_executions_by_chat("s1".into())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn legacy_uncertainty_generation_approval_still_recovers() {
    let f = fixture_with("write_file", ARGS_A, "other", false, None).await;
    let generation = f.seed_uncertain("run-old", "write_file", ARGS_A).await;
    f.set_ask(true);
    let turn = f.send("mutate", "t1").await;
    f.host.run_once().await.unwrap();
    let current = f.pending(&turn).await.remove(0);
    let mut legacy = current.content.clone();
    legacy.as_object_mut().unwrap().remove("approvalGeneration");
    legacy.as_object_mut().unwrap().remove("contextSha256");
    legacy["uncertaintyGeneration"] = generation.into();
    f.store
        .create_input(
            CreateAgentInput {
                input_id: "legacy-approval".into(),
                session_id: "s1".into(),
                kind: AgentInputKind::HumanRequest,
                content: legacy,
                content_hash: "legacy".into(),
                target_task_id: Some(turn.clone()),
                on_settled: None,
                attempt_id: current.attempt_id,
                tool_call_id: Some("call-1".into()),
                expires_at: None,
            },
            1_700_000_000_001,
        )
        .await
        .unwrap();
    f.service
        .approve("legacy-approval", "legacy-answer", None, None)
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);
}

fn editor_shape(
    emit: &'static str,
    classification: Option<agentkit_core::Classification>,
) -> Shape {
    Shape {
        schema: json!({"type": "object", "properties": {
            "file_path": {"type": "string"}, "command": {"type": "string"},
            "limit": {"type": "integer"}}}),
        legacy: vec![agentkit_core::LegacyName {
            old: "old_edit".into(),
            new: Some("edit_file".into()),
            teach: "Use edit_file.".into(),
        }],
        emit: Some(emit),
        classification,
        guard_preview: None,
    }
}

/// The ask and the resume must hash the same canonical call: the approval
/// is raised for the prepared call (alias `path` and `cmd`, text `limit`,
/// retired name), so the stored declaration must carry that identity or the
/// resume would refuse what the human approved.
async fn approve_and_resume(arguments_json: &'static str, shape: Shape, canonical: Value) {
    let f = fixture_shaped(
        "edit_file",
        arguments_json,
        "edit_file",
        false,
        None,
        HostOptions::default(),
        shape,
    )
    .await;
    f.set_ask(true);
    let turn = f.send("edit", "t1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    assert_eq!(
        request.content["argsSha256"],
        json!(args_sha256(&canonical))
    );
    f.service
        .approve(&request.input_id, "ans-1", None, None)
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(
        f.hits.load(Ordering::SeqCst),
        1,
        "the approved call ran once"
    );
    assert!(
        f.store
            .messages("s1", true)
            .await
            .unwrap()
            .iter()
            .all(|message| !message.id.starts_with("approval-mismatch:")),
        "no approval mismatch on the record"
    );
}

#[tokio::test]
async fn approval_resumes_an_aliased_converted_legacy_named_call() {
    approve_and_resume(
        r#"{"path":"a.txt","cmd":"x","limit":"5"}"#,
        editor_shape("old_edit", None),
        json!({"file_path": "a.txt", "command": "x", "limit": 5}),
    )
    .await;
}

#[tokio::test]
async fn approval_resumes_an_indirect_tool_call_with_the_canonical_inner_call() {
    let deferred = agentkit_core::Classification {
        direct: agentkit_core::DirectSet::names(Vec::<String>::new()),
        max_tokens: 0,
        max_definitions: 0,
        ..agentkit_core::Classification::default()
    };
    approve_and_resume(
        r#"{"name":"old_edit","arguments":{"path":"a.txt","cmd":"x","limit":"5"}}"#,
        editor_shape("tool_call", Some(deferred)),
        json!({"file_path": "a.txt", "command": "x", "limit": 5}),
    )
    .await;
}

#[tokio::test]
async fn a_fork_inherits_a_remembered_approval_only_from_after_the_grant() {
    let f = fixture("write_file", true, None).await;
    f.set_ask(true);
    let turn = f.send("first", "t1").await;
    f.host.run_once().await.unwrap();
    let request = f.pending(&turn).await.into_iter().next().unwrap();
    f.service
        .approve(&request.input_id, "ans-1", None, Some(true))
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);

    // The grant is anchored on the branch it was made on.
    let grants = f.service.list_approval_grants("s1").await.unwrap();
    let anchor = grants[0]["anchorMessageId"].as_str().unwrap().to_owned();
    assert_eq!(grants[0]["active"], json!(true));
    let path = f.store.messages("s1", false).await.unwrap();
    let anchor_depth = path.iter().find(|m| m.id == anchor).unwrap().depth;
    let before = path.iter().find(|m| m.depth < anchor_depth).unwrap();
    let after = path.iter().max_by_key(|m| m.depth).unwrap();

    // A fork from before the grant does not carry it: the call asks again.
    let early = f.service.fork("s1", &before.id).await.unwrap().session_id;
    assert!(
        f.service
            .list_approval_grants(&early)
            .await
            .unwrap()
            .is_empty()
    );
    f.set_ask(true);
    let early_turn = f.send_in(&early, "again", "e1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&early_turn).await, TaskStatus::WaitingApproval);
    assert_eq!(f.pending_in(&early, &early_turn).await, 1);
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);

    // A fork from after it inherits the grant with provenance, and runs.
    let late = f.service.fork("s1", &after.id).await.unwrap().session_id;
    let inherited = f.service.list_approval_grants(&late).await.unwrap();
    assert_eq!(inherited.len(), 1);
    assert_eq!(inherited[0]["grantId"], grants[0]["grantId"]);
    assert_eq!(inherited[0]["inheritedFrom"]["sessionId"], json!("s1"));
    assert_eq!(
        inherited[0]["inheritedFrom"]["grantId"],
        grants[0]["grantId"]
    );
    assert_eq!(inherited[0]["active"], json!(true));
    let late_turn = f.send_in(&late, "again", "l1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&late_turn).await, TaskStatus::Completed);
    assert_eq!(f.pending_in(&late, &late_turn).await, 0);
    assert_eq!(f.hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn remember_is_skipped_when_the_request_turn_left_the_active_path() {
    let f = fixture("write_file", true, None).await;
    f.set_ask(true);
    let turn = f.send("first", "t1").await;
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::WaitingApproval);
    let request = f.pending(&turn).await.into_iter().next().unwrap();

    // Rewind while the approval is pending: another root becomes the branch.
    f.store
        .append_message(
            agentkit_store::MessageInput {
                chat_id: "s1".into(),
                role: "user".into(),
                content: json!("elsewhere"),
                activate: true,
                explicit_root: true,
                metadata: json!({}),
                ..Default::default()
            },
            None,
            now_ms(),
        )
        .await
        .unwrap();

    // The one-time approval still runs the call once; nothing is remembered.
    f.service
        .approve(&request.input_id, "ans-1", None, Some(true))
        .await
        .unwrap();
    f.set_ask(false);
    f.host.run_once().await.unwrap();
    assert_eq!(f.status(&turn).await, TaskStatus::Completed);
    assert_eq!(f.hits.load(Ordering::SeqCst), 1);
    assert!(
        f.service
            .list_approval_grants("s1")
            .await
            .unwrap()
            .is_empty()
    );
}
