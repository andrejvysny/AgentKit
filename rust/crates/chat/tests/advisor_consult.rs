//! Advisor consult through the chat executor (ADR 0042): a turn whose payload
//! freezes an `advisor` object offers the tool, teaches it in the system
//! text, answers a call through the advisor's own provider, and records the
//! advisor's usage under that provider.
use agentkit_chat::*;
use agentkit_core::{
    ChatProvider, ChatRequest, ProviderEvent, ProviderStream, ToolCall, ToolRegistry,
};
use agentkit_engine::{SystemRuntime, TaskExecutor};
use agentkit_store::{MessageInput, SqliteStore, SubmitTask, TaskStatus};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

/// The executor: first asks the advisor, then answers.
struct Executor {
    requests: Arc<Mutex<Vec<ChatRequest>>>,
}
#[async_trait]
impl ChatProvider for Executor {
    fn id(&self) -> &str {
        "local"
    }
    fn stream_chat(&self, input: ChatRequest, _: CancellationToken) -> ProviderStream {
        let first = self.requests.lock().unwrap().is_empty();
        self.requests.lock().unwrap().push(input);
        let event = if first {
            ProviderEvent::Completed {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "adv".into(),
                    name: "advisor".into(),
                    arguments_json: r#"{"question":"which file?"}"#.into(),
                }],
                finish_reason: "tool_calls".into(),
            }
        } else {
            ProviderEvent::Completed {
                content: "done".into(),
                tool_calls: vec![],
                finish_reason: "stop".into(),
            }
        };
        Box::pin(futures::stream::iter(vec![
            Ok(ProviderEvent::Started),
            Ok(event),
        ]))
    }
}

/// The advisor's provider: answers with advice and reports usage.
struct Cloud {
    requests: Arc<Mutex<Vec<ChatRequest>>>,
}
#[async_trait]
impl ChatProvider for Cloud {
    fn id(&self) -> &str {
        "cloud"
    }
    fn stream_chat(&self, input: ChatRequest, _: CancellationToken) -> ProviderStream {
        self.requests.lock().unwrap().push(input);
        Box::pin(futures::stream::iter(vec![
            Ok(ProviderEvent::Started),
            Ok(ProviderEvent::Usage(
                json!({"callId":"cloud-1","attempt":1,"model":"big",
                "promptTokens":900,"completionTokens":40,"source":"response","finalForCall":true}),
            )),
            Ok(ProviderEvent::Completed {
                content: "Open src/lib.rs first.".into(),
                tool_calls: vec![],
                finish_reason: "stop".into(),
            }),
        ]))
    }
}

struct Meter {
    authorized: Mutex<Vec<Value>>,
    recorded: Mutex<Vec<Value>>,
}
#[async_trait]
impl UsageAuthorizer for Meter {
    async fn authorize(&self, _: &str, input: &Value) -> ChatResult<()> {
        self.authorized.lock().unwrap().push(input.clone());
        Ok(())
    }
    async fn record(&self, usage: &Value) -> ChatResult<()> {
        self.recorded.lock().unwrap().push(usage.clone());
        Ok(())
    }
}

struct Setup {
    store: SqliteStore,
    host: AgentHost,
    executor: Arc<Mutex<Vec<ChatRequest>>>,
    cloud: Arc<Mutex<Vec<ChatRequest>>>,
    meter: Arc<Meter>,
}

async fn setup() -> Setup {
    let store = SqliteStore::memory(64).unwrap();
    store.create_chat("chat", None, json!({}), 0).await.unwrap();
    let executor = Arc::new(Mutex::new(vec![]));
    let cloud = Arc::new(Mutex::new(vec![]));
    let meter = Arc::new(Meter {
        authorized: Mutex::new(vec![]),
        recorded: Mutex::new(vec![]),
    });
    let providers = ProviderRegistry::new([Arc::new(Cloud {
        requests: cloud.clone(),
    }) as Arc<dyn ChatProvider>]);
    let agent: Arc<dyn TaskExecutor<SqliteStore>> = Arc::new(
        AgentExecutor::new(
            Arc::new(Executor {
                requests: executor.clone(),
            }),
            Arc::new(ToolRegistry::new()),
        )
        .with_options(AgentExecutorOptions {
            providers: Some(Arc::new(providers)),
            usage: Some(meter.clone()),
            ..Default::default()
        }),
    );
    let host = AgentHost::new(
        store.clone(),
        HashMap::from([("chat.turn".into(), agent)]),
        Arc::new(SystemRuntime),
        HostOptions::default(),
    )
    .unwrap();
    Setup {
        store,
        host,
        executor,
        cloud,
        meter,
    }
}

