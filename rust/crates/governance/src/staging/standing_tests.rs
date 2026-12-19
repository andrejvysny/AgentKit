use super::*;
use agentkit_core::{CancellationToken, ToolContext, ToolLimits};
use serde_json::json;

struct PreparingTool {
    definition: ToolDefinition,
}

#[async_trait]
impl Tool for PreparingTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    fn prepares_arguments(&self) -> bool {
        true
    }
    async fn prepare_arguments(
        &self,
        _context: ToolContext,
        mut input: Value,
    ) -> Result<Value, CoreError> {
        input["prepared"] = json!(true);
        Ok(input)
    }
    async fn execute(&self, _context: ToolContext, _input: Value) -> Result<ToolResult, CoreError> {
        unreachable!("preparation wrapper tests do not execute the tool")
    }
}

fn tool_context() -> ToolContext {
    ToolContext {
        run_id: "run".into(),
        tool_call_id: None,
        attempt_id: None,
        chat_id: None,
        scope_id: None,
        user_id: None,
        bindings: vec![],
        limits: ToolLimits::default(),
        cancellation: CancellationToken::new(),
        dispatch_guard: None,
        metadata: Default::default(),
        suspension: None,
    }
}

async fn assert_prepared(tool: &dyn Tool) {
    assert!(tool.prepares_arguments());
    assert_eq!(
        tool.prepare_arguments(tool_context(), json!({"value": "raw"}))
            .await
            .unwrap(),
        json!({"value": "raw", "prepared": true})
    );
}

fn context(namespace: &str, tool: &str) -> ToolGuardContext {
    ToolGuardContext {
        contribution: ToolContributionContext {
            chat_id: Some("chat".into()),
            run_id: "run".into(),
            scope_id: None,
            actor: Value::Null,
            actor_id: None,
            bindings: vec![],
            limits: ToolLimits::default(),
            cancellation: CancellationToken::new(),
            has_primary_binding: true,
            timeout_ms: 1_000,
            durable: None,
        },
        namespace: namespace.into(),
        tool: ToolDefinition {
            name: tool.into(),
            version: "1".into(),
            effect: "write".into(),
            capability: "memory.write".into(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
            timeout_ms: None,
            examples: vec![],
        },
        arguments: None,
    }
}

#[test]
fn no_standing_grant_covers_the_memory_namespace() {
    assert!(!standing_eligible(&context("memory", "memory_forget")));
    assert!(standing_eligible(&context("coding", "run_command")));
}

#[test]
fn no_standing_grant_covers_the_sandbox_namespace() {
    assert!(!standing_eligible(&context(
        "sandbox",
        "sandbox_export_file"
    )));
    assert!(!standing_eligible(&context("sandbox", "sandbox_run")));
}

#[tokio::test]
async fn argument_preparers_survive_direct_and_guarded_wrappers() {
    let definition = ToolDefinition {
        name: "write_file".into(),
        version: "1".into(),
        effect: "write".into(),
        capability: "fs.write".into(),
        description: String::new(),
        input_schema: json!({"type": "object"}),
        output_schema: None,
        timeout_ms: None,
        examples: vec![],
    };
    let inner: Arc<dyn Tool> = Arc::new(PreparingTool {
        definition: definition.clone(),
    });
    let direct = DirectWriteTool {
        inner: inner.clone(),
        definition,
    };
    assert_prepared(&direct).await;

    let guarded = GuardedTool {
        observer: None,
        tool: inner,
        guards: vec![],
        snapshot: context("coding", "write_file"),
        consumed: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    };
    assert_prepared(&guarded).await;
}
