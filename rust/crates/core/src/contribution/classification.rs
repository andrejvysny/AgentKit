//! The tool classification table (ADR 0050, consolidation decision C1): the
//! one place that decides a contributed tool's effect class, net class and
//! load mode. ADR 0031 (deferred tools) and ADR 0033 (toolsets) define the
//! load modes; the contract `effect` field and the capability vocabulary of
//! [`crate::permission`] define the other two axes. The doc table in ADR
//! 0050 is rendered by [`classification_table_markdown`], and a test keeps
//! the two equal.

use crate::permission::{ToolClass, classify_capability};
use crate::{ToolDefinition, ToolLoading};
use std::collections::BTreeSet;
use std::ops::Deref;

/// What a tool does to state the host owns, from the contract `effect`
/// field. The vocabulary is closed: anything else is not a contributable
/// tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffectClass {
    Read,
    Write,
}

impl EffectClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// Whether a tool reaches beyond the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NetClass {
    /// No network reach of its own.
    Local,
    /// The public web (search, fetch). Hosts gate it with their own guard.
    Public,
    /// A server the host connected (`mcp__<alias>__<tool>`).
    Connected,
}

/// A tool's declared authority-relevant effects (ADR 0051). These describe
/// what a tool can do, independently of the policy that authorizes a call.
/// `Unclassified` is deliberately retained for custom capabilities so a
/// policy can fail closed instead of treating an unknown tool as harmless.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolEffect {
    FilesystemRead,
    FilesystemWrite,
    Command,
    Network,
    Delegation,
    MemoryMutation,
    Introspection,
    Disclosure,
    Export,
    RemoteMutation,
    Unclassified,
}

/// Canonical effect declaration for a tool definition. More than one effect
/// may apply: a remote tool can both use the network and disclose its input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectDeclaration(BTreeSet<ToolEffect>);

impl EffectDeclaration {
    /// Whether a policy can reason about every declared effect. Callers must
    /// refuse when this is false unless they have an explicit policy for the
    /// opaque capability.
    pub fn is_classified(&self) -> bool {
        !self.0.contains(&ToolEffect::Unclassified)
    }
}

impl FromIterator<ToolEffect> for EffectDeclaration {
    fn from_iter<T: IntoIterator<Item = ToolEffect>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl<const N: usize> From<[ToolEffect; N]> for EffectDeclaration {
    fn from(effects: [ToolEffect; N]) -> Self {
        effects.into_iter().collect()
    }
}

impl Deref for EffectDeclaration {
    type Target = BTreeSet<ToolEffect>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Classify the capability and tool name into the authority effects a policy
/// must consider. Unknown capabilities are marked, never silently dropped.
pub fn declare_effects(name: &str, capability: &str, effect: &str) -> EffectDeclaration {
    let mut effects = BTreeSet::new();
    let connected = name.starts_with(CONNECTED_TOOL_PREFIX);
    match capability {
        "fs.read" | "git.read" | "coding.read" | "code.navigation" | "code.diagnostics"
        | "sandbox.read" => {
            effects.insert(ToolEffect::FilesystemRead);
        }
        "fs.write" | "sandbox.write" => {
            effects.insert(ToolEffect::FilesystemWrite);
        }
        "process.exec" => {
            effects.insert(ToolEffect::Command);
            effects.insert(ToolEffect::Network);
            effects.insert(ToolEffect::Disclosure);
        }
        "sandbox.exec" => {
            effects.insert(ToolEffect::Command);
            // Guest egress is controlled by a separate network profile. The
            // tool's potential must still be visible to the run ceiling.
            effects.insert(ToolEffect::Network);
            effects.insert(ToolEffect::Disclosure);
        }
        "net.search" | "net.fetch" => {
            effects.insert(ToolEffect::Network);
            effects.insert(ToolEffect::Disclosure);
        }
        "sandbox.export" => {
            effects.insert(ToolEffect::Export);
            effects.insert(ToolEffect::Disclosure);
        }
        "orchestration" | "subagent.spawn" => {
            effects.insert(ToolEffect::Delegation);
        }
        "memory.write" => {
            effects.insert(ToolEffect::MemoryMutation);
        }
        "introspection.read" | "introspection.search" | "session.read" | "session.search" => {
            effects.insert(ToolEffect::Introspection);
        }
        "advisory" | "advisory.consult" | "consult" => {
            effects.insert(ToolEffect::Disclosure);
        }
        "plan" | "output.read" | "output.search" | "tools.meta" => {}
        _ => {
            if !connected {
                effects.insert(ToolEffect::Unclassified);
            }
        }
    }
    // Connected tools can disclose data and make network requests even when
    // the remote server uses its own capability vocabulary.
    if connected {
        effects.insert(ToolEffect::Network);
        effects.insert(ToolEffect::Disclosure);
        if effect == "write" {
            effects.insert(ToolEffect::RemoteMutation);
        }
    }
    effects.into_iter().collect()
}

impl NetClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Public => "public",
            Self::Connected => "connected",
        }
    }
}

