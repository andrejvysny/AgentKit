//! Permission prompt host for the Claude Code CLI route (ADR 0043
//! decision 1, AGENTKIT-195).
//!
//! The CLI is started with `--permission-prompts host
//! --permission-prompt-tool mcp__<server>__permission_prompt` and calls this
//! reserved tool whenever one of its own built-in tools needs a decision.
//! Contract, from the ADR 0043 spikes on CLI 2.1.336 (Q-01–Q-04, Q-13):
//!
//! * arguments: `{"tool_name", "input", "tool_use_id"}`;
//! * result: one text block holding `{"behavior":"allow","updatedInput":…}`
//!   or `{"behavior":"deny","message":…}`.
//!
//! The CLI's handling of an MCP-level error from this tool was never
//! spiked, so every failure here is a well-formed deny. AgentKit mints the
//! approval identity; the consumer's [`BrokerAuthority`] decides.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use agentkit_mcp::SessionScope;
use agentkit_mcp::model::{CallToolResult, ContentBlock, JsonObject};
use agentkit_native::canonical_digest;
use serde_json::{Value, json};

use crate::{BrokerBackend, BrokerInvocation, InFlightGuard, ParkGuard};

/// Server-local name of the reserved permission prompt tool. A catalog
/// entry with this name is refused.
pub const PERMISSION_PROMPT_TOOL: &str = "permission_prompt";

/// The only built-in tool whose decision may carry answers.
const ASK_USER_QUESTION: &str = "AskUserQuestion";

/// One decision the CLI asks the host for.
#[derive(Clone, Debug)]
pub struct PermissionRequest {
    /// Minted by AgentKit per request; bound to `tool_use_id`.
    pub approval_id: String,
    /// The CLI's `tool_use.id` for the gated call (spike Q-03).
    pub tool_use_id: String,
    /// Built-in tool the CLI wants to run, e.g. `Bash` or `AskUserQuestion`.
    pub tool_name: String,
    /// The exact input the CLI proposed.
    pub input: Value,
}

/// The authority's answer. `Allow` runs the tool with the exact input the
/// authority saw; only `AskUserQuestion` may add `answers`.
#[derive(Clone, Debug, PartialEq)]
pub enum PermissionDecision {
    Allow { answers: Option<Value> },
    Deny { message: String },
}

/// Per-attempt decisions keyed by `tool_use_id`, so a restated request
/// replays its decision and a changed input under the same id is denied.
#[derive(Default)]
pub(crate) struct PromptLedger {
    entries: Mutex<HashMap<String, PromptEntry>>,
}

enum PromptEntry {
    Pending,
    Decided { digest: String, response: Value },
}

/// Removes a `Pending` entry if the request future is abandoned before a
/// decision is recorded, so a later restatement is not stuck "in progress".
struct PendingGuard<'a> {
    ledger: &'a PromptLedger,
    tool_use_id: String,
    armed: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut entries = self.ledger.entries.lock().expect("prompt ledger");
            if matches!(entries.get(&self.tool_use_id), Some(PromptEntry::Pending)) {
                entries.remove(&self.tool_use_id);
            }
        }
    }
}

fn deny(message: impl Into<String>) -> Value {
    json!({"behavior": "deny", "message": message.into()})
}

fn prompt_result(response: &Value) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(response.to_string())])
}

