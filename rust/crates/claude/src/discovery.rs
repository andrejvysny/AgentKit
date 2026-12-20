//! Canonical executable discovery, official auth-status reading and the
//! support matrix (AGENTKIT-109). Versions only ever establish
//! *compatibility*; qualification is recorded evidence from a real
//! qualification run, never an inference from a version string
//! (AGENTKIT-116 qualification-honesty lane).
//!
//! Everything here uses only documented official interfaces:
//! * `<exe> --version` for version identity,
//! * `<exe> auth status` for the authentication route
//!   (`authMethod` ∈ none|claude.ai|oauth_token|api_key|api_key_helper|
//!   third_party, plus `configDirectory`),
//! * a presence/content check of `managed-settings.json` inside the
//!   configuration directory the official status reports.
//!
//! Hard rules (AGENTKIT-109):
//! * NO model invocation: only the two documented read-only subcommand
//!   shapes are ever spawned (a test asserts the exact argv).
//! * NO credential material is ever read: OAuth tokens, keychain entries and
//!   credential files under the configuration directory are off-limits; the
//!   status output is trusted only as a *route* observation. Status is
//!   best-effort: it never proves entitlement, quota, token refresh or
//!   inference success, and parse failure degrades to
//!   [`AuthMode::Unknown`] rather than a fatal refusal.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use agentkit_native::{
    AuthEvidence, AuthMode, ExecutableEvidence, ExecutableLocator, NativeRefusal, PolicyState,
};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Minimum official CLI version this delivery is compatible with
/// (AGENTKIT-109). Below this floor the support matrix marks the driver
/// unqualified; meeting it is compatibility only — qualification requires
/// recorded evidence, see [`ClaudeSupportMatrix::is_qualified`]
/// (AGENTKIT-116 qualification-honesty lane).
pub const QUALIFIED_FLOOR: (u32, u32, u32) = (2, 1, 259);

/// Floor for the `generation` capability (ADR 0043): the first version on
/// which `--no-session-persistence` and `--json-schema` were observed in
/// `claude --help` (2.1.335). Observation only, never qualification.
/// `json-schema-output` has its own floor, [`JSON_SCHEMA_FLOOR`].
pub const GENERATION_FLOOR: (u32, u32, u32) = (2, 1, 335);

/// Floor for `json-schema-output` (ADR 0043 spike Q-08): on 2.1.336,
/// `--json-schema` with `--tools ""` and `--max-turns 1` returned the object
/// as the result text (and `structured_output`) through the CLI's own
/// `StructuredOutput` tool. Capture: `tests/fixtures/live-2.1.336`.
pub const JSON_SCHEMA_FLOOR: (u32, u32, u32) = (2, 1, 336);

/// Floor for the `coding` capability (ADR 0043 spike Q-10, AGENTKIT-199):
/// permission modes with `--permission-prompts host` and a broker prompt
/// tool were observed on 2.1.336. Never `Supported` without a recorded
/// live qualification.
pub const CODING_FLOOR: (u32, u32, u32) = (2, 1, 336);

/// Floor for the `advisor-model` capability (ADR 0049): the oldest
/// installed CLI (2.1.336) whose bundle carries the `advisorModel` settings
/// key, the `advisor_tool_result` block type and the local advisor gate
/// variable the launch pins on advisor turns. Read-only string
/// observations; 2.1.335 was not available to check for the gate variable.
pub const ADVISOR_FLOOR: (u32, u32, u32) = (2, 1, 336);

/// Profile name a `sandboxed-coding` qualification record carries (ADR
/// 0050 acceptance 5). Only a record with exactly this profile, for the
/// exact CLI version on this OS, turns the flag on; an `"all"` record does
/// not, because the bound launch needs its own live checks (no built-in in
/// the init frame, no `@path` expansion, the larger MCP request budget).
pub const SANDBOXED_CODING_PROFILE: &str = "sandboxedCoding";

/// The one CLI version with a recorded live advisor qualification (ADR 0049
/// amendment, run 7): macOS, `plainChat` profile, `sonnet` executor and
/// `opus` advisor, with the driver's launch unchanged. Evidence:
/// `docs/qualification/ADR-0049-advisor-live-2026-12-09.md`.
const ADVISOR_QUALIFIED_VERSION: (u32, u32, u32) = (2, 1, 340);

/// Honest qualification ledger (review §3: minimum feature compatibility is
/// not tested readiness). A capability flag reaches
/// [`agentkit_native::CapabilityState::Supported`] only once a live
/// qualification run is RECORDED here — the run id lives in the entry and
/// its evidence in `docs/qualification/AGENTKIT-118-evidence.md`. Every
/// other floor-satisfying flag is `Capable`: admitted, but never presented
/// as tested. Entries are plain flag names.
///
/// What a record covers: the driver's launch as pinned when the run was
/// recorded, per profile, not a digest of it, so the ledger cannot tell a
/// launch with `showThinkingSummaries`
/// ([`NativeExecutionTarget::reasoning_summaries`](agentkit_native::NativeExecutionTarget::reasoning_summaries))
/// from one without. Every record so far predates the option. It is off by
/// default and an off launch is byte-identical, so those records keep their
/// meaning. A launch with it on is admitted, not covered by a recorded
/// qualification run: it adds one display key to the per-run settings,
/// which live on 2.1.353 changed only the reasoning text (the stream
/// adapter replays a capture of it, which is no qualification).
pub const RECORDED_QUALIFIED: &[&str] = &[];

/// Proof that a real qualification run passed for one exact CLI version
/// string (AGENTKIT-116 qualification-honesty lane). A version merely
/// *observed* — `--version` output, support-matrix or floor membership —
/// is an observation, never qualification. Entries exist only when
/// explicitly recorded through [`ClaudeSupportMatrix::record_qualification`];
/// they are never inferred from version strings or the support matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualificationEvidence {
    /// Exact version string the qualification run observed.
    /// [`ClaudeSupportMatrix::is_qualified`] matches the token before the
    /// first whitespace exactly first, then any patch of the same
    /// `major.minor` (see [`ClaudeSupportMatrix::recorded_qualification_match_for`]).
    pub cli_version: String,
    /// Operating system the qualification run executed on, spelled as
    /// `std::env::consts::OS` (`"linux"`, `"macos"`, `"windows"`).
    /// Qualification NEVER transfers across operating systems (review §3:
    /// a pass on one OS says nothing about another).
    pub os: String,
    /// Launch profile the run exercised: `"all"`, `"plainChat"` or
    /// `"ownedMcpChat"` (review §3: a plain-Chat pass does not qualify
    /// the governed-MCP loop).
    pub profile: String,
    /// When the qualification run completed, as RFC 3339 text supplied by
    /// the recorder — kept caller-provided so the driver never fabricates
    /// timestamps from its own clock.
    pub qualified_at: String,
    /// Where the evidence lives (run id or artifact path), e.g.
    /// `"qualification:AGENTKIT-116"`.
    pub source: String,
}

/// How a [`QualificationMatch`] was found (S-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QualifiedBy {
    /// The record names the observed version itself.
    Exact,
    /// No exact record: the record is for another patch of the same
    /// `major.minor`, accepted by the owner's patch-drift decision. Callers
    /// can show "qualified via <qualified_version>".
    SameMinor {
        /// The recorded version that qualified the observed one.
        qualified_version: String,
    },
}

/// Qualification evidence plus how it matched the observed version (S-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualificationMatch {
    /// The recorded evidence that applies.
    pub evidence: QualificationEvidence,
    /// Exact record, or inferred from the same `major.minor`.
    pub qualified_by: QualifiedBy,
}

/// The version token of a `--version` line: everything before the first
/// whitespace (`"2.1.347 (Claude Code)"` becomes `"2.1.347"`).
fn normalize_cli_version(version: &str) -> &str {
    version.split_whitespace().next().unwrap_or("")
}

/// `major.minor.patch` of a bare token; anything else (extra parts,
/// suffixes such as `-beta`, empty parts) is not a release version.
fn strict_version_triple(token: &str) -> Option<(u32, u32, u32)> {
    let mut parts = token.split('.');
    let mut next = || {
        let part = parts.next()?;
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<u32>().ok())
            .flatten()
    };
    let triple = (next()?, next()?, next()?);
    parts.next().is_none().then_some(triple)
}

/// Process-wide recorded-qualification registry (AGENTKIT-116
/// qualification-honesty lane). Mutable ONLY through
/// [`ClaudeSupportMatrix::record_qualification`] and the durable load path
/// [`ClaudeSupportMatrix::load_qualification_records`] (F13: consumers can
/// repopulate the ledger from durable evidence files instead of relying on
/// same-process recording); the ledger grows as an audit trail of real
/// qualification runs and is never cleared.
static RECORDED_QUALIFICATIONS: Mutex<Vec<QualificationEvidence>> = Mutex::new(Vec::new());

/// Schema-stable JSON shape of one recorded qualification run (F13
/// durable-qualification lane). This is the durable, wire-visible form of
/// [`QualificationEvidence`]: consumers persist it after a real
/// qualification run and hand it back through
/// [`ClaudeSupportMatrix::load_qualification_json`] or
/// [`ClaudeSupportMatrix::load_qualification_file`] so recorded evidence is
/// a supported load path, not process-local magic. The wire fields are
/// exactly `version`, `os`, `profile`, `qualifiedAt`, `source`; unknown
/// extra fields are ignored so the schema can grow without breaking
/// readers, but a missing or wrongly typed required field fails the parse.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct QualificationRecord {
    /// Exact CLI version string the run observed (same verbatim-matching
    /// rules as [`QualificationEvidence::cli_version`]).
    pub version: String,
    /// OS the run executed on, spelled as `std::env::consts::OS`.
    pub os: String,
    /// Launch profile exercised: `"all"`, `"plainChat"`, `"ownedMcpChat"`
    /// or any consumer-defined profile name.
    pub profile: String,
    /// RFC 3339 completion timestamp supplied by the recorder — never the
    /// driver's clock (AGENTKIT-116 honesty lane).
    #[serde(rename = "qualifiedAt")]
    pub qualified_at: String,
    /// Where the evidence lives (run id or artifact path), e.g.
    /// `"qualification:AGENTKIT-116"`.
    pub source: String,
}

impl QualificationRecord {
    /// Refuse inputs that could never be honest evidence (F13): a blank or
    /// whitespace-only `version`, `os`, `profile` or `source`, or a
    /// `qualifiedAt` that is not a well-formed RFC 3339 instant. Durable
    /// loads validate before admitting — garbage is reported, never
    /// laundered into the ledger.
    fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("version", &self.version),
            ("os", &self.os),
            ("profile", &self.profile),
            ("source", &self.source),
        ] {
            if value.trim().is_empty() {
                return Err(format!("{field} must not be empty or whitespace-only"));
            }
        }
        if parse_qualification_timestamp(&self.qualified_at).is_none() {
            return Err(format!(
                "qualifiedAt {:?} is not a well-formed RFC 3339 timestamp",
                self.qualified_at
            ));
        }
        Ok(())
    }

    fn into_evidence(self) -> QualificationEvidence {
        QualificationEvidence {
            cli_version: self.version,
            os: self.os,
            profile: self.profile,
            qualified_at: self.qualified_at,
            source: self.source,
        }
    }
}

/// Default bound for one probe subprocess (`--version`, `auth status`).
pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 10_000;

/// Maximum stdout size for the CLI's short version and auth status replies.
const MAX_PROBE_OUTPUT_BYTES: u64 = 64 * 1024;

/// Executables larger than this are never digest-scanned (replacement
/// recheck falls back to existence checks only, keeping probes bounded).
const MAX_DIGEST_BYTES: u64 = 200 * 1024 * 1024;

/// Streaming digest chunk size.
const DIGEST_CHUNK_BYTES: usize = 64 * 1024;

/// Documented filename of the managed policy file inside the configuration
/// directory reported by the official status.
const MANAGED_SETTINGS_FILE: &str = "managed-settings.json";

/// Extra spawn attempts tolerated for a transient `ETXTBSY` (installer
/// still holding the fresh executable open for writing).
const SELF_HEAL_SPAWN_RETRY: u32 = 2;

/// Resolves the canonical `claude` executable and reads official auth
/// status for a host-supplied environment (AGENTKIT-109). Probe and
/// execution use the same official configuration namespace; nothing here
/// mutates state, invokes a model, or reads credential material.
pub struct ClaudeLocator {
    explicit_path: Option<PathBuf>,
    probe_timeout_ms: u64,
    /// Test/host override for the `PATH` used in discovery. The port is
    /// defined for a *host-supplied environment* (AGENTKIT-108), so an
    /// explicit override is part of the contract, not a back door.
    path_override: Option<std::ffi::OsString>,
    /// Test/host override for `HOME` (used only for the documented common
    /// install locations; credential files are never read).
    home_override: Option<PathBuf>,
}

impl ClaudeLocator {
    /// New locator; when `explicit_path` is set it is the only candidate.
    pub fn new(explicit_path: Option<PathBuf>) -> Self {
        ClaudeLocator {
            explicit_path,
            probe_timeout_ms: DEFAULT_PROBE_TIMEOUT_MS,
            path_override: None,
            home_override: None,
        }
    }

