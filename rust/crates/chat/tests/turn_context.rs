//! T4.4: the per-turn context hook. The line reaches the turn's user
//! message only (never the system prompt, never the stored history), and the
//! default hook recommends toolsets from the session's toolset view.

use agentkit_chat::*;
use agentkit_core::{
    CancellationToken, ChatProvider, ChatRequest, CoreError, ProviderEvent, ProviderStream, Tool,
    ToolContext, ToolDefinition, ToolRegistry, ToolResult, Toolset,
};
use agentkit_engine::{SharedRuntime, SystemRuntime, TaskExecutor};
use agentkit_sessions::*;
use agentkit_store::{SqliteStore, TaskStatus};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn definition(name: &str) -> ToolDefinition {
    serde_json::from_value(json!({
        "name": name, "version": "1", "effect": "read", "capability": "notes.access",
        "description": format!("{name} for notes."),
        "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
    }))
    .unwrap()
}

struct Body(ToolDefinition);

#[async_trait]
impl Tool for Body {
    fn definition(&self) -> &ToolDefinition {
        &self.0
    }
    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        Ok(ToolResult {
            ok: true,
            data: Some(json!({})),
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

/// Records the system text and the last user message of every request.
struct Capturing {
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

#[async_trait]
impl ChatProvider for Capturing {
    fn id(&self) -> &str {
        "test"
    }
    fn stream_chat(&self, input: ChatRequest, _: CancellationToken) -> ProviderStream {
        let system = input
            .messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.to_string())
            .collect::<String>();
        let user = input
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.content.to_string())
            .unwrap_or_default();
        self.seen.lock().unwrap().push((system, user));
        Box::pin(futures::stream::iter(vec![Ok(ProviderEvent::Completed {
            content: "answer".into(),
            finish_reason: "stop".into(),
            tool_calls: vec![],
        })]))
    }
}

struct FixedLine;

#[async_trait]
impl TurnContextHook for FixedLine {
    async fn line(&self, input: &TurnContextInput<'_>) -> Option<String> {
        let previous = input.previous_request.unwrap_or("none");
        Some(format!("HINT for {} after {previous}", input.request))
    }
}

type Seen = Arc<Mutex<Vec<(String, String)>>>;

struct Session {
    store: SqliteStore,
    host: agentkit_engine::AgentHost<SqliteStore>,
    service: AgentSessionService<SqliteStore>,
    seen: Seen,
}

fn notes_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(Body(definition("notes_read"))))
        .unwrap();
    registry
}

async fn session(hook: Arc<dyn TurnContextHook>) -> Session {
    session_with(hook, notes_registry(), None).await
}

async fn session_with(
    hook: Arc<dyn TurnContextHook>,
    registry: ToolRegistry,
    classification: Option<agentkit_core::Classification>,
) -> Session {
    let store = SqliteStore::memory(64).expect("store");
    session_in(store, hook, registry, classification).await
}

async fn session_in(
    store: SqliteStore,
    hook: Arc<dyn TurnContextHook>,
    registry: ToolRegistry,
    classification: Option<agentkit_core::Classification>,
) -> Session {
    let seen = Arc::new(Mutex::new(vec![]));
    let executor: Arc<dyn TaskExecutor<SqliteStore>> = Arc::new(
        AgentExecutor::new(
            Arc::new(Capturing {
                seen: Arc::clone(&seen),
            }),
            Arc::new(registry),
        )
        .with_options(AgentExecutorOptions {
            turn_context: Some(hook),
            tool_classification: classification,
            ..Default::default()
        }),
    );
    let runtime: SharedRuntime = Arc::new(SystemRuntime);
    let host = agentkit_engine::AgentHost::new(
        store.clone(),
        HashMap::from([(CHAT_TURN_TASK_KIND.to_owned(), executor)]),
        Arc::clone(&runtime),
        agentkit_engine::HostOptions::default(),
    )
    .unwrap();
    let service = AgentSessionService::new(AgentSessionServiceDeps {
        store: store.clone(),
        runtime,
        plan_approval: None,
        wake: Some(host.wake_handle()),
    });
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
    host.set_session_flush_planner(Arc::new(service.clone()))
        .await;
    Session {
        store,
        host,
        service,
        seen,
    }
}

impl Session {
    async fn turn(&self, input_id: &str, content: &str) {
        let turn_id = self.send(input_id, content).await;
        self.settle(&turn_id).await;
    }

