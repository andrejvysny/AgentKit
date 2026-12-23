//! Conformance suite for `agentkit_core::SessionToolContributor` (ADR 0050,
//! consolidation decision C1). Every contributor, static or a pack, must
//! show the same three guarantees once assembled:
//!
//! - a tool name contributed twice is refused;
//! - the assembled order does not depend on contributor order or on how
//!   often the session assembles, so the prompt prefix stays cache-stable
//!   (ADR 0028);
//! - a deferred tool that joins after admission (a late contributor, listed
//!   in the deferred catalog and run through `tool_call`) meets the same
//!   authorization as a tool the session listed eagerly: allowed alike,
//!   refused alike, and never callable around it.
//!
//! The fixture builds a contributor around tool bodies the suite owns, so
//! the suite sees each run. The authorization path is the one
//! [`ToolAssembly::into_registry`] applies to every assembled tool.

use agentkit_core::{
    AssembledTool, AvailabilityContext, ChatProvider, ChatRequest, Classification, CoreError,
    DirectSet, EffectClass, NetClass, ProviderEvent, ProviderStream, RunOptions,
    SessionToolContributor, Tool, ToolCall, ToolContext, ToolDefinition, ToolLoadMode,
    ToolRegistry, ToolResult, ToolSurface, assemble_tools, run_chat,
};
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// Builds a contributor that offers exactly `tools`, unchanged.
pub trait ContributorFixture: Send + Sync {
    fn contributor(&self, tools: Vec<Arc<dyn Tool>>) -> Arc<dyn SessionToolContributor>;
}

type Log = Arc<Mutex<Vec<String>>>;

fn definition(name: &str) -> ToolDefinition {
    serde_json::from_value(json!({
        "name": name, "version": "1", "effect": "read", "capability": "output.read",
        "description": format!("{name} reads a note."),
        "inputSchema": {"type": "object",
            "properties": {"note": {"type": "string"}},
            "required": ["note"], "additionalProperties": false}
    }))
    .expect("a valid definition")
}

/// A tool body that records each run as `name:arguments`.
struct Body {
    definition: ToolDefinition,
    ran: Log,
}

