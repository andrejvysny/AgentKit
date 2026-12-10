//! The tool classification table (ADR 0050, consolidation decision C1): the
//! one place that decides a contributed tool's effect class, net class and
//! load mode. ADR 0031 (deferred tools) and ADR 0033 (toolsets) define the
//! load modes; the contract `effect` field and the capability vocabulary of
//! [`crate::permission`] define the other two axes. The doc table in ADR
//! 0050 is rendered by [`classification_table_markdown`], and a test keeps
//! the two equal.

use crate::permission::{ToolClass, classify_capability};
use crate::{ToolDefinition, ToolLoading};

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
