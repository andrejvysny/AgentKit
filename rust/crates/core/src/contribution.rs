//! The tool contribution contract (ADR 0050, consolidation decision C1).
//!
//! A [`ToolContributor`] yields [`ToolSpec`]s: a tool with its stable
//! identity, its schema, an availability predicate and its classification
//! (effect class, net class, load mode) from the one table in
//! [`classification`]. [`assemble`] turns contributors into one ordered,
//! de-duplicated [`ToolAssembly`], and [`ToolAssembly::into_registry`] builds
//! the [`ToolRegistry`] with every tool passed through the host's one
//! authorization wrapper, whether the tool is direct, deferred or joins
//! after the session's surface froze.

mod classification;

pub use classification::{
    CONNECTED_TOOL_PREFIX, EFFECT_TABLE, EffectClass, EffectDeclaration, NetClass, ToolEffect,
    ToolLoadMode, classification_table_markdown, declare_effects, effect_class, load_mode,
    net_class,
};

use crate::{LegacyName, RegistryError, Tool, ToolRegistry, Toolset};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// Why a contribution or an assembly was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContributionError {
    /// Two specs, from one contributor or two, share a name.
    #[error("tool name {name} is contributed by both {first} and {second}")]
    DuplicateName {
        name: String,
        first: String,
        second: String,
    },
    /// The tool's `effect` is outside the contract vocabulary.
    #[error("tool {name} declares effect {effect}, which is neither read nor write")]
    UnknownEffect { name: String, effect: String },
    /// The capability has no authority-effect declaration; callers must
    /// refuse it or add an explicit declaration before policy evaluation.
    #[error("tool {name} has unclassified capability {capability}")]
    UnclassifiedCapability { name: String, capability: String },
    /// The contributor could not answer; the context is the reason.
    #[error("contributor {namespace} failed: {reason}")]
    Failed { namespace: String, reason: String },
}

/// Failure while applying host authorization to an assembled tool set.
#[derive(Debug, thiserror::Error)]
pub enum ToolAssemblyError {
    #[error(transparent)]
    Contribution(#[from] ContributionError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

/// A tool's stable identity: the contributor's namespace, the canonical name
/// and the definition version.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolIdentity {
    pub namespace: String,
    pub name: String,
    pub version: String,
}

/// What an availability predicate may read about the session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AvailabilityContext {
    /// The session is bound to a primary target (a chat, a workspace).
    pub has_primary_binding: bool,
}

/// When a spec may join a session.
#[derive(Clone, Default)]
pub enum Availability {
    #[default]
    Always,
    /// Only in a session with a primary binding.
    WithBinding,
    /// A predicate the contributor owns.
    When(Arc<dyn Fn(&AvailabilityContext) -> bool + Send + Sync>),
}

impl Availability {
    pub fn admits(&self, context: &AvailabilityContext) -> bool {
        match self {
            Self::Always => true,
            Self::WithBinding => context.has_primary_binding,
            Self::When(predicate) => predicate(context),
        }
    }
}

impl fmt::Debug for Availability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Always => f.write_str("Always"),
            Self::WithBinding => f.write_str("WithBinding"),
            Self::When(_) => f.write_str("When(..)"),
        }
    }
}

/// One contributed tool with its classification.
#[derive(Clone)]
pub struct ToolSpec {
    tool: Arc<dyn Tool>,
    effect: EffectClass,
    effects: EffectDeclaration,
    net: NetClass,
    load: ToolLoadMode,
    availability: Availability,
}

impl ToolSpec {
    /// Classify `tool` by the table. Refused when its `effect` is outside
    /// the contract vocabulary.
    pub fn new(tool: Arc<dyn Tool>) -> Result<Self, ContributionError> {
        let definition = tool.definition();
        let effect =
            effect_class(&definition.effect).ok_or_else(|| ContributionError::UnknownEffect {
                name: definition.name.clone(),
                effect: definition.effect.clone(),
            })?;
        let net = net_class(definition);
        let effects = declare_effects(&definition.name, &definition.capability, &definition.effect);
        let load = load_mode(tool.loading(), tool.toolset());
        Ok(Self {
            tool,
            effect,
            effects,
            net,
            load,
            availability: Availability::Always,
        })
    }

    pub fn with_availability(mut self, availability: Availability) -> Self {
        self.availability = availability;
        self
    }

    pub fn name(&self) -> &str {
        &self.tool.definition().name
    }

    pub fn identity(&self, namespace: &str) -> ToolIdentity {
        let definition = self.tool.definition();
        ToolIdentity {
            namespace: namespace.to_owned(),
            name: definition.name.clone(),
            version: definition.version.clone(),
        }
    }

    /// The input schema the model is offered.
    pub fn schema(&self) -> &Value {
        &self.tool.definition().input_schema
    }

    pub fn tool(&self) -> &Arc<dyn Tool> {
        &self.tool
    }

    pub fn effect(&self) -> EffectClass {
        self.effect
    }

    /// Authority-relevant side effects, derived from the declared
    /// capability. `Unclassified` means policy must refuse or explicitly
    /// handle this contributor before allowing execution.
    pub fn effects(&self) -> &EffectDeclaration {
        &self.effects
    }

    pub fn net(&self) -> NetClass {
        self.net
    }

    pub fn load(&self) -> &ToolLoadMode {
        &self.load
    }

    pub fn availability(&self) -> &Availability {
        &self.availability
    }
}