    /// Override the bounded probe timeout (milliseconds).
    pub fn with_probe_timeout_ms(mut self, probe_timeout_ms: u64) -> Self {
        self.probe_timeout_ms = probe_timeout_ms;
        self
    }

    /// Override the `PATH` considered during discovery.
    pub fn with_path_env(mut self, path: impl Into<std::ffi::OsString>) -> Self {
        self.path_override = Some(path.into());
        self
    }

    /// Override `HOME` for the common-install fallback.
    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home_override = Some(home.into());
        self
    }

    /// Resolve the canonical executable path without probing it.
    fn resolve_path(&self) -> Result<PathBuf, NativeRefusal> {
        if let Some(explicit) = &self.explicit_path {
            return match std::fs::metadata(explicit) {
                Ok(md) if md.is_file() => Ok(explicit.clone()),
                _ => Err(NativeRefusal::new(
                    "executable_missing",
                    format!(
                        "explicit claude executable '{}' is absent or not a regular file",
                        explicit.display()
                    ),
                    false,
                )),
            };
        }
        // PATH search: first regular executable named `claude` wins.
        let path = self
            .path_override
            .clone()
            .or_else(|| std::env::var_os("PATH"));
        if let Some(path) = path {
            for dir in std::env::split_paths(&path) {
                if dir.as_os_str().is_empty() {
                    continue;
                }
                let candidate = dir.join("claude");
                if is_regular_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        // Documented common install locations, in order: per-user installs,
        // `/usr/local/bin`, then `/opt/homebrew/bin` (Homebrew on Apple
        // Silicon; a macOS GUI app has a minimal PATH that omits it). Only the executable
        // file itself is stat'ed; no credential file is ever touched.
        let home = self
            .home_override
            .clone()
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
        let mut fallbacks: Vec<PathBuf> = Vec::new();
        if let Some(home) = home {
            fallbacks.push(home.join(".local/bin/claude"));
            fallbacks.push(home.join(".claude/local/claude"));
        }
        fallbacks.push(PathBuf::from("/usr/local/bin/claude"));
        fallbacks.push(PathBuf::from("/opt/homebrew/bin/claude"));
        for candidate in fallbacks {
            if is_regular_executable(&candidate) {
                return Ok(candidate);
            }
        }
        Err(NativeRefusal::new(
            "executable_missing",
            "no `claude` executable found on PATH or in the documented common install \
             locations; install the official CLI or set an explicit executable path",
            false,
        ))
    }

    /// Run one bounded, read-only probe command with documented argv.
    /// Never invokes a model; kills the child on timeout by dropping it
    /// (kill-on-drop).
    async fn run_probe(
        &self,
        exe: &Path,
        argv: &[&str],
    ) -> Result<(Option<i32>, Vec<u8>), NativeRefusal> {
        let build_command = || {
            let mut command = Command::new(exe);
            command
                .args(argv)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                // Probe output on stderr is diagnostic only; discarding
                // bounds memory and cannot deadlock the child.
                .stderr(Stdio::null())
                .kill_on_drop(true);
            // Probes must observe the profile's own sign-in, never an
            // ambient credential that could fake a ready state.
            for key in crate::transport::credential_env_keys() {
                command.env_remove(key);
            }
            command
        };
        // Bounded retry for transient ETXTBSY: an installer/updater may
        // still hold the freshly written executable open for writing. Two
        // extra 25 ms attempts; anything else stays an honest refusal.
        let mut spawn_attempts = 0u32;
        let mut child = loop {
            match build_command().spawn() {
                Ok(child) => break child,
                Err(err)
                    if err.raw_os_error() == Some(libc::ETXTBSY)
                        && spawn_attempts < SELF_HEAL_SPAWN_RETRY =>
                {
                    spawn_attempts += 1;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(err) => {
                    return Err(NativeRefusal::new(
                        "executable_missing",
                        format!("cannot spawn '{}': {err}", exe.display()),
                        false,
                    ));
                }
            }
        };
        let stdout = child.stdout.take().expect("stdout is piped");
        let limit = Duration::from_millis(self.probe_timeout_ms);
        let outcome = tokio::time::timeout(limit, async {
            let mut buffer = Vec::new();
            let size = stdout
                .take(MAX_PROBE_OUTPUT_BYTES + 1)
                .read_to_end(&mut buffer)
                .await?;
            if size as u64 > MAX_PROBE_OUTPUT_BYTES {
                return Ok(None);
            }
            let status = child.wait().await?;
            Ok::<_, std::io::Error>(Some((status.code(), buffer)))
        })
        .await;
        match outcome {
            // Future (and child) dropped at the deadline: kill-on-drop.
            Err(_elapsed) => Err(NativeRefusal::new(
                "probe_timeout",
                format!(
                    "`{} {}` exceeded the {} ms probe bound; killed",
                    exe.display(),
                    argv.join(" "),
                    self.probe_timeout_ms
                ),
                true,
            )),
            Ok(Err(_)) => Err(NativeRefusal::new(
                "probe_failed",
                format!(
                    "could not collect the result of `{} {}`",
                    exe.display(),
                    argv.join(" ")
                ),
                true,
            )),
            Ok(Ok(None)) => Err(NativeRefusal::new(
                "probe_output_too_large",
                format!("CLI probe output exceeded {MAX_PROBE_OUTPUT_BYTES} bytes"),
                true,
            )),
            Ok(Ok(Some(result))) => Ok(result),
        }
    }
}

fn is_regular_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(md) => md.is_file() && md.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Streaming sha256 of the executable bytes (64 KiB chunks) for replacement
/// detection. Best effort: IO errors or oversized files yield `None`.
async fn digest_file(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_DIGEST_BYTES {
        return None;
    }
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; DIGEST_CHUNK_BYTES];
    loop {
        let read = file.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// First semver-ish `major.minor.patch` triple found in probe output, e.g.
/// `"2.1.310 (Claude Code)"` → `(2, 1, 310)`. Garbage yields `None`.
fn parse_version_triple(text: &str) -> Option<(u32, u32, u32)> {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let Some((major, after_major)) = read_number(bytes, index) else {
            index += 1;
            continue;
        };
        if after_major >= bytes.len() || bytes[after_major] != b'.' {
            index = after_major.max(index + 1);
            continue;
        }
        let Some((minor, after_minor)) = read_number(bytes, after_major + 1) else {
            index = after_major + 1;
            continue;
        };
        if after_minor >= bytes.len() || bytes[after_minor] != b'.' {
            index = after_minor + 1;
            continue;
        }
        if let Some((patch, _)) = read_number(bytes, after_minor + 1) {
            return Some((major, minor, patch));
        }
        index = after_minor + 1;
    }
    None
}

fn read_number(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == start {
        return None;
    }
    let text = std::str::from_utf8(&bytes[start..end]).ok()?;
    text.parse::<u32>().ok().map(|value| (value, end))
}

fn version_at_least(version: (u32, u32, u32), floor: (u32, u32, u32)) -> bool {
    version >= floor
}

/// Parse a strict RFC 3339 instant into epoch seconds (F13 durable-
/// qualification lane). Deliberately unforgiving: `YYYY-MM-DD` + `T`/`t` +
/// `HH:MM:SS` + optional fraction + mandatory `Z`/`±HH:MM` zone, with
/// real-calendar day bounds (leap years honored) and no trailing junk. An
/// "absurd" `qualifiedAt` string yields `None` and is refused at load time
/// — the driver never guesses a timestamp.
fn parse_qualification_timestamp(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let number = |field: &[u8]| -> Option<u32> {
        if field.is_empty() || !field.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(field).ok()?.parse().ok()
    };
    let year = i64::from(number(&bytes[0..4])?);
    let month = number(&bytes[5..7])?;
    let day = number(&bytes[8..10])?;
    let hour = number(&bytes[11..13])?;
    let minute = number(&bytes[14..16])?;
    let second = number(&bytes[17..19])?;
    if year < 1 || month == 0 || month > 12 || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let mut zone = &bytes[19..];
    if zone.first() == Some(&b'.') {
        let fraction = &zone[1..];
        let digits = fraction
            .iter()
            .position(|byte| !byte.is_ascii_digit())
            .unwrap_or(fraction.len());
        if digits == 0 {
            return None;
        }
        zone = &zone[1 + digits..];
    }
    let offset_seconds: i64 = match zone.first() {
        Some(b'Z') | Some(b'z') if zone.len() == 1 => 0,
        Some(sign @ (b'+' | b'-')) => {
            if zone.len() != 6 || zone[3] != b':' {
                return None;
            }
            let offset_hours = number(&zone[1..3])?;
            let offset_minutes = number(&zone[4..6])?;
            if offset_hours > 23 || offset_minutes > 59 {
                return None;
            }
            let total = i64::from(offset_hours) * 3600 + i64::from(offset_minutes) * 60;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };
    let days = days_from_civil(year, i64::from(month), i64::from(day));
    Some(
        days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)
            - offset_seconds,
    )
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic-Gregorian date (Howard Hinnant's
/// `days_from_civil`); used only to compare recorded qualification
/// instants, never to generate one.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era_base = if shifted_year >= 0 {
        shifted_year
    } else {
        shifted_year - 399
    };
    let era = era_base / 400;
    let year_of_era = shifted_year - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[async_trait]
impl ExecutableLocator for ClaudeLocator {
    /// Resolve the canonical executable, probe `--version` (the only argv
    /// shape besides `auth status` ever executed — no model invocation),
    /// and bind identity with a best-effort sha256 digest.
    async fn locate(&self) -> Result<ExecutableEvidence, NativeRefusal> {
        let path = self.resolve_path()?;
        let (code, stdout) = self.run_probe(&path, &["--version"]).await?;
        if code != Some(0) {
            return Err(NativeRefusal::new(
                "unsupported_version",
                format!(
                    "`{} --version` exited with {:?}; cannot establish identity",
                    path.display(),
                    code
                ),
                false,
            ));
        }
        let text = String::from_utf8_lossy(&stdout).trim().to_owned();
        if parse_version_triple(&text).is_none() {
            return Err(NativeRefusal::new(
                "unsupported_version",
                "version unparseable: official `--version` did not report a version",
                false,
            ));
        }
        let digest = digest_file(&path).await;
        Ok(ExecutableEvidence {
            path,
            version: text,
            digest,
        })
    }

    /// Official `auth status` reading. Best effort and NEVER fatal for
    /// parse problems: an uninterpretable status degrades to
    /// [`AuthMode::Unknown`]. Status is a route observation only — it is
    /// not proof of entitlement, quota, token refresh or inference success
    /// (AGENTKIT-109).
    async fn auth_status(&self) -> Result<AuthEvidence, NativeRefusal> {
        let path = self.resolve_path()?;
        let (code, stdout) = self.run_probe(&path, &["auth", "status"]).await?;
        let unknown = || AuthEvidence {
            mode: AuthMode::Unknown,
            policy: PolicyState::Unknown,
            config_directory: None,
        };
        // The CLI documents 0 for status and 1 for signed out. A different
        // exit code or termination by a signal cannot establish either route.
        if !matches!(code, Some(0 | 1)) {
            return Ok(unknown());
        }
        let text = String::from_utf8_lossy(&stdout).trim().to_owned();
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            // Documented: exit 1 means "not logged in"; unparseable output
            // with that code is therefore an honest signed-out observation.
            if code == Some(1) {
                return Ok(AuthEvidence {
                    mode: AuthMode::None,
                    policy: PolicyState::None,
                    config_directory: None,
                });
            }
            return Ok(unknown());
        };
        let config_directory = value
            .get("configDirectory")
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        let policy = match &config_directory {
            Some(dir) => policy_state(Path::new(dir)),
            // User layer unobservable without a reported directory: the
            // system-managed surface still decides when it has evidence,
            // otherwise the observation stays honestly Unknown.
            None => {
                let system_dirs = system_managed_dirs();
                let system = system_dirs
                    .iter()
                    .map(PathBuf::as_path)
                    .map(observe_managed_settings);
                match merge_observations(system) {
                    ManagedObservation::Absent | ManagedObservation::Unreadable(_) => {
                        PolicyState::Unknown
                    }
                    ManagedObservation::Present { restrictive: true } => PolicyState::Conflicting,
                    ManagedObservation::Present { restrictive: false } => {
                        PolicyState::PresentCompatible
                    }
                }
            }
        };
        if code == Some(1) {
            // Documented "not logged in" regardless of body.
            return Ok(AuthEvidence {
                mode: AuthMode::None,
                policy,
                config_directory,
            });
        }
        // Some official status versions include this redundant boolean.
        // Treat an explicit false as authoritative even if another field
        // claims an auth route; contradictory metadata must not admit a
        // subscription turn. Older versions omit the field, so absence is
        // compatible while a wrongly typed value is uninterpretable.
        if let Some(logged_in) = value.get("loggedIn") {
            match logged_in.as_bool() {
                Some(false) => {
                    return Ok(AuthEvidence {
                        mode: AuthMode::None,
                        policy,
                        config_directory,
                    });
                }
                Some(true) => {}
                None => {
                    return Ok(AuthEvidence {
                        mode: AuthMode::Unknown,
                        policy,
                        config_directory,
                    });
                }
            }
        }
        let mode = match value.get("authMethod").and_then(|value| value.as_str()) {
            // Older versions omit apiProvider. When present it must agree
            // with the subscription route before we send the first prompt.
            Some("claude.ai" | "oauth_token")
                if value
                    .get("apiProvider")
                    .is_some_and(|provider| provider.as_str() != Some("firstParty")) =>
            {
                AuthMode::Unknown
            }
            Some("claude.ai") => AuthMode::Subscription {
                account_scope: "claude.ai".to_owned(),
            },
            Some("oauth_token") => AuthMode::Subscription {
                account_scope: "oauth_token".to_owned(),
            },
            Some("api_key") => AuthMode::ApiKey,
            Some("api_key_helper") => AuthMode::ApiKeyHelper,
            Some("third_party") => AuthMode::ThirdParty {
                provider: value
                    .get("provider")
                    .and_then(|value| value.as_str())
                    .unwrap_or("third_party")
                    .to_owned(),
            },
            Some("none") => AuthMode::None,
            _ => AuthMode::Unknown,
        };
        Ok(AuthEvidence {
            mode,
            policy,
            config_directory,
        })
    }
}

/// What a present `managed-settings.json` says, without reading credential
/// material (the file is the documented managed-policy surface).
enum ManagedObservation {
    Absent,
    Unreadable(Option<String>),
    Present { restrictive: bool },
}

/// Documented system-managed policy locations per OS (Claude Code docs).
/// A system-managed `managed-settings.json` governs the install no matter
/// what the user configuration directory reports — it must be observed
/// separately (review §3: the user-dir check alone returned a wrong
/// "absent" beside a real system policy).
#[must_use]
pub fn system_managed_dirs() -> Vec<PathBuf> {
    // Injection seam for qualification harnesses/tests; production default
    // is the documented OS locations only.
    if let Ok(list) = std::env::var("AGENTKIT_MANAGED_SETTINGS_SYSTEM_DIRS") {
        return list
            .split(':')
            .filter(|entry| !entry.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    if cfg!(target_os = "macos") {
        vec![PathBuf::from("/Library/Application Support/ClaudeCode")]
    } else if cfg!(target_os = "linux") {
        vec![PathBuf::from("/etc/claude-code")]
    } else if cfg!(windows) {
        vec![PathBuf::from(r"C:\Program Files\ClaudeCode")]
    } else {
        vec![]
    }
}

/// Merge observations: the most restrictive evidence wins — a restrictive
/// system policy is a conflict even if the user directory is clean; an
/// unreadable file only ever degrades to honest `Unknown` when nothing
/// stricter was seen.
fn merge_observations(
    observations: impl Iterator<Item = ManagedObservation>,
) -> ManagedObservation {
    let mut saw_present_compatible = false;
    let mut saw_unreadable = false;
    for observation in observations {
        match observation {
            ManagedObservation::Present { restrictive: true } => {
                return ManagedObservation::Present { restrictive: true };
            }
            ManagedObservation::Present { restrictive: false } => {
                saw_present_compatible = true;
            }
            ManagedObservation::Unreadable(_) => saw_unreadable = true,
            ManagedObservation::Absent => {}
        }
    }
    if saw_present_compatible {
        ManagedObservation::Present { restrictive: false }
    } else if saw_unreadable {
        ManagedObservation::Unreadable(None)
    } else {
        ManagedObservation::Absent
    }
}

fn policy_state_for(config_dir: Option<&Path>, system_dirs: &[PathBuf]) -> PolicyState {
    match observe_managed_settings_all(config_dir, system_dirs) {
        ManagedObservation::Absent => PolicyState::None,
        ManagedObservation::Unreadable(_) => PolicyState::Unknown,
        ManagedObservation::Present { restrictive: true } => PolicyState::Conflicting,
        ManagedObservation::Present { restrictive: false } => PolicyState::PresentCompatible,
    }
}

fn observe_managed_settings_all(
    config_dir: Option<&Path>,
    system_dirs: &[PathBuf],
) -> ManagedObservation {
    merge_observations(
        config_dir
            .into_iter()
            .chain(system_dirs.iter().map(PathBuf::as_path))
            .map(observe_managed_settings),
    )
}

fn observe_managed_settings(config_dir: &Path) -> ManagedObservation {
    let path = config_dir.join(MANAGED_SETTINGS_FILE);
    let Ok(bytes) = std::fs::read(&path) else {
        return ManagedObservation::Absent;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return ManagedObservation::Unreadable(Some(path.display().to_string()));
    };
    // Conservative restrictive markers: a permissions block gating bypass
    // mode, or any allow-list-style MCP server key the official CLI honors.
    let restrictive = value
        .get("permissions")
        .and_then(|permissions| permissions.get("disableBypassPermissionsMode"))
        .is_some()
        || value.as_object().is_some_and(|object| {
            object
                .keys()
                .any(|key| key.to_ascii_lowercase().contains("allowedmcpservers"))
        });
    ManagedObservation::Present { restrictive }
}

fn policy_state(config_dir: &Path) -> PolicyState {
    policy_state_for(Some(config_dir), &system_managed_dirs())
}

/// Driver-level managed-policy check exposed for preflight (AGENTKIT-109).
/// Returns a human-actionable reason when a documented managed settings
/// file exists — in the official configuration directory reported by
/// `auth status` OR at an OS system-managed location. Restrictions are
/// respected, never bypassed.
pub fn managed_policy_conflict(config_dir: &Path) -> Option<String> {
    managed_policy_conflict_for(Some(config_dir), &system_managed_dirs())
}

fn managed_policy_conflict_for(
    config_dir: Option<&Path>,
    system_dirs: &[std::path::PathBuf],
) -> Option<String> {
    match observe_managed_settings_all(config_dir, system_dirs) {
        ManagedObservation::Absent => None,
        ManagedObservation::Unreadable(path) => Some(match path {
            Some(path) => format!("managed policy unreadable: {path}"),
            None => "managed policy unreadable".to_owned(),
        }),
        ManagedObservation::Present { restrictive: true } => {
            Some("managed policy present".to_owned())
        }
        ManagedObservation::Present { restrictive: false } => {
            Some("managed policy file present".to_owned())
        }
    }
}

/// Capability support matrix for the official CLI (AGENTKIT-109).
/// Versions only ever set *compatibility* (the floor); qualification is
/// recorded evidence from a real qualification run — see
/// [`ClaudeSupportMatrix::is_qualified`] (AGENTKIT-116 qualification-
/// honesty lane).
pub struct ClaudeSupportMatrix;

impl ClaudeSupportMatrix {
    /// Frozen capability snapshot for one observed version (or `None` when
    /// the version was never observed). `Supported` additionally requires
    /// a recorded qualification run per flag; anything else is explicit
    /// `Unsupported`/`Unknown` — never a guessed "yes".
    pub fn snapshot(version: Option<&str>) -> agentkit_native::CapabilitySnapshot {
        use agentkit_native::{CapabilitySnapshot, CapabilityState};
        let mut flags = std::collections::BTreeMap::new();
        let qualified = version.and_then(parse_version_triple);
        let below_floor_reason = format!(
            "version below qualified floor {}.{}.{}",
            QUALIFIED_FLOOR.0, QUALIFIED_FLOOR.1, QUALIFIED_FLOOR.2
        );
        let supported_flags = [
            "plain-chat",
            "owned-mcp-chat",
            "text-input",
            "extracted-text-input",
            "exact-resume",
            "seeded-new-session",
            "tool-observations",
            "live-interactions",
            "partial-deltas",
            "usage-tokens",
            "usage-cost-estimate",
            "interrupt-graceful",
            "permission-prompts-none",
            "safe-mode",
            "strict-mcp-config",
        ];
        // Honest qualification ledger lives at module level:
        // `RECORDED_QUALIFIED`.
        let qualified_version = version.unwrap_or("unknown").to_owned();
        match qualified {
            Some(triple) if version_at_least(triple, QUALIFIED_FLOOR) => {
                for flag in supported_flags {
                    // Two honest tiers (review §3): a flag is `Supported`
                    // only when a live qualification run is RECORDED for it;
                    // everything else the floor covers is `Capable` —
                    // admitted, but presented as "compatible, not yet
                    // qualified", never as "tested".
                    flags.insert(
                        flag.to_owned(),
                        if RECORDED_QUALIFIED.contains(&flag) {
                            CapabilityState::Supported {
                                qualified_version: qualified_version.clone(),
                                evidence: "qualification:AGENTKIT-118".to_owned(),
                            }
                        } else {
                            CapabilityState::Capable {
                                reason: format!(
                                    "version floor {}.{}.{} met; docs-declared, no recorded live qualification",
                                    QUALIFIED_FLOOR.0, QUALIFIED_FLOOR.1, QUALIFIED_FLOOR.2
                                ),
                            }
                        },
                    );
                }
                flags.insert(
                    "vendor-fork".to_owned(),
                    CapabilityState::Unsupported {
                        reason: "exact-parent behavior not yet qualified".to_owned(),
                    },
                );
                // Images as stream-json base64 content blocks (ADR 0048).
                // Inserted outside the qualification ledger on purpose:
                // `Capable` until a live run is recorded, never `Supported`.
                flags.insert(
                    "image-input".to_owned(),
                    CapabilityState::Capable {
                        reason: format!(
                            "version floor {}.{}.{} met; stream-json image content blocks, no recorded live qualification",
                            QUALIFIED_FLOOR.0, QUALIFIED_FLOOR.1, QUALIFIED_FLOOR.2
                        ),
                    },
                );
                flags.insert(
                    "file-input".to_owned(),
                    CapabilityState::Unsupported {
                        reason: "outside this delivery".to_owned(),
                    },
                );
                flags.insert(
                    "generation".to_owned(),
                    if version_at_least(triple, GENERATION_FLOOR) {
                        CapabilityState::Capable {
                            reason: format!(
                                "generation floor {}.{}.{} met; flags observed in --help, no recorded live qualification",
                                GENERATION_FLOOR.0, GENERATION_FLOOR.1, GENERATION_FLOOR.2
                            ),
                        }
                    } else {
                        CapabilityState::Unsupported {
                            reason: format!(
                                "version below generation floor {}.{}.{}",
                                GENERATION_FLOOR.0, GENERATION_FLOOR.1, GENERATION_FLOOR.2
                            ),
                        }
                    },
                );
                flags.insert(
                    "json-schema-output".to_owned(),
                    if version_at_least(triple, JSON_SCHEMA_FLOOR) {
                        CapabilityState::Capable {
                            reason: format!(
                                "json-schema floor {}.{}.{} met; observed in spike Q-08, no recorded live qualification",
                                JSON_SCHEMA_FLOOR.0, JSON_SCHEMA_FLOOR.1, JSON_SCHEMA_FLOOR.2
                            ),
                        }
                    } else {
                        CapabilityState::Unsupported {
                            reason: format!(
                                "version below json-schema floor {}.{}.{}",
                                JSON_SCHEMA_FLOOR.0, JSON_SCHEMA_FLOOR.1, JSON_SCHEMA_FLOOR.2
                            ),
                        }
                    },
                );
                flags.insert(
                    "advisor-model".to_owned(),
                    if triple == ADVISOR_QUALIFIED_VERSION {
                        CapabilityState::Supported {
                            qualified_version: qualified_version.clone(),
                            evidence: "qualification:ADR-0049-2026-12-09 (macos, plainChat)"
                                .to_owned(),
                        }
                    } else if version_at_least(triple, ADVISOR_FLOOR) {
                        CapabilityState::Capable {
                            reason: format!(
                                "advisor floor {}.{}.{} met; gate variable pinned, no recorded live qualification",
                                ADVISOR_FLOOR.0, ADVISOR_FLOOR.1, ADVISOR_FLOOR.2
                            ),
                        }
                    } else {
                        CapabilityState::Unsupported {
                            reason: format!(
                                "version below advisor floor {}.{}.{}",
                                ADVISOR_FLOOR.0, ADVISOR_FLOOR.1, ADVISOR_FLOOR.2
                            ),
                        }
                    },
                );
                flags.insert(
                    "sandboxed-coding".to_owned(),
                    sandboxed_coding_state(version, triple),
                );
                flags.insert(
                    "coding".to_owned(),
                    if version_at_least(triple, CODING_FLOOR) {
                        CapabilityState::Capable {
                            reason: format!(
                                "coding floor {}.{}.{} met; observed in spike Q-10, no recorded live qualification",
                                CODING_FLOOR.0, CODING_FLOOR.1, CODING_FLOOR.2
                            ),
                        }
                    } else {
                        CapabilityState::Unsupported {
                            reason: format!(
                                "version below coding floor {}.{}.{}",
                                CODING_FLOOR.0, CODING_FLOOR.1, CODING_FLOOR.2
                            ),
                        }
                    },
                );
            }
            Some(_) => {
                for flag in agentkit_native::well_known_flags() {
                    flags.insert(
                        (*flag).to_owned(),
                        CapabilityState::Unsupported {
                            reason: below_floor_reason.clone(),
                        },
                    );
                }
            }
            None => {
                for flag in agentkit_native::well_known_flags() {
                    flags.insert((*flag).to_owned(), CapabilityState::Unknown);
                }
            }
        }
        // Out-of-scope surfaces are explicit `Unsupported` on every version
        // (admission validation requires them absent-or-unsupported).
        for flag in ["native-subagents", "codex", "native-coding-tools"] {
            flags.insert(
                flag.to_owned(),
                CapabilityState::Unsupported {
                    reason: "outside this delivery".to_owned(),
                },
            );
        }
        CapabilitySnapshot {
            backend: agentkit_native_backend_id(),
            matrix_version: 1,
            qualified_version,
            flags,
        }
    }

    /// Floor-only *compatibility* check (AGENTKIT-116 qualification-
    /// honesty lane): true when `version` parses to at least
    /// [`QUALIFIED_FLOOR`]. This is deliberately NOT qualification — it
    /// only says the observed version is inside the compatibility window.
    /// A version seen once must never make the CLI "qualified"; see
    /// [`Self::is_qualified`] for the evidence-backed verdict. Garbage is
    /// never compatible.
    pub fn meets_qualified_floor(version: &str) -> bool {
        parse_version_triple(version)
            .is_some_and(|triple| version_at_least(triple, QUALIFIED_FLOOR))
    }

    /// Record that a real qualification run passed for
    /// `evidence.cli_version` (AGENTKIT-116 qualification-honesty lane).
    /// This is the ONLY way qualification evidence enters the ledger:
    /// discovery probes, `--version` output and the support matrix never
    /// set it.
    pub fn record_qualification(evidence: QualificationEvidence) {
        RECORDED_QUALIFICATIONS
            .lock()
            .expect("qualification ledger not poisoned")
            .push(evidence);
    }

    /// Supported durable load path (F13): merge schema-stable
    /// [`QualificationRecord`]s into the ledger so recorded qualification
    /// survives beyond the process that ran the qualification run instead
    /// of being process-local magic. The ledger is NEVER cleared — this
    /// only merges. Merge key is (version verbatim, `os` case-insensitive,
    /// profile verbatim); within one key the newest `qualifiedAt` wins
    /// (instants compared, not text): an incoming record strictly newer
    /// than every incumbent for its key replaces them (collapsing
    /// duplicates to one entry), an older or equal one is dropped and not
    /// counted. Incumbents whose `qualifiedAt` is unparseable — possible
    /// only via the low-level [`Self::record_qualification`] escape hatch —
    /// count as oldest and are superseded. Records failing validation
    /// (blank/whitespace `version`/`os`/`profile`/`source`, or a malformed
    /// RFC 3339 `qualifiedAt`) are refused and never enter the ledger.
    /// Returns the number of records that actually entered the ledger;
    /// an empty slice is a no-op returning 0.
    #[must_use]
    pub fn load_qualification_records(records: &[QualificationRecord]) -> usize {
        let mut ledger = RECORDED_QUALIFICATIONS
            .lock()
            .expect("qualification ledger not poisoned");
        let mut loaded = 0usize;
        for record in records {
            if record.validate().is_err() {
                continue;
            }
            let Some(incoming) = parse_qualification_timestamp(&record.qualified_at) else {
                continue; // validate() already refuses this shape
            };
            let key_matches = |e: &QualificationEvidence| {
                e.cli_version == record.version
                    && e.os.eq_ignore_ascii_case(&record.os)
                    && e.profile == record.profile
            };
            let superseded =
                |e: &QualificationEvidence| match parse_qualification_timestamp(&e.qualified_at) {
                    Some(at) => at < incoming,
                    None => true,
                };
            // A fresher record for this key is already recorded: the
            // incoming one adds nothing and must not displace evidence.
            if ledger.iter().any(|e| key_matches(e) && !superseded(e)) {
                continue;
            }
            let mut seen_key = false;
            let mut replaced = false;
            ledger.retain_mut(|e| {
                if !key_matches(e) {
                    return true;
                }
                if seen_key {
                    return false; // collapse duplicate same-key entries
                }
                seen_key = true;
                *e = record.clone().into_evidence();
                replaced = true;
                true
            });
            if !replaced {
                ledger.push(record.clone().into_evidence());
            }
            loaded += 1;
        }
        loaded
    }

    /// Parse a JSON array of [`QualificationRecord`] and merge it through
    /// [`Self::load_qualification_records`] (F13). `Err` is reserved for
    /// whole-document faults (syntax error, not an array, missing or
    /// wrongly typed required fields); individually malformed records are
    /// refused by the loader and simply never enter the ledger — the
    /// returned count reflects what was actually admitted.
    pub fn load_qualification_json(text: &str) -> Result<usize, NativeRefusal> {
        let records: Vec<QualificationRecord> = serde_json::from_str(text).map_err(|error| {
            NativeRefusal::new(
                "qualification_ledger_unloadable",
                format!("qualification ledger JSON is malformed: {error}"),
                false,
            )
        })?;
        Ok(Self::load_qualification_records(&records))
    }

    /// Read a durable qualification ledger file (a JSON array of
    /// [`QualificationRecord`], see [`Self::load_qualification_json`]) and
    /// merge it into the process ledger (F13). I/O faults are `retryable`
    /// refusals; document faults are not. Never clears existing entries.
    pub fn load_qualification_file(path: &Path) -> Result<usize, NativeRefusal> {
        let text = std::fs::read_to_string(path).map_err(|error| {
            NativeRefusal::new(
                "qualification_ledger_unreadable",
                format!(
                    "cannot read qualification ledger '{}': {error}",
                    path.display()
                ),
                true,
            )
        })?;
        Self::load_qualification_json(&text).map_err(|error| {
            NativeRefusal::new(
                error.code,
                format!("'{}': {}", path.display(), error.message),
                error.retryable,
            )
        })
    }

    /// The recorded [`QualificationEvidence`] that qualifies `version` on
    /// the CURRENT operating system for the `"all"` profile, if any: the
    /// evidence of [`Self::recorded_qualification_match_for`], so it may be
    /// a same-minor record (compare `cli_version`) when no exact one exists.
    pub fn recorded_qualification(version: &str) -> Option<QualificationEvidence> {
        Self::recorded_qualification_for(version, std::env::consts::OS, "all")
    }

    /// Recorded evidence for one (version, OS, profile) triple (F13
    /// durable-qualification lane). Shorthand for
    /// [`Self::recorded_qualification_match_for`] that drops how the record
    /// matched; `cli_version` on the result still names the qualified build.
    pub fn recorded_qualification_for(
        version: &str,
        os: &str,
        profile: &str,
    ) -> Option<QualificationEvidence> {
        Self::recorded_qualification_match_for(version, os, profile).map(|m| m.evidence)
    }

    /// Qualification lookup with provenance (S-01: patch-level drift is
    /// accepted by owner decision, every CLI patch release must not disable
    /// the lane). `version` may carry a vendor suffix
    /// (`"2.1.347 (Claude Code)"`); only the part before the first
    /// whitespace counts, on both sides. OS matches case-insensitively.
    ///
    /// Order: an exact version record wins ([`QualifiedBy::Exact`]); else a
    /// record whose strict `major.minor.patch` shares `major.minor` with
    /// `version` and differs in patch only ([`QualifiedBy::SameMinor`]),
    /// the highest patch first (newest recorded breaks a tie). Within each
    /// tier a record for `profile` beats an `"all"` record, as before. A
    /// different minor or major never matches.
    pub fn recorded_qualification_match_for(
        version: &str,
        os: &str,
        profile: &str,
    ) -> Option<QualificationMatch> {
        let ledger = RECORDED_QUALIFICATIONS
            .lock()
            .expect("qualification ledger not poisoned");
        let wanted = normalize_cli_version(version);
        let same_os = |e: &QualificationEvidence| e.os.eq_ignore_ascii_case(os);
        let profiles = [profile, "all"];
        for tier_profile in profiles {
            if let Some(e) = ledger.iter().rev().find(|e| {
                same_os(e)
                    && e.profile == tier_profile
                    && normalize_cli_version(&e.cli_version) == wanted
            }) {
                return Some(QualificationMatch {
                    evidence: e.clone(),
                    qualified_by: QualifiedBy::Exact,
                });
            }
        }
        let (major, minor, _) = strict_version_triple(wanted)?;
        for tier_profile in profiles {
            let best = ledger
                .iter()
                .enumerate()
                .filter(|(_, e)| same_os(e) && e.profile == tier_profile)
                .filter_map(|(index, e)| {
                    let (m, n, patch) =
                        strict_version_triple(normalize_cli_version(&e.cli_version))?;
                    (m == major && n == minor).then_some((patch, index, e))
                })
                .max_by_key(|(patch, index, _)| (*patch, *index));
            if let Some((_, _, e)) = best {
                return Some(QualificationMatch {
                    evidence: e.clone(),
                    qualified_by: QualifiedBy::SameMinor {
                        qualified_version: normalize_cli_version(&e.cli_version).to_owned(),
                    },
                });
            }
        }
        None
    }

    /// True only when a real qualification run has been RECORDED for this
    /// exact version string on THIS operating system via
    /// [`Self::record_qualification`] and the version also meets
    /// [`QUALIFIED_FLOOR`] (AGENTKIT-116 qualification-honesty lane).
    /// Membership in the version ledger alone — an observed `--version`
    /// string inside the window — yields false, mirroring the matrix's
    /// `Capable` (compatible, not yet qualified) tier; garbage and
    /// below-floor versions are never qualified.
    pub fn is_qualified(version: &str) -> bool {
        Self::meets_qualified_floor(version) && Self::recorded_qualification(version).is_some()
    }

    /// Per-profile qualification: the profile's loop was actually run.
    /// Plain-Chat evidence never qualifies the governed-MCP loop unless
    /// the entry recorded `"all"`.
    pub fn is_qualified_for(version: &str, profile: &str) -> bool {
        Self::meets_qualified_floor(version)
            && Self::recorded_qualification_for(version, std::env::consts::OS, profile).is_some()
    }
}

/// `sandboxed-coding` (ADR 0055): off (`Unsupported`, never `Capable`)
/// until a qualification record with profile [`SANDBOXED_CODING_PROFILE`]
/// exists for this exact version on this OS, and never below the coding
/// floor. The record's source is the flag's evidence.
fn sandboxed_coding_state(
    version: Option<&str>,
    triple: (u32, u32, u32),
) -> agentkit_native::CapabilityState {
    use agentkit_native::CapabilityState;
    if !version_at_least(triple, CODING_FLOOR) {
        return CapabilityState::Unsupported {
            reason: format!(
                "version below coding floor {}.{}.{}",
                CODING_FLOOR.0, CODING_FLOOR.1, CODING_FLOOR.2
            ),
        };
    }
    let recorded = version.and_then(|version| {
        RECORDED_QUALIFICATIONS
            .lock()
            .expect("qualification ledger not poisoned")
            .iter()
            .rev()
            .find(|e| {
                e.cli_version == version
                    && e.os.eq_ignore_ascii_case(std::env::consts::OS)
                    && e.profile == SANDBOXED_CODING_PROFILE
            })
            .cloned()
    });
    match (version, recorded) {
        (Some(version), Some(evidence)) => CapabilityState::Supported {
            qualified_version: version.to_owned(),
            evidence: evidence.source,
        },
        _ => CapabilityState::Unsupported {
            reason: "no recorded sandboxed-coding qualification for this CLI version \
                     (ADR 0055 acceptance 5)"
                .to_owned(),
        },
    }
}

fn agentkit_native_backend_id() -> String {
    // Keep the backend identity string in one place with the contract.
    "claude-code".to_owned()
}

/// Detect executable replacement between probe time and spawn time
/// (AGENTKIT-109). Compares the recorded digest (when one exists) against
/// the current bytes; a missing or non-regular path is replacement. Files
/// too large to digest at probe time carry no digest and are only checked
/// for existence as a regular file — an honest, bounded best effort.
pub fn recheck_replaced(probed: &ExecutableEvidence) -> Result<(), NativeRefusal> {
    let replaced = |detail: String| {
        NativeRefusal::new(
            "executable_replaced",
            format!(
                "'{}' changed since discovery: {detail}",
                probed.path.display()
            ),
            true,
        )
    };
    let Ok(metadata) = std::fs::metadata(&probed.path) else {
        return Err(replaced("path no longer exists".to_owned()));
    };
    if !metadata.is_file() {
        return Err(replaced("path is no longer a regular file".to_owned()));
    }
    let Some(expected) = &probed.digest else {
        // No digest was ever computed (oversized or unreadable at probe
        // time): existence as a regular file is the bounded guarantee.
        return Ok(());
    };
    if metadata.len() > MAX_DIGEST_BYTES {
        return Err(replaced(
            "file outgrew the digestable size bound".to_owned(),
        ));
    }
    // Synchronous here: preflight runs this on the readiness path and the
    // file is already size-bounded.
    let current = digest_blocking(&probed.path);
    match current {
        Some(current) if current == *expected => Ok(()),
        Some(_) => Err(replaced("sha256 digest differs".to_owned())),
        None => Err(replaced("file became unreadable".to_owned())),
    }
}

fn digest_blocking(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    use std::io::Read;
    let mut reader = std::io::BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; DIGEST_CHUNK_BYTES];
    loop {
        let read = reader.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Some(format!("{:x}", hasher.finalize()))
}
#[cfg(test)]
mod tests {
    use super::*;
    use agentkit_native::{
        AuthExpectation, CapabilityState, ContentPolicy, EXECUTION_TARGET_SCHEMA_VERSION,
        ExecutionTarget, NativeExecutionTarget, NativeProfile, validate_execution_target,
    };

    /// Write a fake official `claude` executable: `--version` prints
    /// `version_out`; every other argv prints `auth_body` and exits
    /// `auth_exit` (documented read-only status shapes only).
    fn write_fake_exe(
        dir: &Path,
        name: &str,
        version_out: &str,
        auth_body: &str,
        auth_exit: i32,
    ) -> PathBuf {
        let path = dir.join(name);
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then printf '%s\\n' '{version_out}'; exit 0; fi\nprintf '%s\\n' '{auth_body}'\nexit {auth_exit}\n"
        );
        std::fs::write(&path, script).unwrap();
        make_executable(&path);
        path
    }

    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    fn locator(exe: &Path) -> ClaudeLocator {
        ClaudeLocator::new(Some(exe.to_path_buf()))
            // Keep unit tests fast and independent of machine load.
            .with_probe_timeout_ms(5_000)
    }

    #[tokio::test]
    async fn missing_binary_refuses_actionably() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope/claude");
        let err = locator(&missing).locate().await.unwrap_err();
        assert_eq!(err.code, "executable_missing");
        assert!(!err.retryable);
        assert!(err.message.contains("not a regular file") || err.message.contains("absent"));
    }

    #[tokio::test]
    async fn explicit_path_directory_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let err = locator(dir.path()).locate().await.unwrap_err();
        assert_eq!(err.code, "executable_missing");
        assert!(!err.retryable);
    }

    #[tokio::test]
    async fn path_search_picks_first_executable() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let exe_a = write_fake_exe(a.path(), "claude", "2.1.300 (Claude Code)", "{}", 0);
        write_fake_exe(b.path(), "claude", "1.0.0 (Claude Code)", "{}", 0);
        let path_env = format!("{}:{}", a.path().display(), b.path().display());
        let evidence = ClaudeLocator::new(None)
            .with_path_env(path_env)
            .with_home(dir_none_home())
            .locate()
            .await
            .unwrap();
        assert_eq!(evidence.path, exe_a);
        assert_eq!(evidence.version, "2.1.300 (Claude Code)");
        assert!(
            evidence.digest.is_some(),
            "digest is best-effort but must succeed for a regular file"
        );
    }

    fn dir_none_home() -> PathBuf {
        // A home with no claude installs so fallbacks never mask PATH order.
        PathBuf::from("/nonexistent-ak-test-home")
    }

    #[tokio::test]
    async fn common_install_fallback_is_found() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_fake_exe(&bin, "claude", "2.1.259 (Claude Code)", "{}", 0);
        let evidence = ClaudeLocator::new(None)
            .with_path_env("")
            .with_home(home.path())
            .locate()
            .await
            .unwrap();
        assert!(evidence.path.ends_with(".local/bin/claude"));
    }

    #[tokio::test]
    async fn version_probe_timeout_is_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude");
        std::fs::write(
            &path,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exec sleep 30; fi\nexit 0\n",
        )
        .unwrap();
        make_executable(&path);
        let err = locator(&path)
            .with_probe_timeout_ms(150)
            .locate()
            .await
            .unwrap_err();
        assert_eq!(err.code, "probe_timeout");
        assert!(err.retryable);
    }

    #[tokio::test]
    async fn unparseable_version_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_fake_exe(dir.path(), "claude", "unexpected private output", "{}", 0);
        let err = locator(&exe).locate().await.unwrap_err();
        assert_eq!(err.code, "unsupported_version");
        assert!(!err.retryable);
        assert!(err.message.contains("version unparseable"));
        assert!(!err.message.contains("unexpected private output"));
    }

    #[tokio::test]
    async fn oversized_probe_output_refuses_before_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude");
        std::fs::write(
            &path,
            "#!/bin/sh\nexec dd if=/dev/zero bs=1024 count=65 2>/dev/null\n",
        )
        .unwrap();
        make_executable(&path);
        let err = locator(&path).auth_status().await.unwrap_err();
        assert_eq!(err.code, "probe_output_too_large");
    }

    #[tokio::test]
    async fn probe_argv_is_exactly_documented_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("argv.log");
        let path = dir.path().join("claude");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = \"--version\" ]; then printf '%s\\n' '2.1.310 (Claude Code)'; exit 0; fi\nprintf '%s\\n' '{{\"authMethod\":\"none\"}}'\nexit 1\n",
                log.display()
            ),
        )
        .unwrap();
        make_executable(&path);
        let loc = locator(&path);
        loc.locate().await.unwrap();
        loc.auth_status().await.unwrap();
        let logged = std::fs::read_to_string(&log).unwrap();
        // NO model-invoking argv is ever executed — only the two documented
        // read-only shapes, in order.
        assert_eq!(logged, "--version\nauth status\n");
    }

    #[tokio::test]
    async fn digest_detects_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_fake_exe(dir.path(), "claude", "2.1.310 (Claude Code)", "{}", 0);
        let evidence = locator(&exe).locate().await.unwrap();
        assert!(
            evidence.digest.is_some(),
            "small regular file must carry a digest"
        );
        // Unchanged: recheck passes.
        recheck_replaced(&evidence).unwrap();
        // Rewrite the executable (v2): replacement must be detected.
        std::fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' '2.1.311 (Claude Code)'\n").unwrap();
        make_executable(&exe);
        let err = recheck_replaced(&evidence).unwrap_err();
        assert_eq!(err.code, "executable_replaced");
        assert!(err.retryable);
        // Deleted executable is also replacement.
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(
            recheck_replaced(&evidence).unwrap_err().code,
            "executable_replaced"
        );
    }

    async fn auth_for(body: &str, exit: i32) -> AuthEvidence {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_fake_exe(dir.path(), "claude", "2.1.310 (Claude Code)", body, exit);
        locator(&exe).auth_status().await.unwrap()
    }

    #[tokio::test]
    async fn auth_status_maps_documented_methods() {
        let cases: Vec<(&str, i32, AuthMode)> = vec![
            (
                r#"{"authMethod":"claude.ai"}"#,
                0,
                AuthMode::Subscription {
                    account_scope: "claude.ai".into(),
                },
            ),
            (
                r#"{"authMethod":"oauth_token"}"#,
                0,
                AuthMode::Subscription {
                    account_scope: "oauth_token".into(),
                },
            ),
            (r#"{"authMethod":"api_key"}"#, 0, AuthMode::ApiKey),
            (
                r#"{"authMethod":"api_key_helper"}"#,
                0,
                AuthMode::ApiKeyHelper,
            ),
            (
                r#"{"authMethod":"third_party","provider":"bedrock"}"#,
                0,
                AuthMode::ThirdParty {
                    provider: "bedrock".into(),
                },
            ),
            (
                r#"{"authMethod":"third_party"}"#,
                0,
                AuthMode::ThirdParty {
                    provider: "third_party".into(),
                },
            ),
            (r#"{"authMethod":"none"}"#, 0, AuthMode::None),
            // Documented exit 1 = not logged in, even with a parseable body.
            (r#"{"authMethod":"oauth_token"}"#, 1, AuthMode::None),
            // Exit 1 + garbage = honest signed-out observation.
            ("status: not logged in", 1, AuthMode::None),
            (r#"{"authMethod":"claude.ai"}"#, 2, AuthMode::Unknown),
            ("status command failed", 2, AuthMode::Unknown),
            // Exit 0 + garbage = best-effort Unknown, never fatal.
            ("!!!garbage!!!", 0, AuthMode::Unknown),
            (
                r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}"#,
                0,
                AuthMode::Subscription {
                    account_scope: "claude.ai".into(),
                },
            ),
            (
                r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"bedrock"}"#,
                0,
                AuthMode::Unknown,
            ),
            (
                r#"{"authMethod":"oauth_token","apiProvider":false}"#,
                0,
                AuthMode::Unknown,
            ),
            // Contradictory status must fail closed.
            (
                r#"{"loggedIn":false,"authMethod":"claude.ai"}"#,
                0,
                AuthMode::None,
            ),
            // A malformed explicit login indicator cannot certify a route.
            (
                r#"{"loggedIn":"false","authMethod":"claude.ai"}"#,
                0,
                AuthMode::Unknown,
            ),
        ];
        for (body, exit, expected) in cases {
            let evidence = auth_for(body, exit).await;
            assert_eq!(evidence.mode, expected, "body={body} exit={exit}");
        }
    }

    #[tokio::test]
    async fn signaled_auth_probe_cannot_certify_a_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude");
        std::fs::write(
            &path,
            "#!/bin/sh\nprintf '%s\\n' '{\"authMethod\":\"claude.ai\"}'\nkill -TERM $$\n",
        )
        .unwrap();
        make_executable(&path);
        let auth = locator(&path).auth_status().await.unwrap();
        assert_eq!(auth.mode, AuthMode::Unknown);
    }

    #[tokio::test]
    async fn auth_status_carries_config_directory_and_policy() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        // Reported configDirectory, no managed file: policy None.
        let evidence = auth_for(
            &format!(
                r#"{{"authMethod":"oauth_token","configDirectory":"{}"}}"#,
                config.display()
            ),
            0,
        )
        .await;
        assert_eq!(
            evidence.config_directory.as_deref(),
            Some(config.to_str().unwrap())
        );
        assert_eq!(evidence.policy, PolicyState::None);
        // Non-restrictive managed file: PresentCompatible.
        std::fs::write(config.join("managed-settings.json"), "{}").unwrap();
        let evidence = auth_for(
            &format!(
                r#"{{"authMethod":"oauth_token","configDirectory":"{}"}}"#,
                config.display()
            ),
            0,
        )
        .await;
        assert_eq!(evidence.policy, PolicyState::PresentCompatible);
        // Restrictive managed file: Conflicting (driver-level check).
        std::fs::write(
            config.join("managed-settings.json"),
            r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
        )
        .unwrap();
        let evidence = auth_for(
            &format!(
                r#"{{"authMethod":"oauth_token","configDirectory":"{}"}}"#,
                config.display()
            ),
            0,
        )
        .await;
        assert_eq!(evidence.policy, PolicyState::Conflicting);
        // Unreadable/invalid managed file: Unknown, never fatal.
        std::fs::write(config.join("managed-settings.json"), "{{{invalid").unwrap();
        let evidence = auth_for(
            &format!(
                r#"{{"authMethod":"oauth_token","configDirectory":"{}"}}"#,
                config.display()
            ),
            0,
        )
        .await;
        assert_eq!(evidence.policy, PolicyState::Unknown);
    }

    #[tokio::test]
    async fn managed_policy_conflict_reports_reasons() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(managed_policy_conflict_for(Some(dir.path()), &[]), None);
        std::fs::write(dir.path().join("managed-settings.json"), "{}").unwrap();
        assert_eq!(
            managed_policy_conflict_for(Some(dir.path()), &[]).as_deref(),
            Some("managed policy file present")
        );
        std::fs::write(
            dir.path().join("managed-settings.json"),
            r#"{"customAllowedMcpServers":["x"]}"#,
        )
        .unwrap();
        assert_eq!(
            managed_policy_conflict_for(Some(dir.path()), &[]).as_deref(),
            Some("managed policy present")
        );
        std::fs::write(dir.path().join("managed-settings.json"), "not json").unwrap();
        assert!(
            managed_policy_conflict_for(Some(dir.path()), &[])
                .is_some_and(|reason| reason.starts_with("managed policy unreadable")),
            "unreadable must name itself (and may name the path)"
        );
    }

    /// Review §3: system-managed policy governs the install regardless of
    /// what the user configuration directory reports — observing only the
    /// user directory used to claim "absent" beside a real system policy.
    #[test]
    fn system_managed_policy_is_observed_beyond_the_user_directory() {
        let user = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        let system_dir = system.path().to_path_buf();

        // Clean on both layers: none.
        assert_eq!(
            policy_state_for(Some(user.path()), std::slice::from_ref(&system_dir)),
            PolicyState::None
        );

        // A restrictive SYSTEM policy is a conflict even when the user
        // directory is perfectly clean (the old user-dir-only check missed
        // this entirely).
        std::fs::write(
            system.path().join("managed-settings.json"),
            r#"{"customAllowedMcpServers":["only-this"]}"#,
        )
        .unwrap();
        assert_eq!(
            policy_state_for(Some(user.path()), std::slice::from_ref(&system_dir)),
            PolicyState::Conflicting
        );
        assert_eq!(
            managed_policy_conflict_for(Some(user.path()), std::slice::from_ref(&system_dir))
                .as_deref(),
            Some("managed policy present")
        );

        // Non-restrictive system file: present-compatible.
        std::fs::write(system.path().join("managed-settings.json"), "{}").unwrap();
        assert_eq!(
            policy_state_for(Some(user.path()), std::slice::from_ref(&system_dir)),
            PolicyState::PresentCompatible
        );

        // Unreadable system file degrades to honest Unknown when nothing
        // stricter was seen — never a guessed None or a fake "compatible".
        std::fs::write(system.path().join("managed-settings.json"), "!!!").unwrap();
        assert_eq!(
            policy_state_for(Some(user.path()), std::slice::from_ref(&system_dir)),
            PolicyState::Unknown
        );

        // Restrictive user file dominates an unreadable system file.
        std::fs::write(
            user.path().join("managed-settings.json"),
            r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
        )
        .unwrap();
        assert_eq!(
            policy_state_for(Some(user.path()), &[system_dir]),
            PolicyState::Conflicting
        );
    }

    #[tokio::test]
    async fn missing_config_directory_leaves_policy_unknown() {
        let evidence = auth_for(r#"{"authMethod":"oauth_token"}"#, 0).await;
        assert_eq!(evidence.config_directory, None);
        assert_eq!(evidence.policy, PolicyState::Unknown);
    }

    const REQUIRED_WHEN_QUALIFIED: &[&str] = &[
        "plain-chat",
        "owned-mcp-chat",
        "text-input",
        "extracted-text-input",
        "exact-resume",
        "seeded-new-session",
        "tool-observations",
        "live-interactions",
        "partial-deltas",
        "usage-tokens",
        "usage-cost-estimate",
        "interrupt-graceful",
        "permission-prompts-none",
        "safe-mode",
        "strict-mcp-config",
    ];

    #[test]
    fn generation_flags_follow_their_own_floor() {
        let below = ClaudeSupportMatrix::snapshot(Some("2.1.334"));
        assert!(
            matches!(below.state("generation"), CapabilityState::Unsupported { reason } if reason.contains("2.1.335")),
            "generation must be unsupported below its floor"
        );
        let at = ClaudeSupportMatrix::snapshot(Some("2.1.335"));
        assert!(at.state("generation").is_capable());
        assert!(!at.state("generation").is_supported());
        // Structured output has its own, later floor (spike Q-08).
        for version in ["2.1.100", "2.1.335"] {
            let snap = ClaudeSupportMatrix::snapshot(Some(version));
            assert!(
                matches!(
                    snap.state("json-schema-output"),
                    CapabilityState::Unsupported { .. }
                ),
                "{version}"
            );
        }
        let at = ClaudeSupportMatrix::snapshot(Some("2.1.336"));
        assert!(at.state("json-schema-output").is_capable());
        assert!(!at.state("json-schema-output").is_supported());
        let unknown = ClaudeSupportMatrix::snapshot(None);
        assert_eq!(unknown.state("generation"), CapabilityState::Unknown);
    }

    #[test]
    fn coding_follows_its_floor_and_is_never_supported() {
        let below = ClaudeSupportMatrix::snapshot(Some("2.1.335"));
        assert!(
            matches!(below.state("coding"), CapabilityState::Unsupported { reason } if reason.contains("2.1.336")),
            "coding must be unsupported below its floor"
        );
        let at = ClaudeSupportMatrix::snapshot(Some("2.1.336"));
        assert!(at.state("coding").is_capable());
        assert!(!at.state("coding").is_supported());
        let unknown = ClaudeSupportMatrix::snapshot(None);
        assert_eq!(unknown.state("coding"), CapabilityState::Unknown);
    }

    /// ADR 0055: `sandboxed-coding` is off (`Unsupported`, never `Capable`)
    /// until a record with exactly its profile exists for the exact
    /// version on this OS; an `"all"` record or another OS does not count.
    #[test]
    fn sandboxed_coding_is_off_until_its_own_record_exists() {
        let off = |state: CapabilityState| matches!(state, CapabilityState::Unsupported { .. });
        assert!(off(
            ClaudeSupportMatrix::snapshot(Some("2.1.335")).state("sandboxed-coding")
        ));
        assert!(off(
            ClaudeSupportMatrix::snapshot(Some("2.1.951")).state("sandboxed-coding")
        ));
        assert!(off(
            ClaudeSupportMatrix::snapshot(Some("2.1.0")).state("sandboxed-coding")
        ));
        assert_eq!(
            ClaudeSupportMatrix::snapshot(None).state("sandboxed-coding"),
            CapabilityState::Unknown
        );
        let other_os = if std::env::consts::OS == "linux" {
            "macos"
        } else {
            "linux"
        };
        for (os, profile) in [
            (std::env::consts::OS, "all"),
            (std::env::consts::OS, "coding"),
            (other_os, SANDBOXED_CODING_PROFILE),
        ] {
            ClaudeSupportMatrix::record_qualification(QualificationEvidence {
                cli_version: "2.1.951".to_owned(),
                os: os.to_owned(),
                profile: profile.to_owned(),
                qualified_at: "2026-12-10T00:00:00Z".to_owned(),
                source: "qualification:test-other".to_owned(),
            });
        }
        assert!(off(
            ClaudeSupportMatrix::snapshot(Some("2.1.951")).state("sandboxed-coding")
        ));
        ClaudeSupportMatrix::record_qualification(QualificationEvidence {
            cli_version: "2.1.952".to_owned(),
            os: std::env::consts::OS.to_owned(),
            profile: SANDBOXED_CODING_PROFILE.to_owned(),
            qualified_at: "2026-12-10T00:00:00Z".to_owned(),
            source: "qualification:ADR-0055-test".to_owned(),
        });
        assert_eq!(
            ClaudeSupportMatrix::snapshot(Some("2.1.952")).state("sandboxed-coding"),
            CapabilityState::Supported {
                qualified_version: "2.1.952".to_owned(),
                evidence: "qualification:ADR-0055-test".to_owned(),
            }
        );
        // Exact version string only.
        assert!(off(ClaudeSupportMatrix::snapshot(Some(
            "2.1.952 (Claude Code)"
        ))
        .state("sandboxed-coding")));
    }

    /// ADR 0049 amendment: `Supported` only on the one live-qualified
    /// version, `Capable` elsewhere at or above the floor, never inferred
    /// from the flag-only ledger.
    #[test]
    fn advisor_model_is_supported_only_on_the_qualified_version() {
        for below in ["2.1.258", "2.1.334", "2.1.335"] {
            let snap = ClaudeSupportMatrix::snapshot(Some(below));
            assert!(
                matches!(
                    snap.state("advisor-model"),
                    CapabilityState::Unsupported { .. }
                ),
                "{below}"
            );
        }
        let floor = ClaudeSupportMatrix::snapshot(Some("2.1.335"));
        assert!(
            matches!(floor.state("advisor-model"), CapabilityState::Unsupported { reason } if reason.contains("2.1.336")),
            "advisor-model must name its floor"
        );
        let qualified = ClaudeSupportMatrix::snapshot(Some("2.1.340 (Claude Code)"));
        assert!(
            matches!(
                qualified.state("advisor-model"),
                CapabilityState::Supported { evidence, .. } if evidence.contains("ADR-0049")
            ),
            "2.1.340 carries the recorded live run"
        );
        for version in ["2.1.336", "2.1.339", "2.1.341", "3.0.0"] {
            let at = ClaudeSupportMatrix::snapshot(Some(version));
            let state = at.state("advisor-model");
            assert!(
                matches!(state, CapabilityState::Capable { .. }),
                "{version}: {state:?}"
            );
            assert!(at.supports("advisor-model"), "{version}");
            assert!(!state.is_supported(), "{version}");
        }
        assert!(!crate::discovery::RECORDED_QUALIFIED.contains(&"advisor-model"));
        let unknown = ClaudeSupportMatrix::snapshot(None);
        assert_eq!(unknown.state("advisor-model"), CapabilityState::Unknown);
    }

    #[test]
    fn matrix_compatible_version_admits_required_flags() {
        let snap = ClaudeSupportMatrix::snapshot(Some("2.1.310"));
        assert_eq!(snap.backend, "claude-code");
        assert_eq!(snap.matrix_version, 1);
        assert_eq!(snap.qualified_version, "2.1.310");
        for flag in REQUIRED_WHEN_QUALIFIED {
            assert!(
                snap.state(flag).is_capable(),
                "{flag} must be admitted at 2.1.310"
            );
            // Honest tiers (review §3): only the RECORDED_QUALIFIED ledger
            // earns `Supported`; everything else the floor covers is
            // `Capable` — never presented as tested.
            assert_eq!(
                snap.state(flag).is_supported(),
                crate::discovery::RECORDED_QUALIFIED.contains(flag),
                "{flag}: Supported must mirror the recorded-qualification ledger"
            );
        }
        // Out of scope is never supported, on any version.
        for flag in [
            "vendor-fork",
            "file-input",
            "native-subagents",
            "codex",
            "native-coding-tools",
        ] {
            assert!(!snap.supports(flag), "{flag} must never be supported");
        }
        // ADR 0048: images are admitted but never presented as tested.
        assert!(snap.state("image-input").is_capable());
        assert!(!snap.state("image-input").is_supported());
        let below = ClaudeSupportMatrix::snapshot(Some("2.1.258"));
        assert!(!below.supports("image-input"));
        assert_eq!(snap.qualified_version, "2.1.310");
    }

    #[test]
    fn matrix_below_floor_is_all_unsupported_with_reason() {
        let snap = ClaudeSupportMatrix::snapshot(Some("2.1.258"));
        for flag in REQUIRED_WHEN_QUALIFIED {
            match snap.state(flag) {
                CapabilityState::Unsupported { reason } => {
                    assert!(reason.contains("2.1.259"), "{flag}: {reason}");
                }
                other => panic!("{flag} should be unsupported, got {other:?}"),
            }
        }
        // The floor boundary itself is compatible (Capable, not qualified).
        let at_floor = ClaudeSupportMatrix::snapshot(Some("2.1.259"));
        assert!(at_floor.supports("plain-chat"));
        // Ancient majors are below floor too.
        let ancient = ClaudeSupportMatrix::snapshot(Some("1.9.9"));
        assert!(!ancient.supports("plain-chat"));
    }

    #[test]
    fn matrix_unknown_version_is_honest_unknown() {
        let snap = ClaudeSupportMatrix::snapshot(None);
        assert_eq!(snap.qualified_version, "unknown");
        for flag in agentkit_native::well_known_flags() {
            if matches!(*flag, "native-subagents" | "codex" | "native-coding-tools") {
                continue;
            }
            assert_eq!(snap.state(flag), CapabilityState::Unknown, "{flag}");
        }
        // Out-of-scope is explicit Unsupported even when unobserved.
        for flag in ["native-subagents", "codex", "native-coding-tools"] {
            assert!(matches!(
                snap.state(flag),
                CapabilityState::Unsupported { .. }
            ));
        }
    }

    #[test]
    fn matrix_snapshot_serializes_without_credential_shaped_fields() {
        for version in [Some("2.1.310"), Some("2.0.0"), None] {
            let json = serde_json::to_string(&ClaudeSupportMatrix::snapshot(version)).unwrap();
            let lower = json.to_lowercase();
            for forbidden in [
                "credential",
                "secret",
                "apikey",
                "oauth",
                "keychain",
                "bearer",
            ] {
                assert!(
                    !lower.contains(forbidden),
                    "credential-shaped {forbidden} in {json}"
                );
            }
        }
    }

    #[test]
    fn meets_qualified_floor_is_compatibility_only() {
        // The floor accepts at/above-floor versions — but that is
        // compatibility, NOT qualification (AGENTKIT-116 honesty lane).
        assert!(ClaudeSupportMatrix::meets_qualified_floor("2.1.259"));
        assert!(ClaudeSupportMatrix::meets_qualified_floor(
            "2.1.310 (Claude Code)"
        ));
        assert!(ClaudeSupportMatrix::meets_qualified_floor("10.0.0"));
        assert!(!ClaudeSupportMatrix::meets_qualified_floor("2.1.258"));
        assert!(!ClaudeSupportMatrix::meets_qualified_floor("2.0.999"));
        assert!(!ClaudeSupportMatrix::meets_qualified_floor("garbage"));
        assert!(!ClaudeSupportMatrix::meets_qualified_floor(""));
    }

    #[test]
    fn is_qualified_never_answers_from_the_version_ledger() {
        // A version merely observed (inside the window) is NOT qualified
        // until a real qualification run is recorded for that exact
        // string (AGENTKIT-116 qualification-honesty lane).
        assert!(!ClaudeSupportMatrix::is_qualified("2.1.259"));
        assert!(!ClaudeSupportMatrix::is_qualified("2.1.310 (Claude Code)"));
        assert!(!ClaudeSupportMatrix::is_qualified("10.0.0"));
        // Below-floor and garbage stay false unconditionally.
        assert!(!ClaudeSupportMatrix::is_qualified("2.1.258"));
        assert!(!ClaudeSupportMatrix::is_qualified("2.0.999"));
        assert!(!ClaudeSupportMatrix::is_qualified("garbage"));
        assert!(!ClaudeSupportMatrix::is_qualified(""));
    }

    #[test]
    fn in_ledger_version_without_recorded_qualification_is_not_qualified() {
        // Regression (AGENTKIT-116): version in the ledger WITHOUT a
        // recorded qualification must not be "qualified". Unique version
        // string — no other test records it, so this is deterministic
        // under parallel test execution.
        assert!(ClaudeSupportMatrix::meets_qualified_floor("2.900.0"));
        assert!(ClaudeSupportMatrix::recorded_qualification("2.900.0").is_none());
        assert!(!ClaudeSupportMatrix::is_qualified("2.900.0"));
    }

    #[test]
    fn recorded_qualification_quals_that_exact_version() {
        // Regression (AGENTKIT-116): after recording a qualification run
        // for a version, is_qualified flips to true for that exact string.
        ClaudeSupportMatrix::record_qualification(QualificationEvidence {
            cli_version: "2.901.0".to_owned(),
            os: std::env::consts::OS.to_owned(),
            profile: "all".to_owned(),
            qualified_at: "2026-11-08T00:00:00Z".to_owned(),
            source: "qualification:AGENTKIT-116".to_owned(),
        });
        assert!(ClaudeSupportMatrix::is_qualified("2.901.0"));
        let recorded = ClaudeSupportMatrix::recorded_qualification("2.901.0").expect("recorded");
        assert_eq!(recorded.qualified_at, "2026-11-08T00:00:00Z");
        assert_eq!(recorded.source, "qualification:AGENTKIT-116");
    }

    #[test]
    fn recorded_qualification_does_not_transfer_between_versions() {
        // Regression (AGENTKIT-116): qualification recorded for version A
        // must not qualify version B, even when B is also in the ledger.
        ClaudeSupportMatrix::record_qualification(QualificationEvidence {
            cli_version: "2.902.0".to_owned(),
            os: std::env::consts::OS.to_owned(),
            profile: "all".to_owned(),
            qualified_at: "2026-11-08T00:00:00Z".to_owned(),
            source: "qualification:AGENTKIT-116".to_owned(),
        });
        assert!(ClaudeSupportMatrix::is_qualified("2.902.0"));
        assert!(ClaudeSupportMatrix::meets_qualified_floor("2.903.0"));
        assert!(ClaudeSupportMatrix::recorded_qualification("2.903.0").is_none());
        assert!(!ClaudeSupportMatrix::is_qualified("2.903.0"));
    }

    // S-01: each test owns a distinct `2.<minor>` because the ledger is
    // process-wide and same-minor records now match across patches.
    fn record_for(version: &str, os: &str, profile: &str) {
        ClaudeSupportMatrix::record_qualification(QualificationEvidence {
            cli_version: version.to_owned(),
            os: os.to_owned(),
            profile: profile.to_owned(),
            qualified_at: "2026-12-15T00:00:00Z".to_owned(),
            source: "qualification:S-01".to_owned(),
        });
    }

    fn matched(version: &str, profile: &str) -> Option<QualificationMatch> {
        ClaudeSupportMatrix::recorded_qualification_match_for(
            version,
            std::env::consts::OS,
            profile,
        )
    }

    #[test]
    fn exact_record_wins_over_a_same_minor_record() {
        record_for("2.801.1", std::env::consts::OS, "all");
        record_for("2.801.5", std::env::consts::OS, "all");
        let hit = matched("2.801.5", "all").expect("exact");
        assert_eq!(hit.qualified_by, QualifiedBy::Exact);
        assert_eq!(hit.evidence.cli_version, "2.801.5");
    }

    #[test]
    fn a_patch_update_of_a_qualified_minor_stays_qualified_and_says_so() {
        record_for("2.802.3", std::env::consts::OS, "all");
        for observed in ["2.802.9", "2.802.1", "2.802.9 (Claude Code)"] {
            let hit = matched(observed, "all").expect(observed);
            assert_eq!(
                hit.qualified_by,
                QualifiedBy::SameMinor {
                    qualified_version: "2.802.3".to_owned()
                },
                "{observed}"
            );
            assert!(ClaudeSupportMatrix::is_qualified(observed));
            assert!(ClaudeSupportMatrix::is_qualified_for(observed, "plainChat"));
            let evidence = ClaudeSupportMatrix::recorded_qualification(observed).unwrap();
            assert_eq!(evidence.cli_version, "2.802.3");
        }
    }

    #[test]
    fn same_minor_prefers_the_highest_qualified_patch() {
        record_for("2.803.2", std::env::consts::OS, "all");
        record_for("2.803.7", std::env::consts::OS, "all");
        record_for("2.803.4", std::env::consts::OS, "all");
        let hit = matched("2.803.9", "all").unwrap();
        assert_eq!(
            hit.qualified_by,
            QualifiedBy::SameMinor {
                qualified_version: "2.803.7".to_owned()
            }
        );
    }

    #[test]
    fn a_different_minor_or_major_is_not_qualified() {
        record_for("2.804.1", std::env::consts::OS, "all");
        for observed in ["2.805.1", "3.804.1", "2.804", "garbage", ""] {
            assert!(matched(observed, "all").is_none(), "{observed}");
            assert!(!ClaudeSupportMatrix::is_qualified(observed), "{observed}");
        }
        assert!(ClaudeSupportMatrix::is_qualified("2.804.2"));
    }

    #[test]
    fn version_suffixes_are_normalised_on_both_sides() {
        record_for("2.806.1 (Claude Code)", std::env::consts::OS, "all");
        let exact = matched("2.806.1", "all").unwrap();
        assert_eq!(exact.qualified_by, QualifiedBy::Exact);
        let drift = matched("2.806.4 (Claude Code)", "all").unwrap();
        assert_eq!(
            drift.qualified_by,
            QualifiedBy::SameMinor {
                qualified_version: "2.806.1".to_owned()
            }
        );
    }

    #[test]
    fn same_minor_never_crosses_profile_or_operating_system_or_a_prerelease() {
        record_for("2.807.1", std::env::consts::OS, "plainChat");
        assert!(matched("2.807.4", "plainChat").is_some());
        assert!(matched("2.807.4", "ownedMcpChat").is_none());
        assert!(!ClaudeSupportMatrix::is_qualified("2.807.4"));
        record_for("2.808.1", "plan9", "all");
        assert!(matched("2.808.4", "all").is_none());
        record_for("2.809.1-beta", std::env::consts::OS, "all");
        assert!(matched("2.809.4", "all").is_none());
        assert_eq!(
            matched("2.809.1-beta", "all").unwrap().qualified_by,
            QualifiedBy::Exact
        );
    }

    #[test]
    fn qualification_does_not_transfer_between_operating_systems() {
        // Review §3: a pass recorded for another OS says nothing about
        // this one — the ledger must be matched per OS, not per version.
        ClaudeSupportMatrix::record_qualification(QualificationEvidence {
            cli_version: "2.904.0".to_owned(),
            os: "plan9".to_owned(),
            profile: "all".to_owned(),
            qualified_at: "2026-11-08T00:00:00Z".to_owned(),
            source: "qualification:AGENTKIT-116-foreign-os".to_owned(),
        });
        assert!(
            !ClaudeSupportMatrix::is_qualified("2.904.0"),
            "a foreign-OS entry never qualifies this host"
        );
        assert!(
            ClaudeSupportMatrix::recorded_qualification_for("2.904.0", "plan9", "all").is_some(),
            "the evidence exists — it just belongs to another OS"
        );
    }

    #[test]
    fn qualification_does_not_transfer_between_profiles() {
        // Review §3: a plain-Chat run does not qualify the governed-MCP
        // loop; only an `"all"` entry qualifies unspecified lookups.
        ClaudeSupportMatrix::record_qualification(QualificationEvidence {
            cli_version: "2.905.0".to_owned(),
            os: std::env::consts::OS.to_owned(),
            profile: "plainChat".to_owned(),
            qualified_at: "2026-11-08T00:00:00Z".to_owned(),
            source: "qualification:AGENTKIT-118-plain".to_owned(),
        });
        assert!(
            ClaudeSupportMatrix::is_qualified_for("2.905.0", "plainChat"),
            "the profile that ran is qualified"
        );
        assert!(
            !ClaudeSupportMatrix::is_qualified_for("2.905.0", "ownedMcpChat"),
            "the profile that never ran is not"
        );
        assert!(
            !ClaudeSupportMatrix::is_qualified("2.905.0"),
            "a single-profile run never qualifies the unspecified view"
        );
    }

    fn target_with(snapshot: agentkit_native::CapabilitySnapshot) -> ExecutionTarget {
        ExecutionTarget::Native(NativeExecutionTarget {
            schema_version: EXECUTION_TARGET_SCHEMA_VERSION,
            backend: "claude-code".to_owned(),
            backend_version: Some("2.1.258".to_owned()),
            profile: NativeProfile::PlainChat,
            executable: "/usr/local/bin/claude".to_owned(),
            requested_model: None,
            requested_effort: None,
            auth_expectation: AuthExpectation::AsConfigured,
            capabilities: snapshot,
            config_identity: "sha256:test".to_owned(),
            system_prompt_revision: None,
            content: ContentPolicy::default(),
            feature_class: None,
            coding: None,
            advisor_model: None,
            reasoning_summaries: false,
        })
    }

    #[test]
    fn below_floor_snapshot_fails_admission_validation() {
        let target = target_with(ClaudeSupportMatrix::snapshot(Some("2.1.258")));
        let violations = validate_execution_target(&target).unwrap_err();
        assert!(
            violations
                .iter()
                .any(|v| v.code == "capability_unsupported"),
            "expected capability_unsupported, got {violations:?}"
        );
    }

    #[test]
    fn unknown_version_snapshot_fails_admission_validation() {
        let target = target_with(ClaudeSupportMatrix::snapshot(None));
        let violations = validate_execution_target(&target).unwrap_err();
        assert!(violations.iter().any(|v| v.code == "capability_unknown"));
    }

    #[test]
    fn compatible_snapshot_passes_admission_validation() {
        let mut target = target_with(ClaudeSupportMatrix::snapshot(Some("2.1.310")));
        if let ExecutionTarget::Native(native) = &mut target {
            native.backend_version = Some("2.1.310".to_owned());
        }
        validate_execution_target(&target).unwrap();
    }

    #[test]
    fn version_triple_parser_is_first_match() {
        assert_eq!(
            parse_version_triple("2.1.310 (Claude Code)"),
            Some((2, 1, 310))
        );
        assert_eq!(parse_version_triple("claude 10.20.30"), Some((10, 20, 30)));
        assert_eq!(parse_version_triple("no numbers here"), None);
        assert_eq!(parse_version_triple("2.1"), None);
    }

    // ---- F13 (round 4): profile-scoped evidence access + durable loads ----

    fn qual_record(
        version: &str,
        os: &str,
        profile: &str,
        qualified_at: &str,
        source: &str,
    ) -> QualificationRecord {
        QualificationRecord {
            version: version.to_owned(),
            os: os.to_owned(),
            profile: profile.to_owned(),
            qualified_at: qualified_at.to_owned(),
            source: source.to_owned(),
        }
    }

    const F13_OS: &str = std::env::consts::OS;
    const F13_TS: &str = "2026-11-08T00:00:00Z";

    #[test]
    fn qualification_timestamp_parser_is_strict() {
        // Well-formed instants parse; zones normalize to the same instant.
        assert_eq!(
            parse_qualification_timestamp("1970-01-01T00:00:00Z"),
            Some(0)
        );
        assert_eq!(
            parse_qualification_timestamp("2026-11-08T02:00:00+02:00"),
            parse_qualification_timestamp("2026-11-08T00:00:00Z")
        );
        assert_eq!(
            parse_qualification_timestamp("2026-11-08T00:00:00-05:00"),
            Some(parse_qualification_timestamp("2026-11-08T00:00:00Z").unwrap() + 5 * 3600)
        );
        assert!(
            parse_qualification_timestamp("2026-11-05T00:00:00Z").unwrap()
                < parse_qualification_timestamp("2026-11-07T00:00:00Z").unwrap()
        );
        // Leap years and the RFC 3339 leap second are honored.
        assert!(parse_qualification_timestamp("2024-02-29T23:59:60Z").is_some());
        // Absurd shapes are refused, never guessed.
        for garbage in [
            "",
            "yesterday",
            "2026-11-08",
            "2026-11-08T00:00:00",
            "2026-11-08 00:00:00Z",
            "2026-11-08T00:00:00Z ",
            "2026-11-08T00:00:00+0100",
            "2026-11-08T00:00:00.Z",
            "2026-13-01T00:00:00Z",
            "2026-02-30T00:00:00Z",
            "2025-02-29T00:00:00Z",
            "2026-11-08T24:00:00Z",
            "2026-11-08T00:60:00Z",
            "0000-01-01T00:00:00Z",
        ] {
            assert_eq!(
                parse_qualification_timestamp(garbage),
                None,
                "{garbage} must be refused"
            );
        }
    }

    #[test]
    fn loaded_plain_chat_record_qualifies_only_its_profile() {
        // F13: consumers need profile-scoped truth — a plainChat-only run
        // must qualify plainChat and nothing else.
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_records(&[qual_record(
                "2.910.0",
                F13_OS,
                "plainChat",
                F13_TS,
                "qualification:F13-plain",
            )]),
            1
        );
        assert!(
            ClaudeSupportMatrix::is_qualified_for("2.910.0", "plainChat"),
            "the profile that ran is qualified"
        );
        assert!(
            !ClaudeSupportMatrix::is_qualified_for("2.910.0", "ownedMcpChat"),
            "the profile that never ran is not"
        );
        assert!(
            !ClaudeSupportMatrix::is_qualified("2.910.0"),
            "a single-profile run never qualifies the unspecified 'all' view"
        );
        assert!(
            ClaudeSupportMatrix::recorded_qualification("2.910.0").is_none(),
            "the generic accessor only sees 'all' records"
        );
    }

    #[test]
    fn recorded_qualification_for_exposes_evidence_and_prefers_exact_profile() {
        // F13: the accessor returns the MATCHING record's evidence, and an
        // exact-profile record is surfaced even when a newer "all" record
        // exists for the same (version, os).
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_records(&[
                qual_record(
                    "2.911.0",
                    F13_OS,
                    "plainChat",
                    "2026-11-01T00:00:00Z",
                    "qualification:F13-exact",
                ),
                qual_record(
                    "2.911.0",
                    F13_OS,
                    "all",
                    "2026-11-05T00:00:00Z",
                    "qualification:F13-all",
                ),
            ]),
            2
        );
        let exact = ClaudeSupportMatrix::recorded_qualification_for("2.911.0", F13_OS, "plainChat")
            .expect("plainChat evidence");
        assert_eq!(exact.cli_version, "2.911.0");
        assert_eq!(exact.os, F13_OS);
        assert_eq!(exact.profile, "plainChat", "the exact record wins");
        assert_eq!(exact.qualified_at, "2026-11-01T00:00:00Z");
        assert_eq!(exact.source, "qualification:F13-exact");
        let fallback =
            ClaudeSupportMatrix::recorded_qualification_for("2.911.0", F13_OS, "ownedMcpChat")
                .expect("'all' fallback evidence");
        assert_eq!(fallback.profile, "all");
        assert_eq!(fallback.source, "qualification:F13-all");
        // Another OS never sees this host's evidence.
        assert!(
            ClaudeSupportMatrix::recorded_qualification_for("2.911.0", "plan9", "plainChat")
                .is_none()
        );
    }

    #[test]
    fn loaded_all_record_qualifies_every_profile() {
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_records(&[qual_record(
                "2.912.0",
                F13_OS,
                "all",
                F13_TS,
                "qualification:F13-all-profiles",
            )]),
            1
        );
        assert!(ClaudeSupportMatrix::is_qualified("2.912.0"));
        for profile in ["plainChat", "ownedMcpChat", "someCustomProfile"] {
            assert!(
                ClaudeSupportMatrix::is_qualified_for("2.912.0", profile),
                "'all' qualifies {profile}"
            );
            let evidence =
                ClaudeSupportMatrix::recorded_qualification_for("2.912.0", F13_OS, profile)
                    .expect("'all' fallback evidence");
            assert_eq!(evidence.profile, "all");
        }
        assert!(ClaudeSupportMatrix::recorded_qualification("2.912.0").is_some());
    }

    #[test]
    fn load_qualification_json_populates_the_ledger() {
        // The JSON text path must land records in the ledger equivalently
        // to record_qualification (F13): camelCase qualifiedAt, extra
        // fields ignored, idempotent on reload.
        let text = format!(
            r#"[{{"version":"2.913.0","os":"{F13_OS}","profile":"plainChat",
                "qualifiedAt":"2026-11-08T12:00:00Z","source":"qualification:F13-json",
                "reviewer":{{"extra":"fields are ignored"}}}}]"#
        );
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_json(&text).unwrap(),
            1
        );
        assert!(ClaudeSupportMatrix::is_qualified_for(
            "2.913.0",
            "plainChat"
        ));
        let evidence =
            ClaudeSupportMatrix::recorded_qualification_for("2.913.0", F13_OS, "plainChat")
                .expect("loaded from JSON text");
        assert_eq!(evidence.source, "qualification:F13-json");
        assert_eq!(evidence.qualified_at, "2026-11-08T12:00:00Z");
        // Reloading the same evidence merges, adds nothing, clears nothing.
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_json(&text).unwrap(),
            0
        );
        assert!(ClaudeSupportMatrix::is_qualified_for(
            "2.913.0",
            "plainChat"
        ));
    }

    #[test]
    fn load_qualification_file_roundtrips_the_stable_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qualification-ledger.json");
        let records = [qual_record(
            "2.914.0",
            F13_OS,
            "ownedMcpChat",
            "2026-11-08T09:30:00+01:00",
            "qualification:F13-file",
        )];
        let json = serde_json::to_string(&records).unwrap();
        assert!(
            json.contains("\"qualifiedAt\""),
            "wire schema is camelCase qualifiedAt: {json}"
        );
        std::fs::write(&path, &json).unwrap();
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_file(&path).unwrap(),
            1
        );
        assert!(ClaudeSupportMatrix::is_qualified_for(
            "2.914.0",
            "ownedMcpChat"
        ));
        assert_eq!(
            ClaudeSupportMatrix::recorded_qualification_for("2.914.0", F13_OS, "ownedMcpChat")
                .expect("loaded from file")
                .source,
            "qualification:F13-file"
        );
        // Missing file: actionable, retryable refusal.
        let missing = dir.path().join("nope.json");
        let err = ClaudeSupportMatrix::load_qualification_file(&missing).unwrap_err();
        assert_eq!(err.code, "qualification_ledger_unreadable");
        assert!(err.retryable);
        // Whole-document syntax faults are refused, not half-loaded.
        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, "{ not json").unwrap();
        let err = ClaudeSupportMatrix::load_qualification_file(&broken).unwrap_err();
        assert_eq!(err.code, "qualification_ledger_unloadable");
        assert!(!err.retryable);
    }

    #[test]
    fn malformed_records_are_refused_by_the_loader() {
        // Blank/whitespace identity fields and absurd qualifiedAt strings
        // never enter the ledger; the one honest record still loads (F13).
        let batch = [
            qual_record("2.915.0", "   ", "plainChat", F13_TS, "s"),
            qual_record("2.916.0", F13_OS, "  ", F13_TS, "s"),
            qual_record("2.917.0", F13_OS, "plainChat", "last tuesday", "s"),
            qual_record("2.918.0", F13_OS, "plainChat", "2026-02-30T00:00:00Z", "s"),
            qual_record("2.919.0", F13_OS, "plainChat", F13_TS, "   "),
            qual_record(
                "2.922.0",
                F13_OS,
                "plainChat",
                F13_TS,
                "qualification:F13-valid",
            ),
        ];
        assert_eq!(ClaudeSupportMatrix::load_qualification_records(&batch), 1);
        assert!(ClaudeSupportMatrix::is_qualified_for(
            "2.922.0",
            "plainChat"
        ));
        // None of the malformed ones exists in the ledger.
        assert!(
            ClaudeSupportMatrix::recorded_qualification_for("2.915.0", "   ", "plainChat")
                .is_none()
        );
        assert!(ClaudeSupportMatrix::recorded_qualification_for("2.916.0", F13_OS, "  ").is_none());
        assert!(
            ClaudeSupportMatrix::recorded_qualification_for("2.917.0", F13_OS, "plainChat")
                .is_none()
        );
        assert!(
            ClaudeSupportMatrix::recorded_qualification_for("2.918.0", F13_OS, "plainChat")
                .is_none()
        );
        assert!(
            ClaudeSupportMatrix::recorded_qualification_for("2.919.0", F13_OS, "plainChat")
                .is_none()
        );
        assert!(!ClaudeSupportMatrix::is_qualified("2.917.0"));
        // Missing or wrongly typed required fields fail the whole parse.
        let missing_source = format!(
            r#"[{{"version":"2.924.0","os":"{F13_OS}","profile":"plainChat","qualifiedAt":"{F13_TS}"}}]"#
        );
        let err = ClaudeSupportMatrix::load_qualification_json(&missing_source).unwrap_err();
        assert_eq!(err.code, "qualification_ledger_unloadable");
        assert!(
            ClaudeSupportMatrix::recorded_qualification_for("2.924.0", F13_OS, "plainChat")
                .is_none()
        );
        let not_an_array = format!(
            r#"{{"version":"2.924.0","os":"{F13_OS}","profile":"plainChat","qualifiedAt":"{F13_TS}","source":"s"}}"#
        );
        assert!(ClaudeSupportMatrix::load_qualification_json(&not_an_array).is_err());
    }

    #[test]
    fn load_merges_latest_qualified_at_wins_without_clearing() {
        // Same key (version, os, profile): newest qualifiedAt wins; older
        // loads are no-ops; other keys stay untouched (never cleared).
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_records(&[qual_record(
                "2.920.0",
                F13_OS,
                "plainChat",
                "2026-11-05T00:00:00Z",
                "source:new",
            )]),
            1
        );
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_records(&[qual_record(
                "2.920.0",
                F13_OS,
                "plainChat",
                "2026-11-01T00:00:00Z",
                "source:old",
            )]),
            0,
            "an older record never displaces newer evidence"
        );
        let held = ClaudeSupportMatrix::recorded_qualification_for("2.920.0", F13_OS, "plainChat")
            .expect("kept");
        assert_eq!(held.qualified_at, "2026-11-05T00:00:00Z");
        assert_eq!(held.source, "source:new");
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_records(&[qual_record(
                "2.920.0",
                F13_OS,
                "plainChat",
                "2026-11-07T00:00:00Z",
                "source:newest",
            )]),
            1,
            "a newer record replaces the incumbent"
        );
        assert_eq!(
            ClaudeSupportMatrix::recorded_qualification_for("2.920.0", F13_OS, "plainChat")
                .expect("replaced")
                .qualified_at,
            "2026-11-07T00:00:00Z"
        );
        // A mixed batch leaves the merged 2.920.0 entry intact and adds a
        // different key — merging never clears existing entries.
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_records(&[
                qual_record(
                    "2.920.0",
                    F13_OS,
                    "plainChat",
                    "2026-11-02T00:00:00Z",
                    "source:stale",
                ),
                qual_record(
                    "2.921.0",
                    F13_OS,
                    "ownedMcpChat",
                    F13_TS,
                    "qualification:F13-second",
                ),
            ]),
            1
        );
        assert_eq!(
            ClaudeSupportMatrix::recorded_qualification_for("2.920.0", F13_OS, "plainChat")
                .expect("still there")
                .source,
            "source:newest"
        );
        assert!(ClaudeSupportMatrix::is_qualified_for(
            "2.921.0",
            "ownedMcpChat"
        ));
        // Same-key duplicates recorded via the low-level path collapse to
        // the newest load, and an incumbent with an unparseable stamp (only
        // reachable via record_qualification) is superseded by any valid one.
        ClaudeSupportMatrix::record_qualification(QualificationEvidence {
            cli_version: "2.923.0".to_owned(),
            os: F13_OS.to_owned(),
            profile: "plainChat".to_owned(),
            qualified_at: "2026-11-01T00:00:00Z".to_owned(),
            source: "qualification:F13-dup-a".to_owned(),
        });
        ClaudeSupportMatrix::record_qualification(QualificationEvidence {
            cli_version: "2.923.0".to_owned(),
            os: F13_OS.to_owned(),
            profile: "plainChat".to_owned(),
            qualified_at: "2026-11-02T00:00:00Z".to_owned(),
            source: "qualification:F13-dup-b".to_owned(),
        });
        ClaudeSupportMatrix::record_qualification(QualificationEvidence {
            cli_version: "2.923.0".to_owned(),
            os: F13_OS.to_owned(),
            profile: "governed".to_owned(),
            qualified_at: "not a timestamp".to_owned(),
            source: "qualification:F13-garbage-stamp".to_owned(),
        });
        assert_eq!(
            ClaudeSupportMatrix::load_qualification_records(&[
                qual_record(
                    "2.923.0",
                    F13_OS,
                    "plainChat",
                    "2026-11-03T00:00:00Z",
                    "source:merged",
                ),
                qual_record(
                    "2.923.0",
                    F13_OS,
                    "governed",
                    F13_TS,
                    "source:governed-valid",
                ),
            ]),
            2
        );
        let deduped =
            ClaudeSupportMatrix::recorded_qualification_for("2.923.0", F13_OS, "plainChat")
                .expect("deduped");
        assert_eq!(deduped.qualified_at, "2026-11-03T00:00:00Z");
        assert_eq!(deduped.source, "source:merged");
        assert_eq!(
            ClaudeSupportMatrix::recorded_qualification_for("2.923.0", F13_OS, "governed")
                .expect("garbage stamp superseded")
                .source,
            "source:governed-valid"
        );
    }
}
