//! `Coding` profile at the executor (ADR 0043, AGENTKIT-199).
//!
//! A Coding turn runs the vendor CLI's own built-in tools in the granted
//! workspace. Every permission decision the CLI does not settle from the
//! pinned rules goes to the broker's permission prompt tool, so a Coding
//! turn always has a broker, even with no governed tools of its own. The
//! consumer's factory sees `permission_prompt` and must start the broker
//! with the host on; a broker without it is refused before the plan, since
//! the CLI would otherwise run with every prompt silently denied.
//!
//! A Coding turn bound to a sandbox workspace (ADR 0050) is different: the
//! CLI loads no built-in tool, its broker serves the sandbox tools and no
//! permission host, and the init frame's tool list must be exactly a subset
//! of what the broker serves. Anything else fails the attempt closed with
//! [`FailureClass::ToolSurfaceMismatch`], on every attempt, resumed ones
//! included.

use agentkit_native::{
    AttemptBrokerHandle, FailureClass, NativeEvent, NativeExecutionTarget, NativeProfile,
    NativeTerminalOutcome,
};

/// Profiles whose attempts run behind a per-attempt broker.
pub(crate) fn needs_broker(profile: NativeProfile) -> bool {
    matches!(profile, NativeProfile::OwnedMcpChat | NativeProfile::Coding)
}

/// Whether `target` is a Coding target bound to a sandbox workspace.
pub(crate) fn is_bound(target: &NativeExecutionTarget) -> bool {
    target.profile == NativeProfile::Coding
        && target
            .coding
            .as_ref()
            .is_some_and(agentkit_native::CodingPolicy::is_bound)
}

/// Whether the broker must serve the permission prompt tool: host-mode
/// Coding only. A bound turn's approvals live inside its broker tools.
pub(crate) fn needs_permission_host(target: &NativeExecutionTarget) -> bool {
    target.profile == NativeProfile::Coding && !is_bound(target)
}

/// A Coding broker whose permission host does not match the target: a
/// host-mode broker without it (the factory ignored
/// [`crate::AttemptBrokerContext::permission_prompt`]), or a bound broker
/// that serves one anyway. `None` when the broker fits.
pub(crate) fn permission_host_misfit(
    target: &NativeExecutionTarget,
    broker: &dyn AttemptBrokerHandle,
) -> Option<(&'static str, &'static str)> {
    let served = broker.spec().permission_prompt_tool.is_some();
    if needs_permission_host(target) && !served {
        return Some((
            "permission_host_unavailable",
            "the Coding broker does not serve the permission prompt tool",
        ));
    }
    if is_bound(target) && served {
        return Some((
            "coding_sandbox_permission_host_present",
            "a sandbox-bound Coding broker must not serve a permission prompt tool",
        ));
    }
    None
}

/// Fail-closed check of a bound turn's vendor tool surface (ADR 0050
/// section 1, "Tool surface check"). Inactive for every other target.
pub(crate) struct ToolSurfaceGate {
    /// The broker's exact tool names; `None` when the target is not bound.
    allowed: Option<Vec<String>>,
    /// An init frame was checked on this attempt.
    checked: bool,
    failure: Option<String>,
}

/// Most foreign names quoted in a failure message.
const QUOTED_NAMES: usize = 8;

impl ToolSurfaceGate {
    pub(crate) fn new(
        target: &NativeExecutionTarget,
        broker: Option<&std::sync::Arc<dyn AttemptBrokerHandle>>,
    ) -> Self {
        let allowed = is_bound(target).then(|| {
            // A bound turn always has a broker (`needs_broker`); without one
            // nothing is allowed, so any reported tool fails.
            broker.map_or_else(Vec::new, |b| b.spec().broker_tool_names)
        });
        ToolSurfaceGate {
            allowed,
            checked: false,
            failure: None,
        }
    }

    /// Checks an init frame. Returns true exactly when this event newly
    /// failed the gate, so the caller interrupts the child once.
    pub(crate) fn observe(&mut self, event: &NativeEvent) -> bool {
        let (Some(allowed), NativeEvent::Init { observed_tools, .. }) = (&self.allowed, event)
        else {
            return false;
        };
        self.checked = true;
        if self.failure.is_some() {
            return false;
        }
        self.failure = match observed_tools {
            None => Some(
                "the vendor init frame reported no tool list; a sandbox-bound turn \
                 cannot prove its built-in tools are off"
                    .to_owned(),
            ),
            Some(tools) => {
                let foreign: Vec<&str> = tools
                    .iter()
                    .filter(|name| !allowed.contains(name))
                    .map(String::as_str)
                    .collect();
                (!foreign.is_empty()).then(|| {
                    let quoted: Vec<&str> = foreign.iter().take(QUOTED_NAMES).copied().collect();
                    format!(
                        "the vendor loaded {} tool(s) its sandbox broker does not serve: {}{}",
                        foreign.len(),
                        quoted.join(", "),
                        if foreign.len() > QUOTED_NAMES {
                            ", ..."
                        } else {
                            ""
                        }
                    )
                })
            }
        };
        self.failure.is_some()
    }

    pub(crate) fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// A bound turn whose surface was never checked (no init frame) cannot
    /// complete: the result would come from an unverified tool surface.
    pub(crate) fn settle(&self, outcome: NativeTerminalOutcome) -> NativeTerminalOutcome {
        match outcome {
            NativeTerminalOutcome::Completed { .. } if self.allowed.is_some() && !self.checked => {
                NativeTerminalOutcome::Failed {
                    class: FailureClass::ToolSurfaceMismatch,
                    message: "the vendor completed without an init frame; a sandbox-bound \
                              turn's tool surface was never checked"
                        .to_owned(),
                    partial_text: None,
                }
            }
            other => other,
        }
    }
}