/// How a tool reaches the model (ADR 0031, ADR 0033).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolLoadMode {
    /// In the tools array every turn, unless the session's direct set says
    /// otherwise.
    Direct,
    /// Listed in the deferred catalog; found with `tool_search` and run with
    /// `tool_call`.
    Deferred,
    /// Deferred, and loaded with its toolset through `toolset_load`.
    Toolset(String),
}

impl ToolLoadMode {
    /// The [`ToolLoading`] hint the registry reads for this mode.
    pub fn loading(&self) -> ToolLoading {
        match self {
            Self::Direct => ToolLoading::Direct,
            Self::Deferred | Self::Toolset(_) => ToolLoading::Deferred,
        }
    }
}

/// The contract `effect` values and their class.
pub const EFFECT_TABLE: &[(&str, EffectClass)] =
    &[("read", EffectClass::Read), ("write", EffectClass::Write)];

/// The name prefix of a connected server's tools.
pub const CONNECTED_TOOL_PREFIX: &str = "mcp__";

/// The effect class of `effect`, or `None` for a value outside the
/// contract vocabulary.
pub fn effect_class(effect: &str) -> Option<EffectClass> {
    EFFECT_TABLE
        .iter()
        .find(|(name, _)| *name == effect)
        .map(|(_, class)| *class)
}

/// The net class of `definition`: a connected server's tool by its name, a
/// public-web tool by the capability [`classify_capability`] judges `Net`,
/// everything else local.
pub fn net_class(definition: &ToolDefinition) -> NetClass {
    if definition.name.starts_with(CONNECTED_TOOL_PREFIX) {
        NetClass::Connected
    } else if classify_capability(&definition.capability) == Some(ToolClass::Net) {
        NetClass::Public
    } else {
        NetClass::Local
    }
}

/// The load mode of a tool from its own hint and the toolset it names. A
/// direct tool stays direct whatever toolset lists it: membership decides
/// which card and guide describe it, not whether the model sees it.
pub fn load_mode(loading: ToolLoading, toolset: Option<&str>) -> ToolLoadMode {
    match (loading, toolset) {
        (ToolLoading::Direct, _) => ToolLoadMode::Direct,
        (ToolLoading::Deferred, Some(id)) => ToolLoadMode::Toolset(id.to_owned()),
        (ToolLoading::Deferred, None) => ToolLoadMode::Deferred,
    }
}

/// The classification table as Markdown, for ADR 0050. Generated from the
/// functions above so the doc cannot drift from the code.
pub fn classification_table_markdown() -> String {
    let mut out = String::from("| Axis | Input | Class |\n|---|---|---|\n");
    for (effect, class) in EFFECT_TABLE {
        out.push_str(&format!(
            "| effect | `effect: \"{effect}\"` | `{}` |\n",
            class.as_str()
        ));
    }
    out.push_str("| effect | any other `effect` | refused |\n");
    out.push_str(&format!(
        "| net | name starts with `{CONNECTED_TOOL_PREFIX}` | `{}` |\n",
        NetClass::Connected.as_str()
    ));
    out.push_str(&format!(
        "| net | capability classified `net` by `permission::classify_capability` | `{}` |\n",
        NetClass::Public.as_str()
    ));
    out.push_str(&format!(
        "| net | anything else | `{}` |\n",
        NetClass::Local.as_str()
    ));
    out.push_str("| load | `Tool::loading()` is `Direct` | `direct` |\n");
    out.push_str("| load | `Deferred`, `Tool::toolset()` names a set | `toolset(<id>)` |\n");
    out.push_str("| load | `Deferred`, no toolset | `deferred` |\n");
    out
}
