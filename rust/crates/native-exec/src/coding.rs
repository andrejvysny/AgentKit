//! `Coding` profile at the executor (ADR 0043, AGENTKIT-199).
//!
//! A Coding turn runs the vendor CLI's own built-in tools in the granted
//! workspace. Every permission decision the CLI does not settle from the
//! pinned rules goes to the broker's permission prompt tool, so a Coding
//! turn always has a broker, even with no governed tools of its own. The
//! consumer's factory sees `permission_prompt` and must start the broker
//! with the host on; a broker without it is refused before the plan, since
//! the CLI would otherwise run with every prompt silently denied.

use agentkit_native::NativeProfile;

/// Profiles whose attempts run behind a per-attempt broker.
pub(crate) fn needs_broker(profile: NativeProfile) -> bool {
    matches!(profile, NativeProfile::OwnedMcpChat | NativeProfile::Coding)
}

/// Whether the broker must serve the permission prompt tool.
pub(crate) fn needs_permission_host(profile: NativeProfile) -> bool {
    profile == NativeProfile::Coding
}

/// A Coding broker that came back without the permission host: the
/// factory ignored [`crate::AttemptBrokerContext::permission_prompt`].
pub(crate) fn permission_host_missing(
    profile: NativeProfile,
    broker: &dyn agentkit_native::AttemptBrokerHandle,
) -> bool {
    needs_permission_host(profile) && broker.spec().permission_prompt_tool.is_none()
}
