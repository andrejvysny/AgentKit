//! A turn with tools that calls none and ends announcing its next step gets an
//! `intent_without_action` warning and nothing else: no re-ask, no banner.
use agentkit_chat::*;
use agentkit_core::{
    ChatProvider, ChatRequest, CoreError, ProviderEvent, ProviderStream, Tool, ToolCall,
    ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use agentkit_engine::{SystemRuntime, TaskExecutor};
use agentkit_store::{SqliteStore, TaskStatus};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

/// Answers each request with the next reply: text, or a call to `echo`.
struct Script {
    requests: Arc<Mutex<usize>>,
    replies: Vec<Option<&'static str>>,
}
#[async_trait]
impl ChatProvider for Script {
    fn id(&self) -> &str {
        "test"
    }
    fn stream_chat(&self, _: ChatRequest, _: CancellationToken) -> ProviderStream {
        let mut requests = self.requests.lock().unwrap();
        let reply = self.replies.get(*requests).copied().flatten();
        let call = self.replies.get(*requests).is_some_and(Option::is_none);
        *requests += 1;
        let event = ProviderEvent::Completed {
            content: reply.unwrap_or_default().into(),
            tool_calls: if call {
                vec![ToolCall {
                    id: format!("call{requests}"),
                    name: "echo".into(),
                    arguments_json: "{}".into(),
                }]
            } else {
                vec![]
            },
            finish_reason: if call { "tool_calls" } else { "stop" }.into(),
        };
        Box::pin(futures::stream::iter([Ok(event)]))
    }
}

struct Echo(ToolDefinition);
#[async_trait]
impl Tool for Echo {
    fn definition(&self) -> &ToolDefinition {
        &self.0
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        Ok(ToolResult {
            ok: true,
            data: Some(json!({"ok": true})),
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

struct Turn {
    host: AgentHost,
    requests: Arc<Mutex<usize>>,
}

impl Turn {
    async fn run(replies: Vec<Option<&'static str>>, tools: bool) -> Self {
        let store = SqliteStore::memory(64).unwrap();
        store.create_chat("chat", None, json!({}), 0).await.unwrap();
        let requests = Arc::new(Mutex::new(0));
        let mut registry = ToolRegistry::new();
        if tools {
            let definition = serde_json::from_value(json!({"name":"echo","version":"1",
                "effect":"read","capability":"test","description":"d",
                "inputSchema":{"type":"object"}}))
            .unwrap();
            registry.register(Arc::new(Echo(definition))).unwrap();
        }
        let provider = Script {
            requests: requests.clone(),
            replies,
        };
        let executor: Arc<dyn TaskExecutor<SqliteStore>> =
            Arc::new(AgentExecutor::new(Arc::new(provider), Arc::new(registry)));
        let host = AgentHost::new(
            store,
            HashMap::from([("chat.turn".into(), executor)]),
            Arc::new(SystemRuntime),
            HostOptions::default(),
        )
        .unwrap();
        host.submit_chat(SubmitChat {
            task_id: "run".into(),
            chat_id: "chat".into(),
            model: "model".into(),
            content: "build the level".into(),
            parent_message_id: None,
        })
        .await
        .unwrap();
        host.run_once().await.unwrap();
        Self { host, requests }
    }
    async fn warnings(&self) -> Vec<Value> {
        let events = self.host.store().events("run", None, 1000).await.unwrap();
        events
            .into_iter()
            .filter(|event| event.event["type"] == "run.warning")
            .map(|event| event.event["data"].clone())
            .collect()
    }
    async fn intent_warnings(&self) -> usize {
        self.warnings()
            .await
            .iter()
            .filter(|data| data["code"] == "intent_without_action")
            .count()
    }
    async fn status(&self) -> TaskStatus {
        let task = self.host.store().get_task("run").await.unwrap().unwrap();
        task.status
    }
}

const ANNOUNCED: &str =
    "First, a tiny probe scene to confirm the renderer works, then I'll build the full level.";

#[tokio::test]
async fn an_announced_step_without_a_call_is_reported_once_and_not_reasked() {
    let turn = Turn::run(vec![Some(ANNOUNCED)], true).await;
    assert_eq!(turn.status().await, TaskStatus::Completed);
    assert_eq!(*turn.requests.lock().unwrap(), 1, "measure only: no re-ask");
    assert_eq!(turn.intent_warnings().await, 1);
    let warnings = turn.warnings().await;
    assert!(warnings.iter().all(|data| data["code"] != "retry_pass"));
}

#[tokio::test]
async fn plain_answers_turns_without_tools_and_turns_with_calls_are_not_reported() {
    let plain = Turn::run(vec![Some("The level has three rooms and one exit.")], true).await;
    assert_eq!(plain.intent_warnings().await, 0);
    let asking = Turn::run(vec![Some("Should I build the full level now?")], true).await;
    assert_eq!(asking.intent_warnings().await, 0);
    let tool_less = Turn::run(vec![Some(ANNOUNCED)], false).await;
    assert_eq!(tool_less.intent_warnings().await, 0);
    // The turn called a tool: the measure counts turns that made no call.
    let called = Turn::run(vec![None, Some(ANNOUNCED)], true).await;
    assert_eq!(*called.requests.lock().unwrap(), 2);
    assert_eq!(called.intent_warnings().await, 0);
}

#[tokio::test]
async fn a_tool_less_reask_is_not_reported() {
    // An empty stop with no calls gets the tool-less re-ask; its reply could
    // not have called a tool.
    let turn = Turn::run(vec![Some(""), Some(ANNOUNCED)], true).await;
    assert_eq!(*turn.requests.lock().unwrap(), 2);
    let reasons: Vec<Value> = turn
        .warnings()
        .await
        .into_iter()
        .filter(|data| data["code"] == "retry_pass")
        .map(|data| data["reason"].clone())
        .collect();
    assert_eq!(reasons, vec![json!("empty_response")]);
    assert_eq!(turn.intent_warnings().await, 0);
}
