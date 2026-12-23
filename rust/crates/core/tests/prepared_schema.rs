//! A tool whose preparer changes the argument shape declares the prepared
//! shape separately: the model sees only `input_schema`, and validation
//! accepts the canonical, prepared arguments too.

use agentkit_core::*;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;

struct Composer {
    definition: ToolDefinition,
    prepared: Option<Value>,
}

#[async_trait]
impl Tool for Composer {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    fn prepares_arguments(&self) -> bool {
        self.prepared.is_some()
    }

    fn prepared_input_schema(&self) -> Option<Value> {
        self.prepared.clone()
    }

    async fn execute(&self, context: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        Ok(ToolResult {
            ok: true,
            data: None,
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

fn registry(prepared: Option<Value>) -> ToolRegistry {
    let definition = serde_json::from_value(json!({
        "name": "compose",
        "version": "1",
        "effect": "write",
        "capability": "test",
        "description": "Compose",
        "inputSchema": {
            "type": "object",
            "properties": {"pieces": {"type": "array", "items": {"type": "string"}}},
            "required": ["pieces"],
            "additionalProperties": false
        }
    }))
    .unwrap();
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(Composer {
            definition,
            prepared,
        }))
        .unwrap();
    registry
}

fn prepared_shape() -> Value {
    json!({
        "type": "object",
        "properties": {"text": {"type": "string"}},
        "required": ["text"],
        "additionalProperties": false
    })
}

#[test]
fn the_model_shape_and_the_prepared_shape_both_validate() {
    let registry = registry(Some(prepared_shape()));
    assert!(
        registry
            .validate_input("compose", &json!({"pieces": ["a"]}))
            .is_empty()
    );
    assert!(
        registry
            .validate_input("compose", &json!({"text": "a"}))
            .is_empty()
    );
}

#[test]
fn arguments_matching_neither_report_the_model_facing_errors() {
    let registry = registry(Some(prepared_shape()));
    let errors = registry.validate_input("compose", &json!({"text": 1}));
    assert!(!errors.is_empty());
    assert!(
        errors.iter().any(|error| error.contains("pieces")),
        "{errors:?}"
    );
}

#[test]
fn without_a_prepared_schema_only_the_model_shape_validates() {
    let registry = registry(None);
    assert!(
        !registry
            .validate_input("compose", &json!({"text": "a"}))
            .is_empty()
    );
}

#[test]
fn the_offered_definitions_carry_only_the_model_shape() {
    let registry = registry(Some(prepared_shape()));
    let offered = registry.definitions();
    assert_eq!(offered.len(), 1);
    assert!(offered[0].input_schema["properties"].get("text").is_none());
}
