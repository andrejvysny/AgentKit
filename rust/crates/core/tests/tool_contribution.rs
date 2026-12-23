//! The tool contribution contract (ADR 0050): the classification table,
//! availability and assembly. The behaviour every contributor shares runs
//! in `agentkit_testkit::conformance::tool_contributor`.
use agentkit_core::*;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;

fn definition(name: &str, effect: &str, capability: &str) -> ToolDefinition {
    serde_json::from_value(json!({
        "name": name, "version": "2", "effect": effect, "capability": capability,
        "description": "A tool.",
        "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
    }))
    .unwrap()
}

struct Stub {
    definition: ToolDefinition,
    loading: ToolLoading,
    toolset: Option<&'static str>,
}

#[async_trait]
impl Tool for Stub {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    fn loading(&self) -> ToolLoading {
        self.loading
    }
    fn toolset(&self) -> Option<&str> {
        self.toolset
    }
    async fn execute(&self, _: ToolContext, _: Value) -> Result<ToolResult, CoreError> {
        Err(CoreError::new("unused", "not run"))
    }
}

fn stub(name: &str, effect: &str, capability: &str) -> Arc<Stub> {
    Arc::new(Stub {
        definition: definition(name, effect, capability),
        loading: ToolLoading::Direct,
        toolset: None,
    })
}

#[test]
fn the_table_classifies_effect_net_and_load() {
    let read = ToolSpec::new(stub("read_file", "read", "fs.read")).unwrap();
    assert_eq!(
        (read.effect(), read.net(), read.load()),
        (EffectClass::Read, NetClass::Local, &ToolLoadMode::Direct)
    );
    assert_eq!(read.effects(), &[ToolEffect::FilesystemRead].into());
    let fetch = ToolSpec::new(stub("web_fetch", "read", "net.fetch")).unwrap();
    assert_eq!(fetch.net(), NetClass::Public);
    assert_eq!(
        fetch.effects(),
        &[ToolEffect::Network, ToolEffect::Disclosure].into()
    );
    assert!(fetch.effects().is_classified());
    assert_eq!(
        declare_effects("run_cmd", "process.exec", "write"),
        [
            ToolEffect::Command,
            ToolEffect::Network,
            ToolEffect::Disclosure
        ]
        .into()
    );
    let connected = ToolSpec::new(stub("mcp__notes__list", "read", "notes.read")).unwrap();
    assert_eq!(connected.net(), NetClass::Connected);
    assert_eq!(
        connected.effects(),
        &[ToolEffect::Network, ToolEffect::Disclosure].into()
    );
    assert!(connected.effects().is_classified());
    assert_eq!(
        declare_effects("mcp__notes__delete", "notes.delete", "write"),
        [
            ToolEffect::Network,
            ToolEffect::Disclosure,
            ToolEffect::RemoteMutation
        ]
        .into()
    );
    let write = ToolSpec::new(stub("write_file", "write", "fs.write")).unwrap();
    assert_eq!(write.effect(), EffectClass::Write);
    let deferred = ToolSpec::new(Arc::new(Stub {
        definition: definition("sandbox_run", "write", "process.exec"),
        loading: ToolLoading::Deferred,
        toolset: Some("sandbox"),
    }))
    .unwrap();
    assert_eq!(deferred.load(), &ToolLoadMode::Toolset("sandbox".into()));
    assert_eq!(deferred.load().loading(), ToolLoading::Deferred);
    let bare = ToolSpec::new(Arc::new(Stub {
        definition: definition("late_one", "read", "notes.read"),
        loading: ToolLoading::Deferred,
        toolset: None,
    }))
    .unwrap();
    assert_eq!(bare.load(), &ToolLoadMode::Deferred);
    assert_eq!(
        read.identity("coding"),
        ToolIdentity {
            namespace: "coding".into(),
            name: "read_file".into(),
            version: "2".into(),
        }
    );
}

#[test]
fn effect_declarations_cover_delegation_memory_introspection_and_export() {
    assert_eq!(
        declare_effects("sandbox_export_file", "sandbox.export", "write"),
        [ToolEffect::Export, ToolEffect::Disclosure].into()
    );
    assert_eq!(
        declare_effects("subagent_spawn", "orchestration", "write"),
        [ToolEffect::Delegation].into()
    );
    assert_eq!(
        declare_effects("memory_forget", "memory.write", "write"),
        [ToolEffect::MemoryMutation].into()
    );
    assert_eq!(
        declare_effects("introspection_search", "introspection.search", "read"),
        [ToolEffect::Introspection].into()
    );
    assert_eq!(
        declare_effects("advisor_consult", "advisory.consult", "read"),
        [ToolEffect::Disclosure].into()
    );
    assert_eq!(
        declare_effects("lsp_diagnostics", "code.diagnostics", "read"),
        [ToolEffect::FilesystemRead].into()
    );
    assert_eq!(
        declare_effects("custom_tool", "custom.capability", "read"),
        [ToolEffect::Unclassified].into()
    );
}