#[async_trait]
impl Tool for Body {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn execute(&self, context: ToolContext, input: Value) -> Result<ToolResult, CoreError> {
        self.ran
            .lock()
            .expect("log")
            .push(format!("{}:{input}", self.definition.name));
        Ok(ToolResult {
            ok: true,
            data: Some(json!({"read": true})),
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

fn bodies(names: &[&str], ran: &Log) -> Vec<Arc<dyn Tool>> {
    names
        .iter()
        .map(|name| {
            Arc::new(Body {
                definition: definition(name),
                ran: ran.clone(),
            }) as Arc<dyn Tool>
        })
        .collect()
}

/// The host's authorization path: records every call it decides and
/// refuses the names in `denied`.
#[derive(Default)]
struct Authorizer {
    denied: BTreeSet<String>,
    decided: Log,
}

struct Authorized {
    inner: Arc<dyn Tool>,
    authorizer: Arc<Authorizer>,
}

#[async_trait]
impl Tool for Authorized {
    fn definition(&self) -> &ToolDefinition {
        self.inner.definition()
    }
    fn loading(&self) -> agentkit_core::ToolLoading {
        self.inner.loading()
    }
    fn toolset(&self) -> Option<&str> {
        self.inner.toolset()
    }
    async fn execute(&self, context: ToolContext, input: Value) -> Result<ToolResult, CoreError> {
        let name = &self.inner.definition().name;
        self.authorizer
            .decided
            .lock()
            .expect("log")
            .push(format!("{name}:{input}"));
        if self.authorizer.denied.contains(name) {
            return Err(CoreError::new("tool_denied", "The host refused this tool."));
        }
        self.inner.execute(context, input).await
    }
}

fn authorize(authorizer: &Arc<Authorizer>) -> impl Fn(&AssembledTool) -> Arc<dyn Tool> + '_ {
    move |assembled| {
        Arc::new(Authorized {
            inner: assembled.spec.tool().clone(),
            authorizer: authorizer.clone(),
        }) as Arc<dyn Tool>
    }
}

fn context() -> AvailabilityContext {
    AvailabilityContext {
        has_primary_binding: true,
    }
}

async fn duplicate_names_are_refused<T: ContributorFixture>(fixture: Arc<T>) {
    let ran = Log::default();
    let first = fixture.contributor(bodies(&["notes_read", "notes_list"], &ran));
    let second = fixture.contributor(bodies(&["notes_read"], &ran));
    let refused = assemble_tools(&[first, second], &context()).await;
    match refused {
        Err(agentkit_core::ContributionError::DuplicateName { name, .. }) => {
            assert_eq!(name, "notes_read");
        }
        other => panic!("a duplicate name must be refused, got {other:?}"),
    }
}

async fn ordering_is_deterministic<T: ContributorFixture>(fixture: Arc<T>) {
    let ran = Log::default();
    let make = || {
        (
            fixture.contributor(bodies(&["zeta_read", "alpha_read"], &ran)),
            fixture.contributor(bodies(&["mid_read"], &ran)),
        )
    };
    let (a, b) = make();
    let forward = assemble_tools(&[a, b], &context())
        .await
        .expect("assembles");
    let (a, b) = make();
    let backward = assemble_tools(&[b, a], &context())
        .await
        .expect("assembles");
    let (a, b) = make();
    let again = assemble_tools(&[a, b], &context())
        .await
        .expect("assembles");
    assert_eq!(
        forward.names(),
        ["alpha_read", "mid_read", "zeta_read"],
        "name order"
    );
    assert_eq!(forward.names(), backward.names());
    assert_eq!(forward.names(), again.names());
    let manifest = |assembly: agentkit_core::ToolAssembly| {
        let authorizer = Arc::new(Authorizer::default());
        let registry = assembly
            .into_registry(authorize(&authorizer))
            .expect("registers");
        let surface = ToolSurface::reconcile(None, &registry.definitions());
        serde_json::to_string(surface.manifest.definitions()).expect("serializes")
    };
    let bytes = manifest(forward);
    assert_eq!(bytes, manifest(backward), "same manifest bytes");
    assert_eq!(bytes, manifest(again), "same manifest bytes");
}

async fn specs_are_classified_by_the_table<T: ContributorFixture>(fixture: Arc<T>) {
    let ran = Log::default();
    let contributor = fixture.contributor(bodies(&["notes_read"], &ran));
    let assembly = assemble_tools(std::slice::from_ref(&contributor), &context())
        .await
        .expect("assembles");
    let [tool] = assembly.tools.as_slice() else {
        panic!("one tool, got {:?}", assembly.names());
    };
    assert_eq!(tool.namespace, contributor.namespace());
    assert_eq!(tool.spec.effect(), EffectClass::Read);
    assert_eq!(tool.spec.net(), NetClass::Local);
    assert_eq!(tool.spec.load(), &ToolLoadMode::Direct);
    assert_eq!(tool.spec.identity(&tool.namespace).version, "1");
    assert_eq!(tool.spec.schema()["required"], json!(["note"]));
}

/// What one call did.
#[derive(Debug, PartialEq)]
struct Observed {
    decided: Vec<String>,
    ran: Vec<String>,
    failures: Vec<Value>,
    succeeded: usize,
}

/// A provider that emits `calls` once, then stops.
struct Once {
    calls: Vec<ToolCall>,
    turns: Mutex<usize>,
}

impl ChatProvider for Once {
    fn id(&self) -> &str {
        "conformance"
    }
    fn stream_chat(&self, _: ChatRequest, _: CancellationToken) -> ProviderStream {
        let mut turns = self.turns.lock().expect("turns");
        *turns += 1;
        let event = if *turns == 1 {
            ProviderEvent::Completed {
                content: String::new(),
                tool_calls: self.calls.clone(),
                finish_reason: "tool_calls".into(),
            }
        } else {
            ProviderEvent::Completed {
                content: "done".into(),
                tool_calls: vec![],
                finish_reason: "stop".into(),
            }
        };
        Box::pin(futures::stream::iter([Ok(event)]))
    }
}

enum Route {
    /// The eagerly listed tool, called by name.
    Eager,
    /// The late tool, called through `tool_call`.
    LateThroughToolCall,
    /// The late tool, called by name although it is deferred.
    LateByName,
}

const EAGER: &str = "notes_read";
const LATE: &str = "late_read";

/// A session admitted with `EAGER` only; on the next turn a late
/// contributor adds `LATE`, which joins the deferred catalog. One call is
/// made along `route`.
async fn observe<T: ContributorFixture>(fixture: &T, denied: &[&str], route: Route) -> Observed {
    let ran = Log::default();
    let authorizer = Arc::new(Authorizer {
        denied: denied.iter().map(|name| (*name).to_owned()).collect(),
        decided: Log::default(),
    });
    // Admission: the eager contributor, with the meta tools kept because a
    // contributor may join late.
    let eager = fixture.contributor(bodies(&[EAGER], &ran));
    let admitted = assemble_tools(std::slice::from_ref(&eager), &context())
        .await
        .expect("assembles");
    let mut first = admitted
        .into_registry(authorize(&authorizer))
        .expect("registers");
    first.install_meta_tools().expect("meta tools");
    let classification = Classification {
        direct: DirectSet::names([EAGER]),
        keep_meta: true,
        ..Classification::default()
    };
    let admission = ToolSurface::reconcile_with(None, &first.definitions(), Some(&classification));
    let manifest = admission.manifest.definitions().to_vec();
    assert!(
        manifest.iter().any(|d| d.name == "tool_call") && manifest.iter().any(|d| d.name == EAGER),
        "the admitted manifest lists the eager tool and the meta tools"
    );
    // The next turn: the late contributor answers; the manifest stays.
    let late = fixture.contributor(bodies(&[LATE], &ran));
    let turn = assemble_tools(&[eager, late], &context())
        .await
        .expect("assembles");
    let mut registry: ToolRegistry = turn
        .into_registry(authorize(&authorizer))
        .expect("registers");
    registry.install_meta_tools().expect("meta tools");
    let late_definition = registry
        .get(LATE)
        .expect("the late tool is registered")
        .definition()
        .clone();
    assert!(
        !manifest.iter().any(|d| d.name == LATE),
        "the late tool is not in the frozen manifest"
    );
    registry.freeze_surface(manifest, vec![LATE.to_owned()]);
    registry.freeze_catalog(&[late_definition]);
    let arguments = json!({"note": "n1"});
    let call = match route {
        Route::Eager => ToolCall {
            id: "call-1".into(),
            name: EAGER.into(),
            arguments_json: arguments.to_string(),
        },
        Route::LateThroughToolCall => ToolCall {
            id: "call-1".into(),
            name: "tool_call".into(),
            arguments_json: json!({"name": LATE, "arguments": arguments}).to_string(),
        },
        Route::LateByName => ToolCall {
            id: "call-1".into(),
            name: LATE.into(),
            arguments_json: arguments.to_string(),
        },
    };
    let handle = run_chat(
        RunOptions {
            request: ChatRequest {
                model: "m".into(),
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(Once {
            calls: vec![call],
            turns: Mutex::new(0),
        }),
        Arc::new(registry),
    );
    let events: Vec<Value> = handle
        .events
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|event| serde_json::to_value(event).expect("event serializes"))
        .collect();
    let of = |kind: &str| -> Vec<Value> {
        events
            .iter()
            .filter(|event| event["type"] == kind)
            .map(|event| event["data"].clone())
            .collect()
    };
    let decided = authorizer.decided.lock().expect("log").clone();
    let ran = ran.lock().expect("log").clone();
    Observed {
        decided,
        ran,
        failures: of("run.tool.failed")
            .iter()
            .map(|failure| failure["errorCode"].clone())
            .collect(),
        succeeded: of("run.tool.succeeded").len(),
    }
}

/// Replace the tool name in each record so two routes compare.
fn anonymous(observed: Observed) -> Observed {
    let strip = |entries: Vec<String>| {
        entries
            .into_iter()
            .map(|entry| {
                entry
                    .split_once(':')
                    .map(|(_, rest)| rest.to_owned())
                    .unwrap_or(entry)
            })
            .collect()
    };
    Observed {
        decided: strip(observed.decided),
        ran: strip(observed.ran),
        ..observed
    }
}

async fn a_late_deferred_tool_is_allowed_like_an_eager_one<T: ContributorFixture>(fixture: Arc<T>) {
    let eager = observe(fixture.as_ref(), &[], Route::Eager).await;
    let late = observe(fixture.as_ref(), &[], Route::LateThroughToolCall).await;
    assert_eq!(eager.decided, [format!("{EAGER}:{{\"note\":\"n1\"}}")]);
    assert_eq!(late.decided, [format!("{LATE}:{{\"note\":\"n1\"}}")]);
    assert_eq!(eager.succeeded, 1);
    assert_eq!(anonymous(eager), anonymous(late));
}

async fn a_late_deferred_tool_is_refused_like_an_eager_one<T: ContributorFixture>(fixture: Arc<T>) {
    let denied = [EAGER, LATE];
    let eager = observe(fixture.as_ref(), &denied, Route::Eager).await;
    let late = observe(fixture.as_ref(), &denied, Route::LateThroughToolCall).await;
    assert!(eager.ran.is_empty() && late.ran.is_empty(), "no body runs");
    assert_eq!(eager.failures.len(), 1, "the refusal is a failed call");
    assert_eq!(anonymous(eager), anonymous(late));
}

async fn a_late_deferred_tool_is_not_callable_around_the_catalog<T: ContributorFixture>(
    fixture: Arc<T>,
) {
    let observed = observe(fixture.as_ref(), &[], Route::LateByName).await;
    assert!(observed.ran.is_empty(), "the body did not run");
    assert!(observed.decided.is_empty(), "nothing reached the tool");
    assert_eq!(observed.succeeded, 0);
    assert_eq!(observed.failures.len(), 1, "the call is refused");
}

suite!(
    "tool contributor",
    ContributorFixture,
    duplicate_names_are_refused,
    ordering_is_deterministic,
    specs_are_classified_by_the_table,
    a_late_deferred_tool_is_allowed_like_an_eager_one,
    a_late_deferred_tool_is_refused_like_an_eager_one,
    a_late_deferred_tool_is_not_callable_around_the_catalog,
);