async fn turn(setup: &Setup, advisor: Value) {
    let task = SubmitTask {
        task_id: "t1".into(),
        kind: "chat.turn".into(),
        scope_id: "chat".into(),
        payload: json!({"chatId":"chat","model":"small","assistantMessageId":"t1_assistant",
            "advisor": advisor}),
        priority: 0,
        now: 0,
        available_at: None,
        depends_on: vec![],
        parent_task_id: None,
        exclusive_scope: true,
    };
    setup
        .store
        .submit_turn(
            task,
            vec![
                MessageInput {
                    id: Some("t1_user".into()),
                    chat_id: "chat".into(),
                    content: "fix the bug".into(),
                    ..Default::default()
                },
                MessageInput {
                    id: Some("t1_assistant".into()),
                    chat_id: "chat".into(),
                    run_id: Some("t1".into()),
                    role: "assistant".into(),
                    metadata: json!({"placeholder":true}),
                    ..Default::default()
                },
            ],
        )
        .await
        .unwrap();
    setup.host.run_once().await.unwrap();
}

#[tokio::test]
async fn a_frozen_advisor_answers_through_its_own_provider() {
    let setup = setup().await;
    turn(
        &setup,
        json!({"model":"big","providerId":"cloud","maxOutputTokens":2048}),
    )
    .await;
    assert_eq!(
        setup.store.get_task("t1").await.unwrap().unwrap().status,
        TaskStatus::Completed
    );
    let executor = setup.executor.lock().unwrap();
    let first = &executor[0];
    assert!(first.tools.iter().any(|tool| tool.name == "advisor"));
    let system = first
        .messages
        .iter()
        .filter(|message| message.role == "system")
        .map(|message| message.content.as_str().unwrap_or_default().to_owned())
        .collect::<String>();
    assert!(system.contains("# Advisor"));
    // The second executor request carries the advice as the tool result.
    let advice = executor[1]
        .messages
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("adv"))
        .unwrap();
    assert!(
        advice
            .content
            .as_str()
            .unwrap()
            .contains("Open src/lib.rs first.")
    );
    let cloud = setup.cloud.lock().unwrap();
    assert_eq!(cloud.len(), 1);
    assert_eq!(cloud[0].model, "big");
    assert_eq!(cloud[0].max_output_tokens, Some(2048));
    assert!(cloud[0].tools.is_empty());
    let quoted = cloud[0].messages[1].content.as_str().unwrap();
    assert!(quoted.contains("<user>\nfix the bug\n</user>"));
    assert!(quoted.contains("asks: which file?"));
    let authorized = setup.meter.authorized.lock().unwrap();
    assert!(
        authorized
            .iter()
            .any(|input| input["role"] == "advisor" && input["providerId"] == "cloud")
    );
    let recorded = setup.meter.recorded.lock().unwrap();
    let advisor_usage = recorded
        .iter()
        .find(|usage| usage["role"] == "advisor")
        .expect("advisor usage recorded");
    assert_eq!(advisor_usage["providerId"], "cloud");
    assert_eq!(advisor_usage["model"], "big");
    assert_eq!(advisor_usage["toolCallId"], "adv");
}

#[tokio::test]
async fn without_an_advisor_object_the_tool_is_not_offered() {
    let setup = setup().await;
    turn(&setup, Value::Null).await;
    let executor = setup.executor.lock().unwrap();
    assert!(!executor[0].tools.iter().any(|tool| tool.name == "advisor"));
    // The executor's scripted advisor call meets no tool and fails; no
    // request ever reaches the advisor's provider.
    assert!(setup.cloud.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_invalid_advisor_object_is_reported_and_skipped() {
    let setup = setup().await;
    turn(&setup, json!({"model":"big","profile":"loud"})).await;
    let events = setup.store.events("t1", None, 1000).await.unwrap();
    assert!(events.iter().any(|event| {
        event.event["type"] == "run.warning"
            && event.event["data"]["code"] == "advisor_config_invalid"
    }));
    assert!(setup.cloud.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_unknown_advisor_provider_is_reported_and_skipped() {
    let setup = setup().await;
    turn(&setup, json!({"model":"big","providerId":"nowhere"})).await;
    let events = setup.store.events("t1", None, 1000).await.unwrap();
    assert!(events.iter().any(|event| {
        event.event["type"] == "run.warning" && event.event["data"]["code"] == "advisor_unavailable"
    }));
    assert!(
        !setup.executor.lock().unwrap()[0]
            .tools
            .iter()
            .any(|tool| tool.name == "advisor")
    );
}
