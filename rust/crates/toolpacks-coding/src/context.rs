//! Per-pack environment and the tool wrapper. Mirrors
//! `packages/toolpacks-coding/src/context.ts`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use agentkit_core::{
    AliasTable, CoreError, Tool, ToolConstraint, ToolContext, ToolDefinition, ToolResult,
    failure_catalog, normalise,
};
use async_trait::async_trait;
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::coordination::WorkspaceCoordinator;
use crate::errors::CodingError;
use crate::limits::CodingLimits;
use crate::paths::canonical_root;
use crate::types::{Clock, SandboxMode};

const MAX_SOURCE_SNAPSHOTS: usize = 64;
const MAX_SOURCE_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct SourceSnapshot {
    pub requested_path: String,
    pub canonical_path: String,
    pub sha256: String,
    pub text: String,
}

#[derive(Default)]
struct SourceSnapshotCache {
    entries: VecDeque<(String, SourceSnapshot, usize)>,
    total_bytes: usize,
}

impl SourceSnapshotCache {
    fn remove_chat(&mut self, chat_id: &str, keep: &std::collections::HashSet<(String, String)>) {
        self.entries.retain(|(owner, snapshot, bytes)| {
            let remove = owner == chat_id
                && !keep.contains(&(snapshot.canonical_path.clone(), snapshot.sha256.clone()));
            if remove {
                self.total_bytes = self.total_bytes.saturating_sub(*bytes);
            }
            !remove
        });
    }

    fn insert(&mut self, chat_id: &str, snapshot: SourceSnapshot) {
        let bytes = snapshot.text.len();
        if bytes > MAX_SOURCE_SNAPSHOT_BYTES {
            return;
        }
        self.entries.retain(|(owner, prior, size)| {
            let duplicate = owner == chat_id
                && prior.requested_path == snapshot.requested_path
                && prior.canonical_path == snapshot.canonical_path
                && prior.sha256 == snapshot.sha256;
            if duplicate {
                self.total_bytes = self.total_bytes.saturating_sub(*size);
            }
            !duplicate
        });
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries
            .push_front((chat_id.to_owned(), snapshot, bytes));
        while self.entries.len() > MAX_SOURCE_SNAPSHOTS
            || self.total_bytes > MAX_SOURCE_SNAPSHOT_BYTES
        {
            if let Some((_, _, size)) = self.entries.pop_back() {
                self.total_bytes = self.total_bytes.saturating_sub(size);
            } else {
                break;
            }
        }
    }
}

/// What every tool body needs; built once per pack.
pub struct PackEnv {
    pub workspace_root: String,
    pub limits: CodingLimits,
    pub allow_sensitive: bool,
    pub clock: Clock,
    pub sandbox: SandboxMode,
    pub network: bool,
    pub allow_git_writes: bool,
    pub test_commands: Vec<String>,
    pub platform: String,
    pub sandbox_exec_path: String,
    pub coordinator: Arc<dyn WorkspaceCoordinator>,
    /// Longest a mutation waits for a lease before `workspace_busy`.
    pub coordination_wait_ms: u64,
    /// Base environment for spawned commands; `None` = host process env.
    pub environment: Option<Arc<HashMap<String, String>>>,
    /// Canonical read-only roots (skill bundles); see `with_read_only_roots`.
    pub read_only_roots: Vec<String>,
    root: Mutex<Option<Result<String, CodingError>>>,
    scratch: Mutex<Option<Result<String, CodingError>>>,
    source_snapshots: Mutex<SourceSnapshotCache>,
    closed: agentkit_core::CancellationToken,
}

#[derive(Clone)]
pub struct EnvInit {
    pub workspace_root: String,
    pub limits: CodingLimits,
    pub allow_sensitive: bool,
    pub clock: Clock,
    pub sandbox: SandboxMode,
    pub network: bool,
    pub allow_git_writes: bool,
    pub test_commands: Vec<String>,
    pub platform: String,
    pub sandbox_exec_path: String,
    pub coordinator: Arc<dyn WorkspaceCoordinator>,
    pub coordination_wait_ms: u64,
    pub environment: Option<Arc<HashMap<String, String>>>,
}

