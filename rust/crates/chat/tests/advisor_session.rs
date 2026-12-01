//! Advisor consult in a durable session turn (ADR 0042): the advisor a
//! subagent child's descriptor inherited survives the session's profile
//! filter and frozen manifest, a direct call is answered by the advisor
//! model on the executor's provider under the turn's dispatch check, and a
//! root session's descriptor never supplies an advisor.
#![cfg(unix)]

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use agentkit_chat::*;
use agentkit_core::{
    ChatProvider, ChatRequest, ProviderEvent, ProviderStream, ToolCall, ToolRegistry,
};
use agentkit_engine::{SharedRuntime, SystemRuntime, TaskExecutor};
use agentkit_sessions::*;
use agentkit_store::{SqliteStore, TaskStatus};
use async_trait::async_trait;
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// Executor model "small" calls the advisor once, then answers; the advisor
/// model "big" answers with advice. One provider serves both.
struct Shared {
    seen: Arc<Mutex<Vec<ChatRequest>>>,
}
#[async_trait]
impl ChatProvider for Shared {
    fn id(&self) -> &str {
        "test"
    }
    fn stream_chat(&self, input: ChatRequest, _: CancellationToken) -> ProviderStream {
        let executor_calls = self
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.model == "small")
            .count();
        let advisor = input.model == "big";
        self.seen.lock().unwrap().push(input);
        let event = if advisor {
            ProviderEvent::Completed {
                content: "Run the tests before answering.".into(),
                tool_calls: vec![],
                finish_reason: "stop".into(),
            }
        } else if executor_calls == 0 {
            ProviderEvent::Completed {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "adv1".into(),
                    name: "advisor".into(),
                    arguments_json: "{}".into(),
                }],
                finish_reason: "tool_calls".into(),
            }
        } else {
            ProviderEvent::Completed {
                content: "answer".into(),
                tool_calls: vec![],
                finish_reason: "stop".into(),
            }
        };
        Box::pin(futures::stream::iter(vec![Ok(event)]))
    }
}

/// Runs one turn of session `s1` whose descriptor carries an advisor; a
/// `child` session is a subagent's. Returns every provider request.
async fn run_turn(child: bool) -> Vec<ChatRequest> {
    let store = SqliteStore::memory(64).expect("store");
    let seen = Arc::new(Mutex::new(vec![]));
    let executor: Arc<dyn TaskExecutor<SqliteStore>> = Arc::new(AgentExecutor::new(
        Arc::new(Shared {
            seen: Arc::clone(&seen),
        }),
        Arc::new(ToolRegistry::new()),
    ));
    let runtime: SharedRuntime = Arc::new(SystemRuntime);
    let host = AgentHost::new(
        store.clone(),
        HashMap::from([(CHAT_TURN_TASK_KIND.to_owned(), executor)]),
        Arc::clone(&runtime),
        HostOptions::default(),
    )
    .unwrap();
    let service = AgentSessionService::new(AgentSessionServiceDeps {
        store: store.clone(),
        runtime,
        plan_approval: None,
        wake: Some(host.wake_handle()),
    });
    let metadata = child.then(|| {
        json!({"agentkit.subagent": {"parentChatId": "parent", "parentTaskId": "t0", "depth": 1}})
    });
    service
        .create_session_with_host_metadata(&CreateSessionInput {
            session_id: Some("s1".into()),
            title: None,
            profile_id: "coding".into(),
            profile_digest: None,
            reasoning_effort: None,
            content_selection: None,
            provider_id: None,
            model: Some("small".into()),
            workspace: None,
            context: Some(json!({"advisor": {"model": "big", "profile": "strict"}})),
            skills: None,
            turn_kind: None,
            execution_mode: None,
            metadata,
        })
        .await
        .unwrap();
    host.set_session_flush_planner(Arc::new(service.clone()))
        .await;
    let sent = service
        .send(
            "s1",
            &SendInput {
                frozen_payload: None,
                content: json!("fix it"),
                input_id: Some("in1".into()),
                when_busy: WhenBusy::Reject,
                turn_id: None,
                on_settled: None,
            },
        )
        .await
        .unwrap();
    let AgentSendResult::Turn { turn_id, .. } = sent else {
        panic!("an idle session starts the turn");
    };
    for _ in 0..10 {
        host.run_once().await.expect("run");
        if store
            .get_task(&turn_id)
            .await
            .unwrap()
            .unwrap()
            .status
            .is_terminal()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        store.get_task(&turn_id).await.unwrap().unwrap().status,
        TaskStatus::Completed
    );
    seen.lock().unwrap().clone()
}

#[tokio::test]
async fn a_root_sessions_descriptor_never_supplies_an_advisor() {
    let seen = run_turn(false).await;
    assert!(seen.iter().all(|request| request.model == "small"));
    assert!(seen[0].tools.iter().all(|tool| tool.name != "advisor"));
}

#[tokio::test]
async fn an_inherited_advisor_is_offered_and_answers_in_a_child_session() {
    let seen = run_turn(true).await;
    let first = seen
        .iter()
        .find(|request| request.model == "small")
        .unwrap();
    assert!(first.tools.iter().any(|tool| tool.name == "advisor"));
    let system: String = first
        .messages
        .iter()
        .filter(|message| message.role == "system")
        .map(|message| message.content.as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        system.contains("Rule: your first write"),
        "strict block in S2"
    );
    let consults: Vec<&ChatRequest> = seen
        .iter()
        .filter(|request| request.model == "big")
        .collect();
    assert_eq!(consults.len(), 1);
    // The consult carries the attempt's own dispatch check: it passed while
    // the turn held its fence and fails once the turn has settled, as it
    // does when the fence or the selected content is revoked mid-turn.
    let guard = consults[0]
        .request_guard
        .clone()
        .expect("the consult carries the turn's dispatch check");
    assert!(guard.check().await.is_err());
    let last = seen
        .iter()
        .rev()
        .find(|request| request.model == "small")
        .unwrap();
    let advice = last
        .messages
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("adv1"))
        .expect("the consult result is in the executor's history");
    assert!(
        advice
            .content
            .as_str()
            .unwrap()
            .contains("Run the tests before answering.")
    );
}
