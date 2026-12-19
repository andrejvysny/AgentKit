//! The pinned seccomp profile every sandbox container gets, so a runtime
//! upgrade or a daemon-wide setting cannot loosen the syscall filter.
//!
//! Provenance: `seccomp/default.json` of <https://github.com/moby/profiles>
//! at tag `seccomp/v0.3.0` (commit
//! `4b8214fc4971e06172938a1f1554ccff6647ee80`), the version Docker Engine
//! vendors. Apache License 2.0, by the Moby project authors; licence text
//! and notice in `seccomp/LICENSE-moby-profiles.txt` and
//! `seccomp/NOTICE.md`. The upstream
//! file is kept byte for byte in `seccomp/moby-default-v0.3.0.json`; the
//! tests derive the pinned profile from it and compare, so the only
//! differences are the ones listed here.
//!
//! Changes from upstream, all of them removals (default action
//! `SCMP_ACT_ERRNO`, so the result allows a subset of what upstream
//! allows):
//!
//! - `bpf`, `perf_event_open`, `unshare`, `setns` and the unfiltered
//!   `clone` and `clone3` are taken out of the capability-gated allow rules
//!   (`CAP_SYS_ADMIN`, `CAP_BPF`, `CAP_PERFMON`); the two rules left empty
//!   are dropped. The template drops every capability, so those rules never
//!   applied, but now nothing depends on how a runtime evaluates
//!   `includes.caps`.
//! - The `CAP_SYS_ADMIN` exclusion is removed from the `clone` rules that
//!   allow it only without namespace flags, and from the rule that answers
//!   `clone3` with `ENOSYS` (so the C library falls back to `clone`). They
//!   apply whatever the capabilities.
//! - `io_uring_setup`, `io_uring_enter`, `io_uring_register`, `userfaultfd`,
//!   `keyctl`, `add_key` and `request_key` are refused as well. Upstream
//!   v0.3.0 already omits them; the derivation removes them from every allow
//!   rule so a future upstream bump cannot bring them back unnoticed.
//!
//! Delivery depends on the runtime ([`crate::runtime::Engine`], read from
//! `GET /version` before the first create and never guessed):
//!
//! - Docker reads a `seccomp=` value as the profile itself, so the profile
//!   goes inline as `seccomp=<json>`. A value that is not a profile fails
//!   the create (`Decoding seccomp profile failed`), and Docker refuses a
//!   custom profile when the kernel lacks seccomp.
//! - Podman's compatible service before v6.2.0 reads the value as a file
//!   path (and loads the file at create time); from v6.2.0 it reads it as
//!   inline JSON only when it starts with `{`, so a path still works. The
//!   launcher writes the profile to [`FILE_NAME`] in its state directory
//!   before every create (temp file, rename) and sends `seccomp=<path>`.
//!   The state directory is the launcher's own and checked like at startup
//!   before each create, so nobody else can change the file in between.
//!
//! Either way a profile the runtime cannot load fails the create: a
//! container is never started without the pinned profile. Under gVisor
//! (`runsc`) gVisor's own boundary applies; whether it also enforces this
//! profile depends on how runsc is configured (not verified here).

use std::io;
use std::path::Path;

/// The pinned profile (JSON).
pub(crate) const PROFILE: &str = include_str!("seccomp/profile.json");

/// The profile's file in the state directory (Podman delivery).
pub(crate) const FILE_NAME: &str = "seccomp-profile.json";
const TEMP_NAME: &str = "seccomp-profile.json.tmp";

/// How [`PROFILE`] reaches the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// The JSON itself (Docker).
    Inline,
    /// The absolute path of a file holding exactly [`PROFILE`] (Podman).
    File(String),
}

/// The `SecurityOpt` entry that applies [`PROFILE`].
pub(crate) fn security_opt(delivery: &Delivery) -> String {
    match delivery {
        Delivery::Inline => format!("seccomp={PROFILE}"),
        Delivery::File(path) => format!("seccomp={path}"),
    }
}

/// Write [`PROFILE`] as [`FILE_NAME`] in `state_dir` (mode 0600, replaced
/// atomically, never through a link) and answer the file delivery. The
/// directory must already have passed the state-directory check.
pub(crate) fn write_profile(state_dir: &Path) -> io::Result<Delivery> {
    let path = state_dir.join(FILE_NAME);
    let text = path
        .to_str()
        .filter(|text| text.starts_with('/'))
        .ok_or_else(|| io::Error::other("the seccomp profile path is not absolute UTF-8"))?
        .to_string();
    crate::state::write_atomic(state_dir, TEMP_NAME, FILE_NAME, PROFILE.as_bytes())?;
    Ok(Delivery::File(text))
}

#[cfg(test)]
mod tests;