impl PackEnv {
    pub fn new(init: EnvInit) -> Self {
        Self {
            workspace_root: init.workspace_root,
            limits: init.limits,
            allow_sensitive: init.allow_sensitive,
            clock: init.clock,
            sandbox: init.sandbox,
            network: init.network,
            allow_git_writes: init.allow_git_writes,
            test_commands: init.test_commands,
            platform: init.platform,
            sandbox_exec_path: init.sandbox_exec_path,
            coordinator: init.coordinator,
            coordination_wait_ms: init.coordination_wait_ms,
            environment: init.environment,
            read_only_roots: Vec::new(),
            root: Mutex::new(None),
            scratch: Mutex::new(None),
            source_snapshots: Mutex::new(SourceSnapshotCache::default()),
            closed: agentkit_core::CancellationToken::new(),
        }
    }

    /// Grants the (already canonical) read-only roots.
    pub fn with_read_only_roots(mut self, roots: Vec<String>) -> Self {
        self.read_only_roots = roots;
        self
    }

    /// Canonical workspace root (resolved lazily, cached).
    pub async fn root(&self) -> Result<String, CodingError> {
        let mut cached = self.root.lock().await;
        if let Some(root) = &*cached {
            return root.clone();
        }
        let root = canonical_root(&self.workspace_root).await;
        // A failure (workspace not created yet, transient IO) is not cached:
        // the next call retries.
        if let Ok(resolved) = &root {
            *cached = Some(Ok(resolved.clone()));
        }
        root
    }

    /// Private scratch directory outside the workspace (created lazily).
    pub async fn scratch(&self) -> Result<String, CodingError> {
        let mut cached = self.scratch.lock().await;
        if let Some(scratch) = &*cached {
            return scratch.clone();
        }
        let created = create_scratch().await;
        *cached = Some(created.clone());
        created
    }

    pub async fn dispose(&self) {
        self.close();
        *self.source_snapshots.lock().await = SourceSnapshotCache::default();
        let dir = {
            let mut cached = self.scratch.lock().await;

            cached.take()
        };
        if let Some(Ok(dir)) = dir {
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }

    pub(crate) fn close(&self) {
        self.closed.cancel();
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    pub(crate) async fn closed(&self) {
        self.closed.cancelled().await;
    }

    pub(crate) async fn cache_source_snapshot(
        &self,
        chat_id: Option<&str>,
        snapshot: SourceSnapshot,
    ) {
        if let Some(chat_id) = chat_id {
            self.source_snapshots.lock().await.insert(chat_id, snapshot);
        }
    }

    /// Returns only bytes from a complete read that the host still exposes in
    /// this chat's provider view. Stale or masked read records evict cached
    /// bytes before lookup; cache data is never added to model metadata.
    pub(crate) async fn visible_source_snapshot(
        &self,
        context: &ToolContext,
        requested_path: &str,
    ) -> Result<SourceSnapshot, CodingError> {
        let Some(chat_id) = context.chat_id.as_deref() else {
            return Err(CodingError::new(
                "file_not_read",
                "A source range requires a complete read in this chat.",
            ));
        };
        let reads = context
            .metadata
            .get(agentkit_core::LIVE_READS_METADATA_KEY)
            .and_then(Value::as_array)
            .ok_or_else(|| {
                CodingError::new(
                    "file_not_read",
                    "A source range requires a complete read still visible in this chat.",
                )
            })?;
        let keep = reads
            .iter()
            .filter_map(|read| {
                Some((
                    read.get("path")?.as_str()?.to_owned(),
                    read.get("sha256")?.as_str()?.to_owned(),
                ))
            })
            .collect::<std::collections::HashSet<_>>();
        let mut cache = self.source_snapshots.lock().await;
        cache.remove_chat(chat_id, &keep);
        if let Some(index) = cache.entries.iter().position(|(owner, snapshot, _)| {
            owner == chat_id
                && snapshot.requested_path == requested_path
                && keep.contains(&(snapshot.canonical_path.clone(), snapshot.sha256.clone()))
                && reads.iter().any(|read| {
                    read.get("path").and_then(Value::as_str) == Some(&snapshot.canonical_path)
                        && read.get("sha256").and_then(Value::as_str) == Some(&snapshot.sha256)
                        && read.get("offset").and_then(Value::as_i64) == Some(1)
                        && read.get("lines").and_then(Value::as_u64)
                            == Some(crate::truncate::split_lines(&snapshot.text).len() as u64)
                })
        }) && let Some(entry) = cache.entries.remove(index)
        {
            let result = entry.1.clone();
            cache.entries.push_front(entry);
            return Ok(result);
        }
        // A partial, masked, clipped or otherwise stale result is not enough
        // to retain source bytes for a later write proposal.
        cache.remove_chat(chat_id, &std::collections::HashSet::new());
        Err(CodingError::new(
            "file_not_read",
            "Read the complete source file in this chat before using a source range.",
        ))
    }
}

// The cached root/scratch cells live beside the immutable configuration.

async fn create_scratch() -> Result<String, CodingError> {
    let base = std::env::temp_dir();
    let base = tokio::fs::canonicalize(&base)
        .await
        .unwrap_or(base)
        .to_string_lossy()
        .into_owned();
    for _ in 0..64 {
        let candidate = format!("{base}/agentkit-coding-{}", uuid::Uuid::new_v4().simple());
        match create_private_dir(&candidate).await {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(CodingError::new("io_error", error.to_string()));
            }
        }
    }
    Err(CodingError::new(
        "io_error",
        "could not create a scratch directory",
    ))
}

/// Creates the directory with mode 0700 from the start, so it is never
/// briefly visible with the umask-derived mode.
async fn create_private_dir(path: &str) -> std::io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(path)
    })
    .await
    .map_err(|error| std::io::Error::other(error.to_string()))?
}