impl fmt::Debug for ToolSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolSpec")
            .field("name", &self.name())
            .field("effect", &self.effect)
            .field("net", &self.net)
            .field("load", &self.load)
            .field("availability", &self.availability)
            .finish()
    }
}

/// A source of tools for a session (ADR 0050). Packs implement it; the host
/// assembles contributors with [`assemble`].
#[async_trait]
pub trait ToolContributor: Send + Sync {
    /// The contributor's namespace: lowercase, stable, part of each tool's
    /// identity.
    fn namespace(&self) -> &str;
    /// The toolsets (card, guide, members) its tools belong to (ADR 0033).
    fn toolsets(&self) -> Vec<Toolset> {
        vec![]
    }
    /// Retired names of its tools; never offered or listed.
    fn legacy_names(&self) -> Vec<LegacyName> {
        vec![]
    }
    /// True when it can add tools after a session's surface froze.
    fn can_join_late(&self) -> bool {
        false
    }
    /// The specs it offers now.
    async fn tool_specs(
        &self,
        context: &AvailabilityContext,
    ) -> Result<Vec<ToolSpec>, ContributionError>;
}

/// A spec the assembly kept, with the namespace that contributed it.
#[derive(Clone, Debug)]
pub struct AssembledTool {
    pub namespace: String,
    pub spec: ToolSpec,
}

/// The assembled result of a session's contributors: one spec per name, in
/// name order whatever order the contributors answered in, so the prompt
/// prefix is cache-stable (ADR 0028).
#[derive(Clone, Debug, Default)]
pub struct ToolAssembly {
    pub tools: Vec<AssembledTool>,
    /// Specs whose availability predicate refused this session, name order.
    pub unavailable: Vec<AssembledTool>,
    pub toolsets: Vec<Toolset>,
    pub legacy_names: Vec<LegacyName>,
    /// Some contributor can add tools after the freeze.
    pub can_join_late: bool,
}

/// Collect every contributor's specs. A name contributed twice is refused,
/// whether by one contributor or by two.
pub async fn assemble(
    contributors: &[Arc<dyn ToolContributor>],
    context: &AvailabilityContext,
) -> Result<ToolAssembly, ContributionError> {
    let mut by_name: BTreeMap<String, AssembledTool> = BTreeMap::new();
    let mut toolsets: BTreeMap<String, Toolset> = BTreeMap::new();
    let mut legacy: BTreeMap<String, LegacyName> = BTreeMap::new();
    let mut can_join_late = false;
    for contributor in contributors {
        let namespace = contributor.namespace().to_owned();
        for spec in contributor.tool_specs(context).await? {
            if let Some(first) = by_name.get(spec.name()) {
                return Err(ContributionError::DuplicateName {
                    name: spec.name().to_owned(),
                    first: first.namespace.clone(),
                    second: namespace,
                });
            }
            by_name.insert(
                spec.name().to_owned(),
                AssembledTool {
                    namespace: namespace.clone(),
                    spec,
                },
            );
        }
        for toolset in contributor.toolsets() {
            match toolsets.entry(toolset.id.clone()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(toolset);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().tools.extend(toolset.tools);
                }
            }
        }
        for name in contributor.legacy_names() {
            legacy.entry(name.old.clone()).or_insert(name);
        }
        can_join_late |= contributor.can_join_late();
    }
    for toolset in toolsets.values_mut() {
        toolset.tools.sort();
        toolset.tools.dedup();
    }
    let (tools, unavailable) = by_name
        .into_values()
        .partition(|tool| tool.spec.availability().admits(context));
    Ok(ToolAssembly {
        tools,
        unavailable,
        toolsets: toolsets.into_values().collect(),
        legacy_names: legacy.into_values().collect(),
        can_join_late,
    })
}

impl ToolAssembly {
    /// Names of the assembled tools, in assembly order.
    pub fn names(&self) -> Vec<String> {
        self.tools
            .iter()
            .map(|tool| tool.spec.name().to_owned())
            .collect()
    }

    /// Refuse to pass an opaque tool into a policy evaluator. This is
    /// intentionally separate from assembly so hosts can migrate existing
    /// contributors and provide an explicit mapping before enforcing it.
    pub fn validate_effect_declarations(&self) -> Result<(), ContributionError> {
        for assembled in &self.tools {
            if !assembled.spec.effects().is_classified() {
                let definition = assembled.spec.tool().definition();
                return Err(ContributionError::UnclassifiedCapability {
                    name: definition.name.clone(),
                    capability: definition.capability.clone(),
                });
            }
        }
        Ok(())
    }

    /// Validate declarations and build the registry. Every classified tool,
    /// direct or deferred, passes through `authorize`: the host's one
    /// authorization path (governance wraps the tool in its guards there).
    /// A wrapper must forward `loading` and `toolset` so the registry sees
    /// the spec's load mode. Opaque capabilities fail before authorization.
    pub fn into_registry<F>(self, authorize: F) -> Result<ToolRegistry, ToolAssemblyError>
    where
        F: Fn(&AssembledTool) -> Arc<dyn Tool>,
    {
        self.validate_effect_declarations()?;
        let mut registry = ToolRegistry::new();
        for toolset in self.toolsets {
            registry.register_toolset(toolset);
        }
        for tool in &self.tools {
            registry.register(authorize(tool))?;
        }
        // After the tools, so a name a contributor still registers wins.
        for name in self.legacy_names {
            registry.register_legacy_name(name);
        }
        Ok(registry)
    }
}