    async fn send(&self, input_id: &str, content: &str) -> String {
        let sent = self
            .service
            .send(
                "s1",
                &SendInput {
                    frozen_payload: None,
                    content: json!(content),
                    input_id: Some(input_id.into()),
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
        turn_id
    }

    async fn settle(&self, turn_id: &str) {
        for _ in 0..10 {
            self.host.run_once().await.expect("run");
            let task = self.store.get_task(turn_id).await.unwrap().unwrap();
            if task.status.is_terminal() {
                assert_eq!(task.status, TaskStatus::Completed);
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the turn did not settle");
    }
}

#[tokio::test]
async fn the_line_is_a_persisted_note_of_the_user_message_and_nowhere_else() {
    let Session { store, seen, .. } = {
        let session = session(Arc::new(FixedLine)).await;
        session.turn("in1", "read my notes").await;
        session
    };
    let (system, user) = seen.lock().unwrap()[0].clone();
    assert!(user.contains("read my notes"), "{user}");
    assert!(user.contains("HINT for read my notes"), "{user}");
    assert!(!system.contains("HINT"), "never S1-S4: {system}");
    // The line is a note of the turn context, persisted once with the user
    // message; no other stored message carries it.
    let stored = store.messages("s1", true).await.unwrap();
    let carrying: Vec<_> = stored
        .iter()
        .filter(|m| m.content.to_string().contains("HINT"))
        .collect();
    assert_eq!(carrying.len(), 1);
    assert_eq!(carrying[0].role, "user");
    assert!(
        carrying[0]
            .content
            .to_string()
            .contains("toolset_recommendation")
    );
}

/// shell is in the tools array, calendar is in the deferred catalog, mail is
/// declared with no tool the session can call.
fn view_and_tools() -> (
    agentkit_core::ToolsetView,
    Vec<ToolDefinition>,
    Vec<ToolDefinition>,
) {
    let mut registry = ToolRegistry::new();
    registry.register_toolset(
        Toolset::new("shell", "Shell", "Run shell commands and tests.").with_tools(&["shell_run"]),
    );
    registry.register_toolset(
        Toolset::new("calendar", "Calendar", "Read and write calendar events.")
            .with_tools(&["calendar_list"]),
    );
    registry.register_toolset(
        Toolset::new("mail", "Mail", "Read and send mail messages.").with_tools(&["mail_send"]),
    );
    let tools = vec![definition("shell_run")];
    let deferred = vec![definition("calendar_list")];
    let offered: Vec<ToolDefinition> = tools.iter().chain(&deferred).cloned().collect();
    (registry.toolset_view(&offered, None), tools, deferred)
}

#[tokio::test]
async fn the_default_hook_recommends_callable_unloaded_toolsets() {
    let (view, tools, deferred) = view_and_tools();
    let hook = ToolsetRecommendation::new();
    let input = TurnContextInput {
        chat_id: "c1",
        request: "add a calendar event for monday",
        previous_request: None,
        tools: &tools,
        deferred: &deferred,
        view: &view,
    };
    let line = hook.line(&input).await.expect("a line");
    assert!(
        line.starts_with("Likely useful toolsets: calendar"),
        "{line}"
    );
    assert!(!line.contains('\n'));
    // A toolset that is already loaded is not suggested again.
    let loaded = TurnContextInput {
        request: "run the tests in the shell",
        ..input
    };
    let line = hook.line(&loaded).await;
    assert!(
        line.is_none_or(|l| !l.contains("shell")),
        "loaded set suggested"
    );
    // A declared toolset with no callable tool is never suggested.
    let mail = TurnContextInput {
        request: "send a mail message to Eva",
        ..input
    };
    let line = hook.line(&mail).await;
    assert!(line.is_none_or(|l| !l.contains("mail")), "uncallable set");
    // Nothing relevant, no line.
    let none = TurnContextInput {
        request: "zzz qqq",
        ..loaded
    };
    assert!(hook.line(&none).await.is_none());
}

#[tokio::test]
async fn a_content_free_request_reuses_the_previous_one_or_says_nothing() {
    let (view, tools, deferred) = view_and_tools();
    let hook = ToolsetRecommendation::new();
    let input = TurnContextInput {
        chat_id: "c1",
        request: "Continue",
        previous_request: None,
        tools: &tools,
        deferred: &deferred,
        view: &view,
    };
    assert!(hook.line(&input).await.is_none());
    let pokracuj = TurnContextInput {
        request: "Pokračuj.",
        ..input
    };
    assert!(hook.line(&pokracuj).await.is_none());
    let reused = TurnContextInput {
        previous_request: Some("add a calendar event for monday"),
        ..input
    };
    let line = hook
        .line(&reused)
        .await
        .expect("the previous request ranks");
    assert!(line.contains("calendar"), "{line}");
    // A meaningful single word still ranks on its own.
    let word = TurnContextInput {
        request: "calendar",
        ..input
    };
    assert!(
        hook.line(&word)
            .await
            .is_some_and(|l| l.contains("calendar"))
    );
}

#[tokio::test]
async fn the_host_passes_the_latest_request_that_names_a_task() {
    let session = session(Arc::new(FixedLine)).await;
    session.turn("in1", "read my notes").await;
    session.turn("in2", "Continue").await;
    session.turn("in3", "pokračuj").await;
    let seen = session.seen.lock().unwrap().clone();
    let users: Vec<&str> = seen.iter().map(|(_, user)| user.as_str()).collect();
    assert!(
        users[0].contains("HINT for read my notes after none"),
        "{}",
        users[0]
    );
    assert!(
        users[1].contains("HINT for Continue after read my notes"),
        "{}",
        users[1]
    );
    assert!(
        users[2].contains("HINT for pokračuj after read my notes"),
        "{}",
        users[2]
    );
}

/// The recommendation is advice: a predecessor that cannot be read degrades
/// to none, and the turn still completes.
#[tokio::test]
async fn an_unreadable_predecessor_degrades_to_no_previous_request() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("unreadable-predecessor.db");
    let store = SqliteStore::open(&path, 16).unwrap();
    let session = session_in(store, Arc::new(FixedLine), notes_registry(), None).await;
    session.turn("in1", "read my notes").await;
    let turn_id = session.send("in2", "Continue").await;
    let user = session
        .store
        .messages("s1", true)
        .await
        .unwrap()
        .into_iter()
        .rfind(|message| message.role == "user")
        .expect("the Continue message");
    // Point the request at a stored row that does not decode. It lives
    // outside this chat (foreign keys are switched off on this side
    // connection), so only the walk to the previous request reads it. The
    // record is valid JSON (the search-index trigger parses it on insert)
    // but not a message record.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    db.execute(
        "INSERT INTO messages(id, chat_id, parent_id, order_key, record) VALUES('broken', 'elsewhere', NULL, 0, '{\"undecodable\":true}')",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE messages SET record = json_set(record, '$.parentMessageId', 'broken') WHERE id = ?1",
        [&user.id],
    )
    .unwrap();
    drop(db);
    session.settle(&turn_id).await;
    let seen = session.seen.lock().unwrap().clone();
    let last = &seen.last().expect("the second turn reached the model").1;
    assert!(last.contains("HINT for Continue after none"), "{last}");
}

#[tokio::test]
async fn the_default_hook_names_a_deferred_toolset_in_a_real_turn() {
    // The session profile (`coding`) admits coding tool names only.
    let named = |name: &str, capability: &str, description: &str| {
        let mut tool = definition(name);
        tool.capability = capability.into();
        tool.description = description.into();
        Arc::new(Body(tool))
    };
    let mut registry = ToolRegistry::new();
    registry
        .register(named("read_file", "files.read", "Read a file."))
        .unwrap();
    registry.register_toolset(
        Toolset::new(
            "testing",
            "Testing",
            "Run the unit and integration test suites.",
        )
        .with_tools(&["run_tests"]),
    );
    registry
        .register(named("run_tests", "tests.run", "Run the test suite."))
        .unwrap();
    // read_file is in the tools array; run_tests waits in the catalog.
    let classification = agentkit_core::Classification {
        direct: agentkit_core::DirectSet::names(["read_file"]),
        max_tokens: 0,
        max_definitions: 0,
        ..Default::default()
    };
    let session = session_with(
        Arc::new(ToolsetRecommendation::new()),
        registry,
        Some(classification),
    )
    .await;
    session.turn("in1", "run the unit test suite").await;
    let stored = session.store.messages("s1", true).await.unwrap();
    let noted: Vec<_> = stored
        .iter()
        .filter(|m| m.content.to_string().contains("Likely useful toolsets"))
        .collect();
    assert_eq!(noted.len(), 1, "one note on the user message");
    assert!(
        noted[0]
            .content
            .to_string()
            .contains("Likely useful toolsets: testing"),
        "{}",
        noted[0].content
    );
}