/// What a tool body returns; `define_tool` shapes it into a `ToolResult`.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub ok: bool,
    /// The text the model sees.
    pub text: String,
    pub summary: Option<String>,
    pub truncated: bool,
    pub warnings: Vec<String>,
    /// Structured details for UIs; the model sees `text`.
    pub details: Option<Value>,
}

impl Outcome {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            ok: true,
            text: text.into(),
            summary: None,
            truncated: false,
            warnings: vec![],
            details: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolEffect {
    Read,
    Write,
}

impl ToolEffect {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// A rule between parameters that the schema cannot express: its metadata
/// (listed on the tool, lint rule L8) plus the pure check that enforces it.
pub struct ConstraintSpec {
    pub constraint: ToolConstraint,
    /// `true` when the arguments break the rule.
    pub violated: fn(&Map<String, Value>) -> bool,
}

pub struct ToolSpec {
    pub name: &'static str,
    pub effect: ToolEffect,
    pub capability: &'static str,
    pub description: String,
    pub input_schema: Value,
    pub timeout_ms: u64,
    /// Example calls, each a complete valid argument object (lint rule L11).
    pub examples: Vec<Value>,
    /// Cross-parameter rules; the wrapper enforces them before the body runs.
    pub constraints: Vec<ConstraintSpec>,
    /// Parameter names this tool accepted before a rename: `(alias, canonical)`.
    pub aliases: &'static [(&'static str, &'static str)],
}

/// A tool failure as the one failure type: the model reads the message, then
/// "Why:" and "Next:"; the structured failure rides in `details` so the run
/// records the real code (`edit_no_match`), not a generic one.
pub fn failure(error: &CodingError) -> Outcome {
    // The `code: message` line stays (the TypeScript pack and its tests read
    // it); the Why and Next lines are what the failure type adds.
    let line = format!("{}: {}", error.code, error.message);
    let failure = failure_catalog::failure(&error.code, &line, None);
    let text = failure_catalog::render(&failure);
    Outcome {
        ok: false,
        summary: Some(text.clone()),
        text,
        truncated: false,
        warnings: vec![],
        details: Some(json!({"failure": failure_catalog::failure_json(&failure)})),
    }
}

/// Map an unexpected failure the way `toCodingError` does: an aborted call
/// reports `aborted`; anything else is `io_error` with a bounded message.
pub fn to_coding_error(message: impl Into<String>, cancelled: bool) -> CodingError {
    if cancelled {
        return CodingError::new("aborted", "the call was aborted");
    }
    let message: String = message.into();
    CodingError::new("io_error", message.chars().take(500).collect::<String>())
}

type BoxBody = Arc<dyn Fn(ToolContext, Value) -> BoxFuture<'static, Outcome> + Send + Sync>;
type BoxPreparer =
    Arc<dyn Fn(ToolContext, Value) -> BoxFuture<'static, Result<Value, CodingError>> + Send + Sync>;

struct WrappedTool {
    definition: ToolDefinition,
    body: BoxBody,
    preparer: Option<BoxPreparer>,
    /// The argument shape `preparer` produces, when it differs from the
    /// model-facing `definition.input_schema`.
    prepared_schema: Option<Value>,
    /// The tool's real execution environment (workspace root, sandbox and
    /// network policy, runner selection): the durable receipt binds to it
    /// so a recorded result replays only for the SAME environment. `None`
    /// keeps the historical empty-object binding.
    effect_context: Option<Value>,
    constraints: Vec<ConstraintSpec>,
    aliases: Vec<(String, String)>,
    alias_table: AliasTable,
}

impl WrappedTool {
    /// Roadmap 2.2: the model-facing value of a finished call. With an output
    /// store in play and a result over the inline limit, a rule may shape it:
    /// the model reads the shaped text and the gate keeps the raw text behind
    /// a handle. Otherwise (no store, a result within the limit, no rule) the
    /// text goes out unchanged, so nothing is hidden unrecoverably.
    async fn model_value(
        &self,
        context: &ToolContext,
        input: &Value,
        outcome: &mut Outcome,
    ) -> Value {
        let plain = Value::String(outcome.text.clone());
        let in_play = context
            .metadata
            .get(agentkit_core::OUTPUT_STORE_METADATA_KEY)
            .and_then(Value::as_bool)
            == Some(true);
        let inline_limit = context
            .metadata
            .get(agentkit_core::OUTPUT_INLINE_LIMIT_METADATA_KEY)
            .and_then(Value::as_u64)
            .and_then(|limit| usize::try_from(limit).ok())
            .unwrap_or(crate::shape::DEFAULT_INLINE_LIMIT);
        if self.definition.name == "read_file" && in_play && outcome.text.len() > inline_limit {
            // The model gets a preview or an outline of this read: the host
            // reads `complete` from the persisted details and never treats
            // the result as the whole text.
            mark_incomplete(outcome.details.as_mut());
        }
        if !in_play {
            return plain;
        }
        let tool = self.definition.name.as_str();
        let full = if outcome.text.len() > inline_limit {
            full_log(tool, outcome).await
        } else {
            None
        };
        let Some(shape) = crate::shape::shape_for_store(tool, input, outcome, inline_limit, full)
        else {
            return plain;
        };
        if tool == "read_file" {
            // The model saw an outline, not the file: the read ledger must not
            // let a later overwrite rest on a full read.
            let sha = outcome
                .details
                .as_ref()
                .and_then(|details| details.get("sha256"))
                .and_then(Value::as_str);
            if let Some(sha) = sha {
                crate::version_ledger::mark_partial(context.chat_id.as_deref(), sha);
            }
        }
        agentkit_core::shaped_value(
            &shape.raw,
            &shape.shaped.text,
            shape.shaped.hidden,
            &shape.shaped.what,
            shape.shaped.note.as_deref(),
        )
    }