#[test]
fn an_effect_outside_the_contract_is_refused() {
    let refused = ToolSpec::new(stub("odd", "delegating", "general")).unwrap_err();
    assert_eq!(
        refused,
        ContributionError::UnknownEffect {
            name: "odd".into(),
            effect: "delegating".into(),
        }
    );
}

#[test]
fn an_empty_effect_is_refused_before_policy_evaluation() {
    let refused = ToolSpec::new(stub("missing_effect", "", "fs.read")).unwrap_err();
    assert_eq!(
        refused,
        ContributionError::UnknownEffect {
            name: "missing_effect".into(),
            effect: String::new(),
        }
    );
}

#[test]
fn the_adr_table_is_the_generated_one() {
    let adr = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../docs/adr/0050-tool-contributor.md"
    ))
    .unwrap();
    let table = classification_table_markdown();
    assert!(
        adr.contains(&table),
        "ADR 0050 must carry the generated table:\n{table}"
    );
}

struct Contributor {
    specs: Vec<ToolSpec>,
    toolsets: Vec<Toolset>,
}

#[async_trait]
impl SessionToolContributor for Contributor {
    fn namespace(&self) -> &str {
        "notes"
    }
    fn toolsets(&self) -> Vec<Toolset> {
        self.toolsets.clone()
    }
    async fn tool_specs(
        &self,
        _: &AvailabilityContext,
    ) -> Result<Vec<ToolSpec>, ContributionError> {
        Ok(self.specs.clone())
    }
}

#[tokio::test]
async fn availability_withholds_a_spec_without_a_binding() {
    let contributor: Arc<dyn SessionToolContributor> = Arc::new(Contributor {
        toolsets: vec![],
        specs: vec![
            ToolSpec::new(stub("notes_list", "read", "notes.read")).unwrap(),
            ToolSpec::new(stub("notes_open", "read", "notes.read"))
                .unwrap()
                .with_availability(Availability::WithBinding),
            ToolSpec::new(stub("notes_never", "read", "notes.read"))
                .unwrap()
                .with_availability(Availability::When(Arc::new(|_| false))),
        ],
    });
    let unbound = assemble_tools(
        std::slice::from_ref(&contributor),
        &AvailabilityContext::default(),
    )
    .await
    .unwrap();
    assert_eq!(unbound.names(), ["notes_list"]);
    let withheld: Vec<&str> = unbound.unavailable.iter().map(|t| t.spec.name()).collect();
    assert_eq!(withheld, ["notes_never", "notes_open"]);
    let bound = assemble_tools(
        &[contributor],
        &AvailabilityContext {
            has_primary_binding: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(bound.names(), ["notes_list", "notes_open"]);
}

#[tokio::test]
async fn one_contributor_naming_a_tool_twice_is_refused() {
    let contributor: Arc<dyn SessionToolContributor> = Arc::new(Contributor {
        toolsets: vec![],
        specs: vec![
            ToolSpec::new(stub("notes_list", "read", "notes.read")).unwrap(),
            ToolSpec::new(stub("notes_list", "read", "notes.read")).unwrap(),
        ],
    });
    let refused = assemble_tools(&[contributor], &AvailabilityContext::default())
        .await
        .unwrap_err();
    assert_eq!(
        refused,
        ContributionError::DuplicateName {
            name: "notes_list".into(),
            first: "notes".into(),
            second: "notes".into(),
        }
    );
}

#[tokio::test]
async fn policy_evaluation_refuses_unclassified_contributor_effects() {
    let contributor: Arc<dyn SessionToolContributor> = Arc::new(Contributor {
        toolsets: vec![],
        specs: vec![ToolSpec::new(stub("notes_list", "read", "notes.read")).unwrap()],
    });
    let assembly = assemble_tools(&[contributor], &AvailabilityContext::default())
        .await
        .unwrap();
    assert_eq!(
        assembly.validate_effect_declarations(),
        Err(ContributionError::UnclassifiedCapability {
            name: "notes_list".into(),
            capability: "notes.read".into(),
        })
    );
    let error =
        match assembly.into_registry(|_| panic!("the authorizer must not see an opaque effect")) {
            Err(error) => error,
            Ok(_) => panic!("opaque effects must be refused"),
        };
    assert!(matches!(
        error,
        ToolAssemblyError::Contribution(ContributionError::UnclassifiedCapability { .. })
    ));
}

#[tokio::test]
async fn shared_toolset_preserves_all_members_in_either_order() {
    let contribution = |name| -> Arc<dyn SessionToolContributor> {
        Arc::new(Contributor {
            specs: vec![ToolSpec::new(stub(name, "read", "fs.read")).unwrap()],
            toolsets: vec![Toolset::new("files", "Files", "Read files").with_tools(&[name])],
        })
    };
    for names in [["read_file", "list_dir"], ["list_dir", "read_file"]] {
        let registry = assemble_tools(&names.map(contribution), &AvailabilityContext::default())
            .await
            .unwrap()
            .into_registry(|tool| tool.spec.tool().clone())
            .unwrap();
        for name in names {
            assert_eq!(registry.toolset_of(name).as_deref(), Some("files"));
        }
    }
}