/// Parsed and size-checked prompt arguments, or the deny to return.
fn parse_request(arguments: &Value) -> Result<(String, String, Value), Value> {
    let tool_name = arguments
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let tool_use_id = arguments
        .get("tool_use_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let input = arguments.get("input").filter(|input| input.is_object());
    match (tool_name, tool_use_id, input) {
        (Some(name), Some(id), Some(input)) => Ok((name.to_owned(), id.to_owned(), input.clone())),
        _ => Err(deny(
            "malformed permission request: tool_name, tool_use_id and an object input are required",
        )),
    }
}

/// Maps the authority's decision to the CLI response. The allowed input
/// is always the one the authority saw.
fn response_for(tool_name: &str, input: &Value, decision: PermissionDecision) -> Value {
    match decision {
        PermissionDecision::Deny { message } => deny(message),
        PermissionDecision::Allow { answers: None } => {
            json!({"behavior": "allow", "updatedInput": input})
        }
        PermissionDecision::Allow {
            answers: Some(answers),
        } => {
            if tool_name != ASK_USER_QUESTION || !answers.is_object() {
                return deny("answers are accepted only as an object for AskUserQuestion");
            }
            let mut updated = input.clone();
            if let Some(object) = updated.as_object_mut() {
                object.insert("answers".to_owned(), answers);
            }
            json!({"behavior": "allow", "updatedInput": updated})
        }
    }
}

impl BrokerBackend {
    /// The deny to return when the attempt that asked is no longer the
    /// live, uncancelled, unrevoked attempt of `generation`.
    fn liveness_denial(&self, scope: &SessionScope, generation: u64) -> Option<Value> {
        if self.authority.attempt_generation() != Some(generation) {
            return Some(deny("attempt no longer live"));
        }
        if self.live.lock().expect("broker lock").revoked {
            return Some(deny("broker revoked"));
        }
        if self.cancellation.is_cancelled() || scope.cancellation.is_cancelled() {
            return Some(deny("attempt cancelled"));
        }
        None
    }

    /// Answers one CLI permission prompt. Never returns an MCP error.
    pub(crate) async fn permission_prompt(
        &self,
        ledger: &PromptLedger,
        arguments: JsonObject,
        scope: &SessionScope,
    ) -> CallToolResult {
        let Some(generation) = self.authority.attempt_generation() else {
            return prompt_result(&deny("attempt no longer live"));
        };
        if let Some(response) = self.liveness_denial(scope, generation) {
            return prompt_result(&response);
        }
        let arguments = Value::Object(arguments);
        if arguments.to_string().len() > self.limits.max_args_bytes {
            return prompt_result(&deny(format!(
                "permission request exceeds {} bytes",
                self.limits.max_args_bytes
            )));
        }
        let (tool_name, tool_use_id, input) = match parse_request(&arguments) {
            Ok(parsed) => parsed,
            Err(response) => return prompt_result(&response),
        };
        let digest = canonical_digest(&json!({"toolName": tool_name, "input": input}));
        {
            let mut entries = ledger.entries.lock().expect("prompt ledger");
            match entries.get(&tool_use_id) {
                Some(PromptEntry::Decided {
                    digest: seen,
                    response,
                }) => {
                    return prompt_result(&if *seen == digest {
                        response.clone()
                    } else {
                        deny("permission request changed under the same tool_use_id")
                    });
                }
                Some(PromptEntry::Pending) => {
                    return prompt_result(&deny("permission request already pending"));
                }
                None => {
                    entries.insert(tool_use_id.clone(), PromptEntry::Pending);
                }
            }
        }
        let mut pending = PendingGuard {
            ledger,
            tool_use_id: tool_use_id.clone(),
            armed: true,
        };
        let approval_id = format!("apr_{}", uuid::Uuid::new_v4().simple());
        let invocation = BrokerInvocation {
            task_id: self.task_id.clone(),
            attempt_id: self.attempt_id.clone(),
            server_name: self.server_name.clone(),
            generation,
            actor_id: scope.actor_id.clone(),
            tool_name: PERMISSION_PROMPT_TOOL.to_owned(),
            invocation_id: approval_id.clone(),
            request_id: scope.request_id.clone(),
        };
        let request = PermissionRequest {
            approval_id,
            tool_use_id: tool_use_id.clone(),
            tool_name: tool_name.clone(),
            input: input.clone(),
        };
        let decided = {
            // A human decision is not inference time: credited like every
            // other approval park and bounded by the same budget.
            let _in_flight = InFlightGuard::new(self);
            let _park = ParkGuard::new(self);
            tokio::time::timeout(
                Duration::from_millis(self.limits.authorize_timeout_ms.max(1) as u64),
                self.authority.decide_permission(&invocation, &request),
            )
            .await
        };
        let response = match decided {
            Err(_) => deny(format!(
                "no decision arrived within {} ms",
                self.limits.authorize_timeout_ms
            )),
            Ok(Err(denial)) => deny(format!("{}: {}", denial.code, denial.message)),
            Ok(Ok(decision)) => response_for(&tool_name, &input, decision),
        };
        // The attempt may have been stopped, revoked or superseded while a
        // human was deciding; an allow must not outlive the attempt it was
        // asked for.
        let response = self.liveness_denial(scope, generation).unwrap_or(response);
        ledger.entries.lock().expect("prompt ledger").insert(
            tool_use_id.clone(),
            PromptEntry::Decided {
                digest,
                response: response.clone(),
            },
        );
        pending.armed = false;
        self.authority.record(
            &invocation,
            &json!({
                "permissionPrompt": true,
                "toolUseId": tool_use_id,
                "toolName": tool_name,
                "response": response,
            }),
        );
        prompt_result(&response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BrokerAuthority, BrokerDenial, BrokerExecuted, BrokerLimits, BrokerOptions,
        BrokerToolDefinition,
    };
    use agentkit_mcp::Backend as _;
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;

    /// Answers prompts with a fixed decision after an optional delay.
    struct PromptAuthority {
        decision: Option<PermissionDecision>,
        delay_ms: u64,
        asked: AtomicUsize,
    }

    #[async_trait]
    impl BrokerAuthority for PromptAuthority {
        fn attempt_generation(&self) -> Option<u64> {
            Some(1)
        }
        async fn authorize(&self, _: &BrokerInvocation, _: &Value) -> Result<(), BrokerDenial> {
            Ok(())
        }
        async fn execute(
            &self,
            _: &BrokerInvocation,
            _: Value,
        ) -> Result<BrokerExecuted, BrokerDenial> {
            unreachable!("prompts never execute broker tools")
        }
        async fn decide_permission(
            &self,
            invocation: &BrokerInvocation,
            request: &PermissionRequest,
        ) -> Result<PermissionDecision, BrokerDenial> {
            assert_eq!(invocation.invocation_id, request.approval_id);
            assert!(request.approval_id.starts_with("apr_"));
            self.asked.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            self.decision.clone().ok_or(BrokerDenial {
                code: "authority_failed".into(),
                message: "boom".into(),
            })
        }
    }

    fn backend(
        authority: Arc<dyn BrokerAuthority>,
        prompts: bool,
        authorize_timeout_ms: i64,
    ) -> Arc<BrokerBackend> {
        BrokerBackend::new_with_options(
            "task-1",
            "att-1",
            "agentkit",
            vec![BrokerToolDefinition {
                name: "search_notes".into(),
                description: "Search".into(),
                input_schema: json!({"type": "object"}),
                writes: false,
            }],
            BrokerLimits {
                max_calls: 1,
                authorize_timeout_ms,
                ..BrokerLimits::default()
            },
            authority,
            CancellationToken::new(),
            BrokerOptions {
                permission_prompt: prompts,
            },
        )
        .expect("backend")
    }

    fn scope() -> SessionScope {
        SessionScope {
            principal: json!({}),
            chat_id: None,
            actor_id: "vendor-session".into(),
            request_id: None,
            cancellation: CancellationToken::new(),
        }
    }

    fn args(id: &str, input: Value) -> JsonObject {
        json!({"tool_name": "Bash", "tool_use_id": id, "input": input})
            .as_object()
            .cloned()
            .unwrap()
    }

    async fn ask(backend: &BrokerBackend, id: &str, input: Value) -> Value {
        let result = backend
            .call_tool(PERMISSION_PROMPT_TOOL, args(id, input), &scope())
            .await
            .expect("prompt never errors");
        assert_ne!(result.is_error, Some(true), "prompt answers in-band");
        let text = result.content[0]
            .as_text()
            .expect("text block")
            .text
            .clone();
        serde_json::from_str(&text).expect("JSON decision")
    }

    fn authority(decision: Option<PermissionDecision>, delay_ms: u64) -> Arc<PromptAuthority> {
        Arc::new(PromptAuthority {
            decision,
            delay_ms,
            asked: AtomicUsize::new(0),
        })
    }

    #[tokio::test]
    async fn prompts_are_decided_replayed_and_never_charged_to_the_call_quota() {
        let auth = authority(Some(PermissionDecision::Allow { answers: None }), 0);
        let backend = backend(auth.clone(), true, 1_000);
        let listed = backend.list_tools(&scope()).await.unwrap();
        assert!(
            listed
                .iter()
                .any(|t| t.definition.name == PERMISSION_PROMPT_TOOL)
        );
        // max_calls is 1, yet several prompts are answered.
        for id in ["t1", "t2", "t3"] {
            let response = ask(&backend, id, json!({"command": "ls"})).await;
            assert_eq!(response["behavior"], "allow");
            assert_eq!(response["updatedInput"], json!({"command": "ls"}));
        }
        // Same id, same input: replayed without asking again.
        let again = ask(&backend, "t1", json!({"command": "ls"})).await;
        assert_eq!(again["behavior"], "allow");
        assert_eq!(auth.asked.load(Ordering::SeqCst), 3);
        // Same id, different input: denied.
        let changed = ask(&backend, "t1", json!({"command": "rm -rf /"})).await;
        assert_eq!(changed["behavior"], "deny");
        assert_eq!(auth.asked.load(Ordering::SeqCst), 3);
    }

    /// Allows, but the attempt settles while the human is deciding.
    struct SettlesWhileDeciding {
        live: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl BrokerAuthority for SettlesWhileDeciding {
        fn attempt_generation(&self) -> Option<u64> {
            self.live.load(Ordering::SeqCst).then_some(1)
        }
        async fn authorize(&self, _: &BrokerInvocation, _: &Value) -> Result<(), BrokerDenial> {
            Ok(())
        }
        async fn execute(
            &self,
            _: &BrokerInvocation,
            _: Value,
        ) -> Result<BrokerExecuted, BrokerDenial> {
            unreachable!("prompts never execute broker tools")
        }
        async fn decide_permission(
            &self,
            _: &BrokerInvocation,
            _: &PermissionRequest,
        ) -> Result<PermissionDecision, BrokerDenial> {
            self.live.store(false, Ordering::SeqCst);
            Ok(PermissionDecision::Allow { answers: None })
        }
    }

    #[tokio::test]
    async fn an_allow_that_arrives_after_the_attempt_settled_is_a_deny() {
        let auth = Arc::new(SettlesWhileDeciding {
            live: std::sync::atomic::AtomicBool::new(true),
        });
        let backend = backend(auth, true, 1_000);
        let response = ask(&backend, "t1", json!({"command": "ls"})).await;
        assert_eq!(response["behavior"], "deny");
        assert_eq!(response["message"], "attempt no longer live");
    }

    #[tokio::test]
    async fn an_allow_that_arrives_after_cancellation_is_a_deny() {
        let auth = authority(Some(PermissionDecision::Allow { answers: None }), 50);
        let backend = backend(auth, true, 1_000);
        let token = backend.cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            token.cancel();
        });
        let response = ask(&backend, "t1", json!({"command": "ls"})).await;
        assert_eq!(response["behavior"], "deny");
        assert_eq!(response["message"], "attempt cancelled");
    }

    #[tokio::test]
    async fn every_failure_is_a_well_formed_deny() {
        let failing = backend(authority(None, 0), true, 1_000);
        assert_eq!(ask(&failing, "t1", json!({})).await["behavior"], "deny");
        let slow = backend(
            authority(Some(PermissionDecision::Allow { answers: None }), 200),
            true,
            20,
        );
        let timed_out = ask(&slow, "t1", json!({})).await;
        assert_eq!(timed_out["behavior"], "deny");
        assert!(
            timed_out["message"]
                .as_str()
                .unwrap()
                .contains("no decision")
        );
        assert!(slow.parked_ms() > 0, "the wait is credited as a park");
        slow.revoke();
        assert_eq!(ask(&slow, "t2", json!({})).await["behavior"], "deny");
    }

    #[tokio::test]
    async fn the_default_authority_denies_and_the_tool_is_absent_when_off() {
        struct Legacy;
        #[async_trait]
        impl BrokerAuthority for Legacy {
            fn attempt_generation(&self) -> Option<u64> {
                Some(1)
            }
            async fn authorize(&self, _: &BrokerInvocation, _: &Value) -> Result<(), BrokerDenial> {
                Ok(())
            }
            async fn execute(
                &self,
                _: &BrokerInvocation,
                _: Value,
            ) -> Result<BrokerExecuted, BrokerDenial> {
                unreachable!()
            }
        }
        let on = backend(Arc::new(Legacy), true, 1_000);
        let response = ask(&on, "t1", json!({})).await;
        assert_eq!(response["behavior"], "deny");
        assert!(
            response["message"]
                .as_str()
                .unwrap()
                .contains("permission_host_unavailable")
        );
        let off = backend(Arc::new(Legacy), false, 1_000);
        let listed = off.list_tools(&scope()).await.unwrap();
        assert!(
            !listed
                .iter()
                .any(|t| t.definition.name == PERMISSION_PROMPT_TOOL)
        );
        let refused = off
            .call_tool(PERMISSION_PROMPT_TOOL, args("t1", json!({})), &scope())
            .await
            .unwrap();
        assert_eq!(
            refused.is_error,
            Some(true),
            "unknown tool when the host is off"
        );
    }

    #[tokio::test]
    async fn an_empty_catalog_is_admitted_only_with_the_permission_host() {
        let host_only = BrokerBackend::new_with_options(
            "task",
            "att",
            "agentkit",
            vec![],
            BrokerLimits::default(),
            authority(None, 0),
            CancellationToken::new(),
            BrokerOptions {
                permission_prompt: true,
            },
        )
        .expect("permission host alone is a valid broker");
        let listed = host_only.list_tools(&scope()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].definition.name, PERMISSION_PROMPT_TOOL);
        assert!(host_only.cli_tool_names().is_empty());
    }

    #[test]
    fn the_reserved_name_is_refused_in_a_catalog() {
        let refused = BrokerBackend::new(
            "task",
            "att",
            "agentkit",
            vec![BrokerToolDefinition {
                name: PERMISSION_PROMPT_TOOL.into(),
                description: "x".into(),
                input_schema: json!({"type": "object"}),
                writes: false,
            }],
            BrokerLimits::default(),
            authority(None, 0),
            CancellationToken::new(),
        );
        assert!(refused.is_err());
    }

    #[test]
    fn malformed_requests_are_denied_not_errors() {
        for bad in [
            json!({}),
            json!({"tool_name": "Bash", "tool_use_id": "t"}),
            json!({"tool_name": "Bash", "input": {}}),
            json!({"tool_name": "", "tool_use_id": "t", "input": {}}),
            json!({"tool_name": "Bash", "tool_use_id": "t", "input": "ls"}),
        ] {
            let response = parse_request(&bad).unwrap_err();
            assert_eq!(response["behavior"], "deny", "{bad}");
        }
    }

    #[test]
    fn allow_echoes_the_exact_input_and_answers_only_for_questions() {
        let input = json!({"command": "ls"});
        let allowed = response_for("Bash", &input, PermissionDecision::Allow { answers: None });
        assert_eq!(
            allowed,
            json!({"behavior": "allow", "updatedInput": {"command": "ls"}})
        );
        let smuggled = response_for(
            "Bash",
            &input,
            PermissionDecision::Allow {
                answers: Some(json!({"q": "a"})),
            },
        );
        assert_eq!(smuggled["behavior"], "deny");
        let questions = json!({"questions": [{"question": "Color?"}]});
        let answered = response_for(
            ASK_USER_QUESTION,
            &questions,
            PermissionDecision::Allow {
                answers: Some(json!({"Color?": "Red"})),
            },
        );
        assert_eq!(answered["updatedInput"]["answers"]["Color?"], "Red");
        assert_eq!(
            answered["updatedInput"]["questions"],
            questions["questions"]
        );
        let denied = response_for(
            "Bash",
            &input,
            PermissionDecision::Deny {
                message: "no".into(),
            },
        );
        assert_eq!(denied, json!({"behavior": "deny", "message": "no"}));
    }
}