    /// The call pipeline already normalises real calls; this keeps direct
    /// callers on the same canonical names, and says what it did.
    fn normalised(&self, input: Value) -> (Value, Vec<String>) {
        let normalised = normalise(
            &self.alias_table,
            &self.definition.name,
            &self.definition.input_schema,
            input,
        );
        (normalised.args, normalised.aliases_used)
    }

    fn broken_constraint(&self, input: &Value) -> Option<&ConstraintSpec> {
        let map = input.as_object()?;
        self.constraints.iter().find(|spec| (spec.violated)(map))
    }
}

#[async_trait]
impl Tool for WrappedTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    fn prepares_arguments(&self) -> bool {
        self.preparer.is_some()
    }

    fn prepared_input_schema(&self) -> Option<Value> {
        self.prepared_schema.clone()
    }

    async fn prepare_arguments(
        &self,
        context: ToolContext,
        input: Value,
    ) -> Result<Value, CoreError> {
        match &self.preparer {
            Some(prepare) => prepare(context, input)
                .await
                .map_err(|error| CoreError::new(&error.code, &error.message)),
            None => Ok(input),
        }
    }

    fn effect_context(&self) -> Option<Value> {
        self.effect_context.clone()
    }

    fn arg_aliases(&self) -> Vec<(String, String)> {
        self.aliases.clone()
    }

    fn constraints(&self) -> Vec<ToolConstraint> {
        self.constraints
            .iter()
            .map(|spec| spec.constraint.clone())
            .collect()
    }

    fn check_constraints(&self, input: &Value) -> Option<String> {
        self.broken_constraint(input)
            .map(|spec| spec.constraint.code.clone())
    }

    fn records_command_start(&self) -> bool {
        self.effect_context.is_some()
            && self.definition.capability == "process.exec"
            && matches!(self.definition.name.as_str(), "run_command" | "run_tests")
    }

    async fn execute(&self, context: ToolContext, input: Value) -> Result<ToolResult, CoreError> {
        let (input, applied) = self.normalised(input);
        let mut outcome = match self.broken_constraint(&input) {
            Some(spec) => {
                // The teaching error carries its code for lint and logs;
                // `failure` prefixes the code itself.
                let code = spec.constraint.code.as_str();
                let prefix = format!("{code}: ");
                let full = spec.constraint.teaching_error.as_str();
                let message = full.strip_prefix(prefix.as_str()).unwrap_or(full);
                failure(&CodingError::new(code, message))
            }
            None => (self.body)(context.clone(), input.clone()).await,
        };
        outcome.warnings.extend(
            applied
                .into_iter()
                .map(|alias| format!("argument alias applied: {alias}")),
        );
        let model_data = self.model_value(&context, &input, &mut outcome).await;
        Ok(ToolResult {
            ok: outcome.ok,
            data: Some(
                outcome
                    .details
                    .clone()
                    .unwrap_or(Value::String(outcome.text.clone())),
            ),
            model_data: Some(model_data),
            sources: vec![],
            warnings: outcome.warnings,
            truncated: outcome.truncated,
            limits: context.limits.clone(),
            summary: outcome.summary,
            status: None,

            model_content: None,
        })
    }
}

/// Set `complete: false` on a `read_file` result's details (and on each file
/// of a multi-path read).
fn mark_incomplete(details: Option<&mut Value>) {
    let Some(map) = details.and_then(Value::as_object_mut) else {
        return;
    };
    map.insert("complete".into(), false.into());
    if let Some(files) = map.get_mut("files").and_then(Value::as_array_mut) {
        for file in files.iter_mut().filter_map(Value::as_object_mut) {
            file.insert("complete".into(), false.into());
        }
    }
}

/// The complete log of a `run_command` / `run_tests` call, read from the
/// scratch file the tool kept (at most 64 MiB), followed by the call's own
/// status footer. `None` when the tool kept no log or it cannot be read.
async fn full_log(tool: &str, outcome: &Outcome) -> Option<String> {
    if !matches!(tool, "run_command" | "run_tests") {
        return None;
    }
    let path = outcome.details.as_ref()?.get("fullLog")?.as_str()?;
    let bytes = tokio::fs::read(path).await.ok()?;
    let mut log = String::from_utf8_lossy(&bytes)
        .trim_end_matches('\n')
        .to_owned();
    if let Some(footer) = outcome
        .text
        .lines()
        .last()
        .filter(|line| line.starts_with('[') && line.ends_with(']'))
    {
        log.push('\n');
        log.push_str(footer);
    }
    Some(log)
}

/// Wraps a tool body so user errors become `ok:false` results and never
/// throw. Bodies return `Result<Outcome, CodingError>`; the error branch is
/// shaped exactly like the TypeScript `failure()`.
pub fn define_tool<F, Fut>(spec: ToolSpec, run: F) -> Arc<dyn Tool>
where
    F: Fn(ToolContext, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Outcome, CodingError>> + Send + 'static,
{
    build_tool(spec, None, None, run)
}

/// Defines a tool with a pure, tool-owned argument preparation step. The
/// preparer may only use already-visible context and must not perform I/O or
/// other effects; effects belong in `run` after authorization.
/// `prepared_schema` describes what the preparer returns, which the model
/// never sees.
pub fn define_tool_with_preparer<P, PFut, F, Fut>(
    spec: ToolSpec,
    prepared_schema: Value,
    prepare: P,
    run: F,
) -> Arc<dyn Tool>
where
    P: Fn(ToolContext, Value) -> PFut + Send + Sync + 'static,
    PFut: Future<Output = Result<Value, CodingError>> + Send + 'static,
    F: Fn(ToolContext, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Outcome, CodingError>> + Send + 'static,
{
    let preparer: BoxPreparer = Arc::new(move |context, input| Box::pin(prepare(context, input)));
    build_tool(spec, None, Some((preparer, prepared_schema)), run)
}

/// As `define_tool`, but the tool declares the real environment its effect
/// happens in (workspace root, sandbox/network policy, runner selection).
/// The durable execution fingerprint binds to it, so a completed result is
/// replayed only under an identical environment and an environment change
/// is evidence, not a silent miss.
pub fn define_tool_with_effect_context<F, Fut>(
    spec: ToolSpec,
    effect_context: Value,
    run: F,
) -> Arc<dyn Tool>
where
    F: Fn(ToolContext, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Outcome, CodingError>> + Send + 'static,
{
    build_tool(spec, Some(effect_context), None, run)
}

fn build_tool<F, Fut>(
    spec: ToolSpec,
    effect_context: Option<Value>,
    preparer: Option<(BoxPreparer, Value)>,
    run: F,
) -> Arc<dyn Tool>
where
    F: Fn(ToolContext, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Outcome, CodingError>> + Send + 'static,
{
    let definition = ToolDefinition {
        name: spec.name.to_owned(),
        version: "1".to_owned(),
        effect: spec.effect.as_str().to_owned(),
        capability: spec.capability.to_owned(),
        description: spec.description,
        input_schema: spec.input_schema,
        output_schema: None,
        timeout_ms: Some(spec.timeout_ms),
        examples: spec.examples,
    };
    let aliases: Vec<(String, String)> = spec
        .aliases
        .iter()
        .map(|(alias, canonical)| ((*alias).to_owned(), (*canonical).to_owned()))
        .collect();
    let mut alias_table = AliasTable::standard();
    for (alias, canonical) in &aliases {
        alias_table.add_for_tool(spec.name, alias, canonical);
    }
    let body: BoxBody = Arc::new(move |context: ToolContext, input: Value| {
        let pending = run(context, input);
        Box::pin(async move {
            match pending.await {
                Ok(outcome) => outcome,
                Err(error) => failure(&error),
            }
        })
    });
    let (preparer, prepared_schema) = match preparer {
        Some((preparer, schema)) => (Some(preparer), Some(schema)),
        None => (None, None),
    };
    Arc::new(WrappedTool {
        definition,
        body,
        preparer,
        prepared_schema,
        effect_context,
        constraints: spec.constraints,
        aliases,
        alias_table,
    })
}
