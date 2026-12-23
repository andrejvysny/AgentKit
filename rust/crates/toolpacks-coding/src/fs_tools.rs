//! The file tools: `read_file`, `list_dir`, `write_file`, `edit_file`.
//! Port of `packages/toolpacks-coding/src/fs-tools.ts`.
//!
//! Every user-visible failure mirrors the TS `code: message` text exactly.
//! Mutations take a file lease from `env.coordinator` (waiting at most
//! `env.coordination_wait_ms`), re-resolve their path under the lease, and
//! verify the bytes one last time before the atomic rename.

use std::path::{Component, Path};
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};

use agentkit_core::{Tool, ToolContext, prepare_text_final_newline};

use crate::apply_patch::{FileOp, Hunk, apply_hunks, parse_hunks, parse_patch};
use crate::args::{as_record, opt_bool, opt_int, opt_root_dir, opt_string, req_string};
use crate::context::{
    ConstraintSpec, Outcome, PackEnv, SourceSnapshot, ToolEffect, ToolSpec, define_tool,
    define_tool_with_preparer,
};
use crate::coordination::{AcquireFileInput, LeaseHolder};
use crate::diff::unified_diff;
use crate::edit_engine::{
    AppliedEdits, Edit, apply_edits, apply_insert, apply_replace_all, normalize_to_lf, split_bom,
};
use crate::errors::{CodingError, file_changed_error, file_not_read_error};
use crate::fs_util::{
    atomic_write_in_root, create_if_absent_in_root, decode_utf8, looks_binary, read_regular_file,
    read_regular_file_in_root, sha256,
};
use crate::paths::{
    ConfineOptions, ConfinedPath, PathAccess, confine, is_sensitive_segment, resolve_inside_roots,
};
use crate::search::load_ignore_matcher;
use crate::truncate::{TruncatedBy, TruncationLimits, format_size, split_lines, truncate_head};
use crate::version_ledger as ledger;

const NATIVE_HINT: &str = "Prefer the native tools (read_file, list_dir, find_files, code_search, repo_map) over shell commands for exploring code.";

const MAX_READ_PATHS: usize = 8;

/// Upper bound the schema states for line counts; the body clamps to the
/// pack limits.
const MAX_COUNT_PARAM: i64 = 1_000_000_000;

/// JS `holderOf`: the label is `slice(0, 200)` over UTF-16 code units.
fn slice_utf16(value: &str, max_units: usize) -> String {
    let units: Vec<u16> = value.encode_utf16().take(max_units).collect();
    String::from_utf16_lossy(&units)
}

fn holder_of(ctx: &ToolContext, tool: &str, label: &str) -> LeaseHolder {
    LeaseHolder {
        chat_id: ctx.chat_id.clone(),
        run_id: ctx.run_id.clone(),
        // `ToolContext` carries no toolCallId; the record keeps it unset.
        tool_call_id: None,
        tool: tool.to_owned(),
        label: slice_utf16(label, 200),
    }
}

/// Stable identity of one mutating file operation: the same
/// `{owner_pid}:{token}` grammar as the command's `AGENTKIT_EXEC_ID` marker,
/// preferring the tool call's stable identity so every attempt of one logical
/// call names one effect (ADR 0020); a missing or whitespace-bearing id falls
/// back to a minted uuid. Lock-dir records carry it instead of degrading to
/// `pid-{pid}` for native writes.
fn file_execution_id(ctx: &ToolContext) -> String {
    let token = match ctx.tool_call_id.as_deref() {
        Some(id) if !id.is_empty() && !id.chars().any(char::is_whitespace) => id.to_owned(),
        _ => uuid::Uuid::new_v4().simple().to_string(),
    };
    format!("{}:{}", std::process::id(), token)
}

/// JS `ctx.signal?.throwIfAborted()` as shaped by `toCodingError`.
fn throw_if_aborted(ctx: &ToolContext) -> Result<(), CodingError> {
    if ctx.cancellation.is_cancelled() {
        return Err(CodingError::new("aborted", "the call was aborted"));
    }
    Ok(())
}

/// What `read_one` may point at instead of repeating itself: the reads the
/// host found still shown whole in this run's provider view (it derives them
/// from persisted results, so nothing a tool recorded itself counts).
struct ReadScope<'a> {
    chat_id: Option<&'a str>,
    live_reads: &'a [Value],
    force: bool,
}

impl<'a> ReadScope<'a> {
    fn new(ctx: &'a ToolContext, force: bool) -> Self {
        Self {
            chat_id: ctx.chat_id.as_deref(),
            live_reads: ctx
                .metadata
                .get(agentkit_core::LIVE_READS_METADATA_KEY)
                .and_then(Value::as_array)
                .map_or(&[], Vec::as_slice),
            force,
        }
    }

    /// The newest live read of exactly this range of this version of the file.
    fn live(&self, path: &str, offset: i64, limit: Option<i64>, sha: &str) -> Option<&'a Value> {
        if self.force {
            return None;
        }
        self.live_reads.iter().rev().find(|read| {
            read["path"].as_str() == Some(path)
                && read["offset"].as_i64() == Some(offset)
                && read["limit"].as_i64() == limit
                && read["sha256"].as_str() == Some(sha)
        })
    }
}

/// The tail of a message id: enough to tell two apart, short enough to read.
fn short_id(id: &str) -> String {
    let skip = id.chars().count().saturating_sub(8);
    id.chars().skip(skip).collect()
}

struct FileRead {
    text: String,
    summary: String,
    truncated: bool,
    sha256: String,
    total_lines: usize,
    invalid_utf8: bool,
    /// The file as the confined root resolves it; a live read is matched on it.
    canonical: String,
    /// Canonical workspace-relative identity used by source-line composition.
    relative_path: String,
    /// Lines the text shows.
    lines: usize,
    /// The text shows the whole requested range (not cut, not a stub).
    complete: bool,
    /// Strict UTF-8 bytes held only in the pack's private source cache; this
    /// is never returned in model metadata or the result envelope.
    source_text: Option<String>,
}

/// Workspace confinement, plus (for `read_file` only) an absolute path inside
/// the pack's scratch directory, where full command logs live, or inside a
/// read-only root. The scratch directory is only consulted, and so created,
/// for an absolute path that left the workspace.
async fn confine_read(env: &PackEnv, root: &str, path: &str) -> Result<ConfinedPath, CodingError> {
    let options = ConfineOptions {
        access: PathAccess::Read,
        allow_sensitive: env.allow_sensitive,
    };
    match confine(root, path, options).await {
        Err(error) if error.code == "path_outside_root" && path.starts_with('/') => {
            let Ok(scratch) = env.scratch().await else {
                return Err(error);
            };
            let mut roots = vec![scratch];
            roots.extend(env.read_only_roots.iter().cloned());
            match resolve_inside_roots(&roots, path, env.allow_sensitive, false).await {
                Ok(target) => Ok(target),
                Err(refusal) if refusal.code == "path_sensitive" => Err(refusal),
                Err(_) => Err(error),
            }
        }
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
async fn read_one(
    env: &PackEnv,
    root: &str,
    path: &str,
    offset: i64,
    limit: Option<i64>,
    max_bytes: usize,
    scope: &ReadScope<'_>,
) -> Result<FileRead, CodingError> {
    let chat_id = scope.chat_id;
    let target = confine_read(env, root, path).await?;
    let buffer = read_regular_file_in_root(
        Some(&target.root),
        &target.path,
        path,
        env.limits.read_max_file_bytes,
    )
    .await?;
    if looks_binary(&buffer) {
        return Err(CodingError::new(
            "binary_file",
            format!(
                "{path} looks binary ({}); not shown",
                format_size(buffer.len())
            ),
        ));
    }
    let digest = sha256(&buffer);
    let strict = decode_utf8(&buffer);
    let invalid_utf8 = strict.is_none();
    let content = strict.unwrap_or_else(|| String::from_utf8_lossy(&buffer).into_owned());
    let source_text = (!invalid_utf8).then(|| content.clone());
    let lines = split_lines(&content);
    if lines.is_empty() {
        ledger::record_read(chat_id, &target.path, &digest, true);
        return Ok(FileRead {
            text: "(empty file)".to_owned(),
            summary: format!("read {path} (empty)"),
            truncated: false,
            sha256: digest,
            total_lines: lines.len(),
            invalid_utf8,
            canonical: target.path,
            relative_path: target.relative_path,
            lines: 0,
            complete: false,
            source_text: None,
        });
    }
    if offset > lines.len() as i64 {
        return Err(CodingError::new(
            "offset_out_of_range",
            format!(
                "offset {offset} is beyond the end of {path} ({} lines)",
                lines.len()
            ),
        ));
    }
    if let Some(live) = scope.live(&target.path, offset, limit, &digest) {
        let shown = live["lines"].as_u64().unwrap_or(0) as usize;
        // The model holds this text already; the write ledger still learns
        // the read, since it does not outlive the process as the history does.
        ledger::record_read(
            chat_id,
            &target.path,
            &digest,
            offset == 1 && shown == lines.len(),
        );
        return Ok(FileRead {
            text: format!(
                "[unchanged since call {} (turn {}) · {shown} lines · sha256 {}…]",
                short_id(live["messageId"].as_str().unwrap_or_default()),
                live["turn"].as_u64().unwrap_or(0),
                &digest[..4]
            ),
            summary: format!("read {path} (unchanged)"),
            truncated: false,
            sha256: digest,
            total_lines: lines.len(),
            invalid_utf8,
            canonical: target.path,
            relative_path: target.relative_path,
            lines: shown,
            complete: false,
            source_text: None,
        });
    }
    let wanted = std::cmp::min(
        limit.unwrap_or(env.limits.read_max_lines as i64),
        env.limits.read_max_lines as i64,
    ) as usize;
    let start = (offset - 1) as usize;
    let slice = &lines[start..std::cmp::min(start + wanted, lines.len())];
    let numbered = slice
        .iter()
        .enumerate()
        .map(|(i, line)| {
            format!(
                "{}\t{}",
                offset + i as i64,
                line.strip_suffix('\r').unwrap_or(line)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let cut = truncate_head(
        &numbered,
        TruncationLimits {
            max_lines: slice.len(),
            max_bytes,
        },
    );
    if cut.first_line_exceeds_limit {
        return Err(CodingError::new(
            "line_too_long",
            format!(
                "line {offset} of {path} exceeds {}; it cannot be shown",
                format_size(max_bytes)
            ),
        ));
    }
    let last = offset + cut.output_lines as i64 - 1;
    let more = last < lines.len() as i64;
    // Only a read that shows the whole file may later authorise an overwrite.
    let whole = offset == 1 && !more && !cut.truncated;
    ledger::record_read(chat_id, &target.path, &digest, whole);
    let notice = if more {
        format!(
            "\n[Showing lines {offset}-{last} of {}{}. Use offset={} to continue.]",
            lines.len(),
            if cut.truncated_by == Some(TruncatedBy::Bytes) {
                format!(" ({} limit)", format_size(max_bytes))
            } else {
                String::new()
            },
            last + 1
        )
    } else {
        String::new()
    };
    let truncated = cut.truncated || (limit.is_none() && more);
    Ok(FileRead {
        text: format!("{}{}", cut.content, notice),
        summary: format!("read {path} lines {offset}-{last} of {}", lines.len()),
        truncated,
        sha256: digest,
        total_lines: lines.len(),
        invalid_utf8,
        canonical: target.path,
        relative_path: target.relative_path,
        lines: cut.output_lines,
        complete: !truncated,
        source_text: (!truncated).then_some(source_text).flatten(),
    })
}

/// `file_path` is the schema's only way to name the file; `paths` stays
/// parseable for direct callers of the old several-files form (not offered
/// in the schema: several files are several calls).
fn read_paths(input: &Map<String, Value>) -> Result<Vec<String>, CodingError> {
    let single = input.get("file_path");
    let many = input.get("paths");
    if single.is_none() == many.is_none() {
        return Err(CodingError::new(
            "invalid_arguments",
            "pass \"file_path\" with the one file to read; read several files with several calls",
        ));
    }
    let Some(many) = many else {
        return Ok(vec![req_string(input, "file_path", 4096)?]);
    };
    let invalid = CodingError::new(
        "invalid_arguments",
        format!("\"paths\" must be 1..{MAX_READ_PATHS} non-empty strings"),
    );
    let Value::Array(items) = many else {
        return Err(invalid);
    };
    if items.is_empty() || items.len() > MAX_READ_PATHS {
        return Err(invalid);
    }
    let mut paths: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(value) = item else {
            return Err(invalid);
        };
        if value.is_empty() || value.encode_utf16().count() > 4096 {
            return Err(invalid);
        }
        paths.push(value.clone());
    }
    let mut unique = paths.clone();
    unique.sort();
    unique.dedup();
    if unique.len() != paths.len() {
        return Err(CodingError::new(
            "invalid_arguments",
            "\"paths\" must be unique",
        ));
    }
    Ok(paths)
}

const INVALID_UTF8_WARNING: &str = "not valid UTF-8; shown with replacement characters";

pub fn read_file_tool(env: &Arc<PackEnv>) -> Arc<dyn Tool> {
    let description = format!(
        "Read one text file in the workspace and return its lines numbered \"<n>\\t<line>\". \
         Use it before edit_file or write_file; to locate code first use code_search or \
         find_files. Returns at most {} lines or {} per call and ends with a continuation \
         notice (offset=N) when more remains; offset is 1-based. A file unchanged since an \
         earlier read in this chat whose result is still in context returns the one-line stub \
         \"[unchanged since call <id> ...]\" instead of its text; pass force=true to get the \
         text. Read several files with several calls. {NATIVE_HINT}",
        env.limits.read_max_lines,
        format_size(env.limits.read_max_bytes),
    );
    let env = Arc::clone(env);
    define_tool(
        ToolSpec {
            name: "read_file",
            effect: ToolEffect::Read,
            capability: "fs.read",
            description,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "File to read, relative to the workspace root.",
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_COUNT_PARAM,
                        "description": "1-based first line to read. Default 1.",
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_COUNT_PARAM,
                        "description": "Maximum number of lines to return.",
                    },
                    "force": {
                        "type": "boolean",
                        "description": "Return the text even when the file is unchanged since an earlier read still in context. Default false.",
                    },
                },
                "required": ["file_path"],
                "additionalProperties": false,
            }),
            timeout_ms: env.limits.tool_timeout_ms,
            examples: vec![
                json!({ "file_path": "src/main.rs" }),
                json!({ "file_path": "src/main.rs", "offset": 120, "limit": 80 }),
            ],
            constraints: vec![],
            aliases: &[],
        },
        move |ctx: ToolContext, raw: Value| {
            let env = Arc::clone(&env);
            async move {
                let input = as_record(&raw)?;
                let paths = read_paths(input)?;
                let offset = opt_int(input, "offset", 1, MAX_COUNT_PARAM)?.unwrap_or(1);
                let limit = opt_int(input, "limit", 1, MAX_COUNT_PARAM)?;
                let force = opt_bool(input, "force")?.unwrap_or(false);
                let scope = ReadScope::new(&ctx, force);
                let root = env.root().await?;
                if input.get("file_path").is_some() {
                    throw_if_aborted(&ctx)?;
                    let one = read_one(
                        &env,
                        &root,
                        &paths[0],
                        offset,
                        limit,
                        env.limits.read_max_bytes,
                        &scope,
                    )
                    .await?;
                    if one.complete
                        && cacheable_source_path(&root, &one.relative_path, &one.canonical)
                        && let Some(text) = one.source_text.clone()
                    {
                        env.cache_source_snapshot(
                            ctx.chat_id.as_deref(),
                            SourceSnapshot {
                                requested_path: one.relative_path.clone(),
                                canonical_path: one.canonical.clone(),
                                sha256: one.sha256.clone(),
                                text,
                            },
                        )
                        .await;
                    }
                    let mut details = json!({
                        "path": paths[0],
                        "sha256": one.sha256,
                        "totalLines": one.total_lines,
                        "canonicalPath": one.canonical,
                        "offset": offset,
                        "limit": limit,
                        "lines": one.lines,
                        "complete": one.complete,
                    });
                    if one.invalid_utf8 {
                        details["encoding"] = json!("invalid-utf8");
                    }
                    return Ok(Outcome {
                        ok: true,
                        text: one.text,
                        summary: Some(one.summary),
                        truncated: one.truncated,
                        warnings: if one.invalid_utf8 {
                            vec![INVALID_UTF8_WARNING.to_owned()]
                        } else {
                            vec![]
                        },
                        details: Some(details),
                    });
                }
                let share = env.limits.read_max_bytes / paths.len();
                let mut blocks: Vec<String> = Vec::new();
                let mut files: Vec<Value> = Vec::new();
                let mut warnings: Vec<String> = Vec::new();
                let mut failed = 0usize;
                let mut truncated = false;
                for path in &paths {
                    throw_if_aborted(&ctx)?;
                    match read_one(&env, &root, path, offset, limit, share, &scope).await {
                        Ok(one) => {
                            blocks.push(format!("==> {path} <==\n{}", one.text));
                            truncated = truncated || one.truncated;
                            if one.invalid_utf8 {
                                warnings.push(format!("{path}: {INVALID_UTF8_WARNING}"));
                            }
                            let mut file = json!({
                                "path": path,
                                "sha256": one.sha256,
                                "totalLines": one.total_lines,
                                "canonicalPath": one.canonical,
                                "offset": offset,
                                "limit": limit,
                                "lines": one.lines,
                                "complete": one.complete,
                            });
                            if one.invalid_utf8 {
                                file["encoding"] = json!("invalid-utf8");
                            }
                            files.push(file);
                        }
                        Err(error) => {
                            failed += 1;
                            blocks
                                .push(format!("==> {path} <==\n{}: {}", error.code, error.message));
                            files.push(json!({ "path": path, "error": error.code }));
                        }
                    }
                }
                Ok(Outcome {
                    ok: failed < paths.len(),
                    text: blocks.join("\n\n"),
                    summary: Some(format!(
                        "read {} of {} files",
                        paths.len() - failed,
                        paths.len()
                    )),
                    truncated,
                    warnings,
                    details: Some(json!({ "files": files })),
                })
            }
        },
    )
}

pub fn list_dir_tool(env: &Arc<PackEnv>) -> Arc<dyn Tool> {
    let description = format!(
        "List the entries of one directory in the workspace; directories end with /, symlinks \
         with @. Use it to see what a folder holds, find_files to search by name and repo_map \
         for an overview of the whole project. Shows at most {} entries; credential files and \
         entries matched by .gitignore are hidden unless include_ignored is true. \
         {NATIVE_HINT}",
        env.limits.list_max_entries,
    );
    let env = Arc::clone(env);
    define_tool(
        ToolSpec {
            name: "list_dir",
            effect: ToolEffect::Read,
            capability: "fs.read",
            description,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory, relative to the workspace root. Default: the root.",
                    },
                    "include_ignored": {
                        "type": "boolean",
                        "description": "Also list entries matched by .gitignore, .ignore and .git/info/exclude.",
                    },
                },
                "required": [],
                "additionalProperties": false,
            }),
            timeout_ms: env.limits.tool_timeout_ms,
            examples: vec![json!({}), json!({ "path": "src", "include_ignored": true })],
            constraints: vec![],
            aliases: &[("includeIgnored", "include_ignored")],
        },
        move |ctx: ToolContext, raw: Value| {
            let env = Arc::clone(&env);
            async move {
                let input = as_record(&raw)?;
                let path = opt_root_dir(input, "path", 4096)?.unwrap_or_else(|| ".".to_owned());
                let include_ignored = opt_bool(input, "include_ignored")?.unwrap_or(false);
                throw_if_aborted(&ctx)?;
                let root = env.root().await?;
                let options = ConfineOptions {
                    access: PathAccess::Read,
                    allow_sensitive: env.allow_sensitive,
                };
                let target = match confine(&root, &path, options).await {
                    Err(error)
                        if error.code == "path_outside_root"
                            && path.starts_with('/')
                            && !env.read_only_roots.is_empty() =>
                    {
                        match resolve_inside_roots(
                            &env.read_only_roots,
                            &path,
                            env.allow_sensitive,
                            true,
                        )
                        .await
                        {
                            Ok(target) => target,
                            Err(refusal) if refusal.code == "path_sensitive" => {
                                return Err(refusal);
                            }
                            Err(_) => return Err(error),
                        }
                    }
                    other => other?,
                };
                let info = tokio::fs::metadata(&target.path).await.ok();
                let Some(info) = info else {
                    return Err(CodingError::new(
                        "not_found",
                        format!("{path} does not exist"),
                    ));
                };
                if !info.is_dir() {
                    return Err(CodingError::new(
                        "not_a_directory",
                        format!("{path} is not a directory"),
                    ));
                }
                let mut all: Vec<(String, bool, bool)> = Vec::new();
                let collect_cap = env
                    .limits
                    .list_max_entries
                    .saturating_add(LIST_COLLECT_SLACK);
                let mut capped = false;
                let mut handle = tokio::fs::read_dir(&target.path)
                    .await
                    .map_err(|error| CodingError::new("io_error", error.to_string()))?;
                while let Some(entry) = handle
                    .next_entry()
                    .await
                    .map_err(|error| CodingError::new("io_error", error.to_string()))?
                {
                    // Sensitive/ignored entries do not count against the cap,
                    // hence the slack; past it the directory is cut in
                    // readdir order instead of buffering it whole.
                    if all.len() >= collect_cap {
                        capped = true;
                        break;
                    }
                    let file_type = entry
                        .file_type()
                        .await
                        .map_err(|error| CodingError::new("io_error", error.to_string()))?;
                    all.push((
                        entry.file_name().to_string_lossy().into_owned(),
                        file_type.is_dir(),
                        file_type.is_symlink(),
                    ));
                }
                throw_if_aborted(&ctx)?;
                let matcher = if include_ignored {
                    None
                } else {
                    Some(load_ignore_matcher(&target.path, &target.root, &env.limits).await)
                };
                let permitted: Vec<&(String, bool, bool)> = all
                    .iter()
                    .filter(|(name, _, _)| env.allow_sensitive || !is_sensitive_segment(name))
                    .collect();
                let mut visible: Vec<&(String, bool, bool)> = permitted
                    .iter()
                    .copied()
                    .filter(|(name, is_dir, _)| {
                        !matcher
                            .as_ref()
                            .is_some_and(|m| m.is_ignored(name, *is_dir))
                    })
                    .collect();
                // JS `<` compares UTF-16 code units, not UTF-8 bytes; the
                // port mirrors UTF-16 semantics everywhere else, so the
                // listing (and the cap boundary) must order the same.
                visible.sort_by(|left, right| left.0.encode_utf16().cmp(right.0.encode_utf16()));
                let hidden = all.len() - permitted.len();
                let ignored = permitted.len() - visible.len();
                let shown = &visible[..std::cmp::min(visible.len(), env.limits.list_max_entries)];
                let mut lines: Vec<String> = shown
                    .iter()
                    .map(|(name, is_dir, is_link)| {
                        if *is_dir {
                            format!("{name}/")
                        } else if *is_link {
                            format!("{name}@")
                        } else {
                            name.clone()
                        }
                    })
                    .collect();
                if visible.len() > shown.len() {
                    lines.push(format!(
                        "[{} more entries not shown]",
                        visible.len() - shown.len()
                    ));
                }
                if capped {
                    lines.push(format!(
                        "[directory has more entries; only the first {collect_cap} were read]"
                    ));
                }
                if hidden > 0 {
                    lines.push(format!("[{hidden} sensitive entries hidden]"));
                }
                if ignored > 0 {
                    lines.push(format!("[{ignored} ignored entries hidden]"));
                }
                let text = if lines.is_empty() {
                    "(empty directory)".to_owned()
                } else {
                    lines.join("\n")
                };
                Ok(Outcome {
                    ok: true,
                    text,
                    summary: Some(format!(
                        "listed {} ({} entries)",
                        if target.relative_path.is_empty() {
                            "."
                        } else {
                            &target.relative_path
                        },
                        shown.len()
                    )),
                    truncated: capped || visible.len() > shown.len(),
                    warnings: vec![],
                    details: None,
                })
            }
        },
    )
}

/// Not offered in the schema (lint L7: the model supplies no revision or
/// hash); still accepted for one release, so a host that holds a hash can
/// pin the version. Absent, the session read ledger supplies the hash
/// (T1.5): `file_changed` after an outside edit, `file_not_read` when the
/// session never read the file.
fn parse_expected_sha(input: &Map<String, Value>) -> Result<Option<String>, CodingError> {
    let value = opt_string(input, "expectedSha256", 64)?;
    let Some(value) = value else {
        return Ok(None);
    };
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CodingError::new(
            "invalid_arguments",
            "\"expectedSha256\" must be 64 hex characters",
        ));
    }
    Ok(Some(value.to_lowercase()))
}

/// sha256 of the regular file at `path`, or None when it does not exist.
async fn read_existing(
    path: &str,
    label: &str,
    max_bytes: u64,
) -> Result<Option<String>, CodingError> {
    match read_regular_file(path, label, max_bytes).await {
        Ok(buffer) => Ok(Some(sha256(&buffer))),
        Err(error) if error.code == "not_found" => Ok(None),
        Err(error) => Err(error),
    }
}

/// Last check before a rename: the file must still be the one we validated.
async fn assert_unchanged(
    path: &str,
    label: &str,
    digest: &str,
    max_bytes: u64,
    relative_path: &str,
) -> Result<(), CodingError> {
    let now = match read_existing(path, label, max_bytes).await {
        Ok(now) => now,
        Err(error) if error.code == "file_changed" => {
            return Err(file_changed_error(relative_path));
        }
        Err(error) => return Err(error),
    };
    if now.as_deref() != Some(digest) {
        return Err(file_changed_error(relative_path));
    }
    Ok(())
}

fn cacheable_source_path(root: &str, requested: &str, canonical: &str) -> bool {
    let path = Path::new(requested);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        && Path::new(root).join(path).to_string_lossy() == canonical
}

fn validate_source_ranges(content: &str, value: &Value) -> Result<(), CodingError> {
    let ranges = value
        .as_array()
        .filter(|ranges| !ranges.is_empty() && ranges.len() <= 64)
        .ok_or_else(|| CodingError::new("invalid_arguments", "source_ranges is invalid"))?;
    let mut previous_end = 0usize;
    let mut sources = std::collections::HashSet::new();
    for range in ranges {
        let path = range["source_path"]
            .as_str()
            .filter(|path| {
                let path = Path::new(path);
                !path.is_absolute()
                    && path
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
            })
            .ok_or_else(|| CodingError::new("invalid_arguments", "source_path is invalid"))?;
        let sha = range["sha256"]
            .as_str()
            .filter(|sha| sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| CodingError::new("invalid_arguments", "source hash is invalid"))?;
        let start = range["start_line"]
            .as_u64()
            .filter(|line| *line > 0)
            .ok_or_else(|| CodingError::new("invalid_arguments", "start_line is invalid"))?;
        let _end = range["end_line"]
            .as_u64()
            .filter(|line| *line >= start && line.saturating_sub(start) < 1000)
            .ok_or_else(|| CodingError::new("invalid_arguments", "end_line is invalid"))?;
        let byte_start = range["content_start_byte"]
            .as_u64()
            .ok_or_else(|| CodingError::new("invalid_arguments", "content_start_byte is invalid"))?
            as usize;
        let byte_end = range["content_end_byte"]
            .as_u64()
            .filter(|end| *end >= byte_start as u64)
            .ok_or_else(|| CodingError::new("invalid_arguments", "content_end_byte is invalid"))?
            as usize;
        if byte_start < previous_end
            || byte_end > content.len()
            || content.get(byte_start..byte_end).is_none()
        {
            return Err(CodingError::new(
                "invalid_arguments",
                "source range offsets are invalid",
            ));
        }
        previous_end = byte_end;
        sources.insert((path.to_owned(), sha.to_owned()));
        if sources.len() > 8 {
            return Err(CodingError::new(
                "invalid_arguments",
                "source_ranges has too many files",
            ));
        }
    }
    Ok(())
}

async fn prepare_write_arguments(
    env: Arc<PackEnv>,
    context: ToolContext,
    mut input: Value,
) -> Result<Value, CodingError> {
    let object = input.as_object_mut().ok_or_else(|| {
        CodingError::new(
            "invalid_arguments",
            "write_file arguments must be an object",
        )
    })?;
    if object.contains_key("final_newline")
        && (object.contains_key("segments") || object.contains_key("source_ranges"))
    {
        return Err(CodingError::new(
            "invalid_arguments",
            "final_newline is only for literal content; include the desired ending in the exact segments",
        ));
    }
    match (object.get("content"), object.get("segments")) {
        // The plain form, or the canonical form this preparer produced
        // before (a replay prepares again).
        (Some(Value::String(_)), None) => {
            prepare_text_final_newline(object)
                .map_err(|error| CodingError::new("invalid_arguments", error.message))?;
            if let Some(ranges) = object.get("source_ranges") {
                validate_source_ranges(object["content"].as_str().unwrap_or_default(), ranges)?;
            }
            return Ok(input);
        }
        (None, Some(Value::Array(_))) => {}
        (Some(_), Some(_)) | (None, None) => {
            return Err(CodingError::new(
                "invalid_arguments",
                "send exactly one of content and segments: content for plain text, or segments to copy line ranges from files you read",
            ));
        }
        _ => {
            return Err(CodingError::new(
                "invalid_arguments",
                "content must be a string and segments a list of pieces",
            ));
        }
    }
    let parts = object
        .remove("segments")
        .and_then(|value| value.as_array().cloned())
        .ok_or_else(|| CodingError::new("invalid_arguments", "segments are invalid"))?;
    if parts.is_empty() || parts.len() > WRITE_SEGMENTS_MAX {
        return Err(CodingError::new(
            "invalid_arguments",
            format!("segments must hold 1 to {WRITE_SEGMENTS_MAX} pieces"),
        ));
    }
    if object.contains_key("source_ranges") {
        return Err(CodingError::new(
            "invalid_arguments",
            "source_ranges is host-normalized provenance; omit it when sending segments",
        ));
    }
    let mut assembled = String::new();
    let mut source_ranges = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let segment = part.as_object().ok_or_else(|| {
            CodingError::new(
                "invalid_arguments",
                format!("segment {} must be an object", index + 1),
            )
        })?;
        if segment.len() == 1
            && let Some(text) = segment.get("text").and_then(Value::as_str)
        {
            assembled.push_str(text);
            if assembled.len() > env.limits.write_max_bytes {
                return Err(CodingError::new(
                    "content_too_large",
                    format!(
                        "content exceeds {}",
                        format_size(env.limits.write_max_bytes)
                    ),
                ));
            }
            continue;
        }
        let path = segment
            .get("source_path")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                CodingError::new(
                    "invalid_arguments",
                    format!("segment {} needs text or source_path", index + 1),
                )
            })?;
        let start = segment
            .get("start_line")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                CodingError::new("invalid_arguments", "start_line must be a positive integer")
            })? as usize;
        let end = segment
            .get("end_line")
            .and_then(Value::as_u64)
            .filter(|value| *value >= start as u64)
            .ok_or_else(|| {
                CodingError::new("invalid_arguments", "end_line must be at least start_line")
            })? as usize;
        if segment.len() != 3 || (end - start) as u64 >= SOURCE_SEGMENT_LINES_MAX {
            return Err(CodingError::new(
                "invalid_arguments",
                "source segments require only source_path, start_line and end_line, with at most 1000 lines",
            ));
        }
        let snapshot = env.visible_source_snapshot(&context, path).await?;
        let lines = snapshot.text.split_inclusive('\n').collect::<Vec<_>>();
        if start > lines.len() || end > lines.len() {
            return Err(CodingError::new(
                "invalid_arguments",
                format!("source range {start}-{end} is outside the visible file"),
            ));
        }
        let content_start_byte = assembled.len();
        assembled.push_str(&lines[start - 1..end].concat());
        if source_ranges.len() >= WRITE_SEGMENTS_MAX {
            return Err(CodingError::new(
                "invalid_arguments",
                "too many source ranges",
            ));
        }
        let distinct_sources = source_ranges
            .iter()
            .map(|proof: &Value| (proof["source_path"].clone(), proof["sha256"].clone()))
            .collect::<std::collections::HashSet<_>>();
        if distinct_sources.len() >= 8
            && !distinct_sources.contains(&(
                Value::String(snapshot.requested_path.clone()),
                Value::String(snapshot.sha256.clone()),
            ))
        {
            return Err(CodingError::new(
                "invalid_arguments",
                "source composition may reference at most 8 distinct files",
            ));
        }
        source_ranges.push(json!({
            "source_path": snapshot.requested_path,
            "sha256": snapshot.sha256,
            "start_line": start,
            "end_line": end,
            "content_start_byte": content_start_byte,
            "content_end_byte": assembled.len(),
        }));
        if assembled.len() > env.limits.write_max_bytes {
            return Err(CodingError::new(
                "content_too_large",
                format!(
                    "content exceeds {}",
                    format_size(env.limits.write_max_bytes)
                ),
            ));
        }
    }
    object.insert("content".into(), Value::String(assembled));
    if source_ranges.is_empty() {
        object.remove("source_ranges");
    } else {
        object.insert("source_ranges".into(), Value::Array(source_ranges));
    }
    Ok(input)
}

async fn verify_prepared_sources(
    env: &PackEnv,
    context: &ToolContext,
    root: &str,
    input: &Map<String, Value>,
    content: &[u8],
) -> Result<(), CodingError> {
    let Some(sources) = input.get("source_ranges").and_then(Value::as_array) else {
        return Ok(());
    };
    if sources.is_empty() || sources.len() > 64 {
        return Err(CodingError::new(
            "invalid_arguments",
            "source_ranges is invalid",
        ));
    }
    let reads = context
        .metadata
        .get(agentkit_core::LIVE_READS_METADATA_KEY)
        .and_then(Value::as_array)
        .ok_or_else(|| file_not_read_error("source range", false))?;
    let mut last_end = 0usize;
    let mut distinct = std::collections::HashSet::new();
    for source in sources {
        let path = source["source_path"]
            .as_str()
            .ok_or_else(|| CodingError::new("invalid_arguments", "source_path is invalid"))?;
        let expected_sha = source["sha256"]
            .as_str()
            .ok_or_else(|| CodingError::new("invalid_arguments", "source hash is invalid"))?;
        let start = source["start_line"]
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or_else(|| CodingError::new("invalid_arguments", "start_line is invalid"))?
            as usize;
        let end = source["end_line"]
            .as_u64()
            .filter(|value| *value >= start as u64)
            .ok_or_else(|| CodingError::new("invalid_arguments", "end_line is invalid"))?
            as usize;
        if end.saturating_sub(start) >= 1000 {
            return Err(CodingError::new(
                "invalid_arguments",
                "source ranges are limited to 1000 lines",
            ));
        }
        let byte_start = source["content_start_byte"]
            .as_u64()
            .ok_or_else(|| CodingError::new("invalid_arguments", "content_start_byte is invalid"))?
            as usize;
        let byte_end = source["content_end_byte"]
            .as_u64()
            .filter(|value| *value >= byte_start as u64)
            .ok_or_else(|| CodingError::new("invalid_arguments", "content_end_byte is invalid"))?
            as usize;
        if byte_start < last_end || byte_end > content.len() || byte_start > byte_end {
            return Err(CodingError::new(
                "invalid_arguments",
                "source range byte offsets are invalid",
            ));
        }
        last_end = byte_end;
        distinct.insert((path.to_owned(), expected_sha.to_owned()));
        if distinct.len() > 8 {
            return Err(CodingError::new(
                "invalid_arguments",
                "source_ranges has too many files",
            ));
        }
        let current = confine(
            root,
            path,
            ConfineOptions {
                access: PathAccess::Read,
                allow_sensitive: false,
            },
        )
        .await?;
        if !cacheable_source_path(root, path, &current.path) {
            return Err(file_changed_error(path));
        }
        if !reads.iter().any(|read| {
            read["path"].as_str() == Some(current.path.as_str())
                && read["sha256"].as_str() == Some(expected_sha)
                && read["offset"].as_i64() == Some(1)
        }) {
            return Err(file_not_read_error(path, false));
        }
        let bytes = read_regular_file_in_root(
            Some(root),
            &current.path,
            path,
            env.limits.read_max_file_bytes,
        )
        .await?;
        if sha256(&bytes) != expected_sha {
            return Err(file_changed_error(path));
        }
        let source_text = decode_utf8(&bytes).ok_or_else(|| file_changed_error(path))?;
        if !reads.iter().any(|read| {
            read["path"].as_str() == Some(current.path.as_str())
                && read["sha256"].as_str() == Some(expected_sha)
                && read["offset"].as_i64() == Some(1)
                && read["lines"].as_u64()
                    == Some(crate::truncate::split_lines(&source_text).len() as u64)
        }) {
            return Err(file_not_read_error(path, false));
        }
        let lines = source_text.split_inclusive('\n').collect::<Vec<_>>();
        if end > lines.len() {
            return Err(file_changed_error(path));
        }
        let expected = lines[start - 1..end].concat();
        let Some(actual) = content.get(byte_start..byte_end) else {
            return Err(CodingError::new(
                "invalid_arguments",
                "source range offsets split UTF-8 bytes",
            ));
        };
        if actual != expected.as_bytes() {
            return Err(file_changed_error(path));
        }
    }
    Ok(())
}

/// Highest line number a source segment may name.
const SOURCE_LINE_MAX: u64 = 10_000_000;
/// Most lines one source segment may copy.
const SOURCE_SEGMENT_LINES_MAX: u64 = 1000;
/// Most segments in one write, and most source ranges it records.
const WRITE_SEGMENTS_MAX: usize = 64;

/// One segment is literal text alone, or a whole source line range.
fn segment_is_well_formed(segment: &Value) -> bool {
    let Some(object) = segment.as_object() else {
        return false;
    };
    if object.len() == 1 && object.get("text").is_some_and(Value::is_string) {
        return true;
    }
    let line = |key: &str| object.get(key).and_then(Value::as_u64).filter(|v| *v > 0);
    object.len() == 3
        && object.get("source_path").is_some_and(Value::is_string)
        && match (line("start_line"), line("end_line")) {
            (Some(start), Some(end)) => end >= start && end - start < SOURCE_SEGMENT_LINES_MAX,
            _ => false,
        }
}

/// What the write preparer hands on: the assembled text and the host's
/// provenance for each copied range. The model never sees this schema.
fn prepared_write_schema(write_max_bytes: usize) -> Value {
    json!({
        "type": "object",
        "properties": {
            "file_path": { "type": "string" },
            "content": { "type": "string" },
            "source_ranges": {
                "type": "array",
                "maxItems": WRITE_SEGMENTS_MAX,
                "items": {
                    "type": "object",
                    "properties": {
                        "source_path": { "type": "string", "minLength": 1, "maxLength": 4096 },
                        "sha256": { "type": "string", "pattern": "^[0-9a-f]{64}$" },
                        "start_line": { "type": "integer", "minimum": 1, "maximum": SOURCE_LINE_MAX },
                        "end_line": { "type": "integer", "minimum": 1, "maximum": SOURCE_LINE_MAX },
                        "content_start_byte": { "type": "integer", "minimum": 0, "maximum": write_max_bytes },
                        "content_end_byte": { "type": "integer", "minimum": 0, "maximum": write_max_bytes }
                    },
                    "required": ["source_path", "sha256", "start_line", "end_line", "content_start_byte", "content_end_byte"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["file_path", "content"],
        "additionalProperties": false
    })
}

pub fn write_file_tool(env: &Arc<PackEnv>) -> Arc<dyn Tool> {
    let description = format!(
        "Use this to create a text file or replace the whole of an existing one inside the \
         workspace; parent directories are created, .git is refused, and the file is at most {}. \
         Overwriting requires that you read the file completely in this session first, and is \
         refused with file_changed if it changed since. To change part of a file use edit_file \
         instead. To build a file from exact lines of files you read completely, send segments \
         instead of content; the approval preview shows the assembled file. For literal \
         tool-call markup, set content_encoding to angle-escape-v1 and replace every &, <, and > \
         with &amp;, &lt;, and &gt; (& first); the host decodes it once. For literal content, \
         set final_newline to lf, crlf or none when the request specifies the ending. For segments, \
         include the exact ending in the segments. Returns the new sha256.",
        format_size(env.limits.write_max_bytes),
    );
    let env = Arc::clone(env);
    define_tool_with_preparer(
        ToolSpec {
            name: "write_file",
            effect: ToolEffect::Write,
            capability: "fs.write",
            description,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "File to write, relative to the workspace root.",
                    },
                    "content": {
                        "type": "string",
                        "description": "The whole new file. Send this or segments, not both.",
                    },
                    "segments": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": WRITE_SEGMENTS_MAX,
                        "description": "The new file as ordered pieces, in place of content: each piece is literal characters or a line range copied exactly from a file you read completely in this chat.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "text": {
                                    "type": "string",
                                    "description": "Literal text for this piece; a text piece has no other field.",
                                },
                                "source_path": {
                                    "type": "string",
                                    "minLength": 1,
                                    "maxLength": 4096,
                                    "description": "File to copy lines from, relative to the workspace root.",
                                },
                                "start_line": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "maximum": SOURCE_LINE_MAX,
                                    "description": "First line to copy, 1-based.",
                                },
                                "end_line": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "maximum": SOURCE_LINE_MAX,
                                    "description": "Last line to copy, inclusive; at most 1000 lines from start_line.",
                                },
                            },
                            "required": [],
                            "additionalProperties": false,
                        },
                    },
                    "content_encoding": {
                        "type": "string",
                        "enum": ["angle-escape-v1"],
                        "description": "Set angle-escape-v1 to send literal tool-call markup: encode every ampersand, less-than sign and greater-than sign in the written characters as &amp;, &lt; and &gt;, ampersands first. The host decodes once and refuses malformed or unknown entities. Omit it for ordinary files.",
                    },
                    "final_newline": {
                        "type": "string",
                        "enum": ["lf", "crlf", "none"],
                        "description": "Only with literal content. If requested, lf or crlf adds the specified ending when missing. A conflicting ending is refused. none requires no final newline. Omit to keep the literal bytes. With segments, put the exact ending in the segments.",
                    },
                },
                "required": ["file_path"],
                "additionalProperties": false,
            }),
            timeout_ms: env.limits.tool_timeout_ms,
            examples: vec![
                json!({
                    "file_path": "docs/notes.md",
                    "content": "# Notes\n\nFirst line.\n",
                }),
                json!({
                    "file_path": "src/client_v2.rs",
                    "segments": [
                        { "text": "// Copied from client.rs.\n" },
                        { "source_path": "src/client.rs", "start_line": 1, "end_line": 40 }
                    ],
                }),
            ],
            constraints: vec![
                ConstraintSpec {
                    constraint: agentkit_core::ToolConstraint {
                        code: "write_content_or_segments".to_owned(),
                        params: vec!["content".to_owned(), "segments".to_owned()],
                        rule: "exactly one of content and segments is given".to_owned(),
                        teaching_error: "write_content_or_segments: send exactly one of content and segments. Why: each describes the whole new file. Next: send content for plain text, or segments to copy line ranges from files you read.".to_owned(),
                        violating_example: json!({
                            "file_path": "a.txt",
                            "content": "a",
                            "segments": [{ "text": "b" }],
                        }),
                    },
                    violated: |input| input.contains_key("content") == input.contains_key("segments"),
                },
                ConstraintSpec {
                    constraint: agentkit_core::ToolConstraint {
                        code: "write_final_newline_needs_content".to_owned(),
                        params: vec![
                            "final_newline".to_owned(),
                            "content".to_owned(),
                            "segments".to_owned(),
                        ],
                        rule: "final_newline is given only with content, never with segments".to_owned(),
                        teaching_error: "write_final_newline_needs_content: final_newline works only with content. Why: segments are assembled exactly as sent, so their ending is already explicit. Next: drop final_newline and put the ending in the last segment, or send the whole file as content.".to_owned(),
                        violating_example: json!({
                            "file_path": "a.txt",
                            "segments": [{ "text": "a" }],
                            "final_newline": "lf",
                        }),
                    },
                    violated: |input| {
                        input.contains_key("final_newline") && input.contains_key("segments")
                    },
                },
                ConstraintSpec {
                    constraint: agentkit_core::ToolConstraint {
                        code: "write_segment_shape".to_owned(),
                        params: vec![
                            "text".to_owned(),
                            "source_path".to_owned(),
                            "start_line".to_owned(),
                            "end_line".to_owned(),
                        ],
                        rule: "each segment is text alone, or source_path, start_line and end_line together, with end_line at least start_line and at most 1000 lines".to_owned(),
                        teaching_error: "write_segment_shape: a segment is either text alone or source_path, start_line and end_line together. Why: a piece is literal text or one copied line range of at most 1000 lines. Next: split mixed pieces into a text segment and a source segment, and keep end_line at least start_line.".to_owned(),
                        violating_example: json!({
                            "file_path": "a.txt",
                            "segments": [{ "text": "a", "source_path": "b.txt" }],
                        }),
                    },
                    violated: |input| {
                        input
                            .get("segments")
                            .and_then(Value::as_array)
                            .is_some_and(|segments| !segments.iter().all(segment_is_well_formed))
                    },
                },
            ],
            aliases: &[],
        },
        prepared_write_schema(env.limits.write_max_bytes),
        {
            let env = Arc::clone(&env);
            move |ctx: ToolContext, raw: Value| {
                let env = Arc::clone(&env);
                async move { prepare_write_arguments(env, ctx, raw).await }
            }
        },
        move |ctx: ToolContext, raw: Value| {
            let env = Arc::clone(&env);
            async move {
                let input = as_record(&raw)?;
                let path = req_string(input, "file_path", 4096)?;
                if input.contains_key("content_encoding") {
                    return Err(CodingError::new(
                        "invalid_arguments",
                        "content_encoding was not normalized before write_file execution",
                    ));
                }
                if input.contains_key("final_newline") {
                    return Err(CodingError::new(
                        "invalid_arguments",
                        "final_newline was not prepared before write_file execution",
                    ));
                }
                if input.contains_key("segments") {
                    return Err(CodingError::new(
                        "invalid_arguments",
                        "segments were not prepared before write_file execution",
                    ));
                }
                let content = match input.get("content") {
                    Some(Value::String(content)) => content.clone(),
                    _ => {
                        return Err(CodingError::new(
                            "invalid_arguments",
                            "\"content\" must be a string",
                        ));
                    }
                };
                let explicit = parse_expected_sha(input)?;
                let data = content.into_bytes();
                if data.len() > env.limits.write_max_bytes {
                    return Err(CodingError::new(
                        "content_too_large",
                        format!(
                            "content is {} bytes; the limit is {}",
                            data.len(),
                            env.limits.write_max_bytes
                        ),
                    ));
                }
                let root = env.root().await?;
                let options = ConfineOptions {
                    access: PathAccess::Write,
                    allow_sensitive: env.allow_sensitive,
                };
                let first = confine(&root, &path, options).await?;
                let mut lease = env
                    .coordinator
                    .acquire_file(AcquireFileInput {
                        root: root.clone(),
                        path: first.path.clone(),
                        holder: holder_of(&ctx, "write_file", &first.relative_path),
                        cancellation: Some(ctx.cancellation.clone()),
                        max_wait_ms: Some(env.coordination_wait_ms),
                        execution_id: Some(file_execution_id(&ctx)),
                    })
                    .await?;
                let result = write_file_body(
                    &env, &ctx, &root, &path, input, &data, &explicit, &first, options,
                )
                .await;
                lease.release().await;
                result
            }
        },
    )
}

#[allow(clippy::too_many_arguments)]
async fn write_file_body(
    env: &Arc<PackEnv>,
    ctx: &ToolContext,
    root: &str,
    path: &str,
    input: &Map<String, Value>,
    data: &[u8],
    explicit: &Option<String>,
    first: &ConfinedPath,
    options: ConfineOptions,
) -> Result<Outcome, CodingError> {
    // One resolution per mutation: the lock, read, write and ledger all use
    // the locked path, so a path that now resolves elsewhere is refused.
    let target = first;
    throw_if_aborted(ctx)?;
    verify_prepared_sources(env, ctx, root, input, data).await?;
    let read_limit = std::cmp::max(
        std::cmp::max(
            env.limits.edit_max_file_bytes,
            env.limits.read_max_file_bytes,
        ),
        env.limits.write_max_bytes as u64,
    );
    let current = read_existing(&target.path, path, read_limit).await?;
    let digest = sha256(data);
    let existed = current.is_some();
    if let Some(current) = current {
        let mut expected = explicit.clone();
        if expected.is_none() {
            let seen = ledger::expected(ctx.chat_id.as_deref(), &target.path);
            if seen.is_none() || seen.as_ref().is_some_and(|entry| !entry.full) {
                return Err(file_not_read_error(&target.relative_path, seen.is_some()));
            }
            expected = seen.map(|entry| entry.sha256);
        }
        if expected.as_deref() != Some(current.as_str()) {
            return Err(file_changed_error(&target.relative_path));
        }
        verify_prepared_sources(env, ctx, root, input, data).await?;
        let verify = verify_callback(
            root,
            path,
            &target.path,
            &target.relative_path,
            &current,
            read_limit,
            options,
        );
        atomic_write_in_root(Some(&target.root), &target.path, data, path, Some(verify)).await?;
    } else {
        // An expected version means "overwrite that file"; it is gone.
        if explicit.is_some() {
            return Err(file_changed_error(&target.relative_path));
        }
        // Parents are created only now, after every refusal check, so a
        // refused write leaves no empty directories behind.
        let parent = match target.path.rfind('/') {
            Some(at) => &target.path[..at],
            None => ".",
        };
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| CodingError::new("io_error", error.to_string()))?;
        // Re-resolve after mkdir: confirms no parent turned into an escape.
        let again = confine(root, path, options).await?;
        if again.path != target.path {
            return Err(file_changed_error(&target.relative_path));
        }
        verify_prepared_sources(env, ctx, root, input, data).await?;
        create_if_absent_in_root(
            Some(&target.root),
            &target.path,
            data,
            &target.relative_path,
        )
        .await?;
    }
    ledger::record_write(ctx.chat_id.as_deref(), &target.path, &digest);
    Ok(Outcome {
        ok: true,
        text: format!(
            "{} {} ({} bytes)\nsha256: {digest}",
            if existed { "Overwrote" } else { "Created" },
            target.relative_path,
            data.len()
        ),
        summary: Some(format!(
            "{} {}",
            if existed { "overwrote" } else { "created" },
            target.relative_path
        )),
        truncated: false,
        warnings: vec![],
        details: Some(json!({
            "path": target.relative_path,
            "sha256": digest,
        })),
    })
}

/// The `before_rename` guard shared by `write_file` and `edit_file`: the path
/// must still resolve to the locked target and the bytes must still match.
fn verify_callback(
    root: &str,
    path: &str,
    target_path: &str,
    relative_path: &str,
    digest: &str,
    max_bytes: u64,
    options: ConfineOptions,
) -> impl FnOnce() -> BoxFuture<'static, Result<(), CodingError>> {
    let root = root.to_owned();
    let path = path.to_owned();
    let target_path = target_path.to_owned();
    let relative_path = relative_path.to_owned();
    let digest = digest.to_owned();
    move || {
        let root = root.clone();
        let path = path.clone();
        let target_path = target_path.clone();
        let relative_path = relative_path.clone();
        let digest = digest.clone();
        Box::pin(async move {
            let again = confine(&root, &path, options).await?;
            if again.path != target_path {
                return Err(file_changed_error(&relative_path));
            }
            assert_unchanged(&target_path, &path, &digest, max_bytes, &relative_path).await
        })
    }
}

/// Extra directory entries read beyond `list_max_entries`, so entries that
/// are hidden (sensitive/ignored) do not crowd out visible ones.
const LIST_COLLECT_SLACK: usize = 1_000;

const MAX_EDITS: usize = 50;

fn parse_edits(value: Option<&Value>) -> Result<Vec<Edit>, CodingError> {
    let invalid = CodingError::new(
        "invalid_arguments",
        format!("\"edits\" must be an array of 1..{MAX_EDITS} {{oldText,newText}}"),
    );
    let Some(Value::Array(items)) = value else {
        return Err(invalid);
    };
    if items.is_empty() || items.len() > MAX_EDITS {
        return Err(invalid);
    }
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let record = as_record(item)?;
            let old_text = match record.get("oldText") {
                Some(Value::String(value)) => value.clone(),
                _ => {
                    return Err(CodingError::new(
                        "invalid_arguments",
                        format!("edits[{i}] needs string oldText and newText"),
                    ));
                }
            };
            let new_text = match record.get("newText") {
                Some(Value::String(value)) => value.clone(),
                _ => {
                    return Err(CodingError::new(
                        "invalid_arguments",
                        format!("edits[{i}] needs string oldText and newText"),
                    ));
                }
            };
            Ok(Edit { old_text, new_text })
        })
        .collect()
}

/// The flat `old_string` / `new_string` call, or the legacy `edits` array
/// (not offered in the schema; kept parseable for direct callers). Returns
/// the edits and whether every occurrence is replaced.
fn parse_edit_request(input: &Map<String, Value>) -> Result<(Vec<Edit>, bool, bool), CodingError> {
    let replace_all = opt_bool(input, "replace_all")?.unwrap_or(false);
    let flat = input.contains_key("old_string") || input.contains_key("new_string");
    if input.contains_key("edits") {
        if flat || replace_all {
            return Err(CodingError::new(
                "invalid_arguments",
                "pass old_string and new_string (one replacement per call), not edits",
            ));
        }
        return Ok((parse_edits(input.get("edits"))?, false, false));
    }
    let text = |key: &str| match input.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        _ => Err(CodingError::new(
            "invalid_arguments",
            format!("\"{key}\" must be a string"),
        )),
    };
    let old_text = text("old_string")?;
    if old_text.is_empty() {
        return Err(CodingError::new(
            "edit_empty_old_text",
            "old_string must not be empty: pass the exact text to replace",
        ));
    }
    let new_text = text("new_string")?;
    Ok((vec![Edit { old_text, new_text }], replace_all, true))
}

/// The insert call: `insert_text` after line `insert_line`, or `None` when the
/// call is not one. It takes no other edit form.
fn parse_insert_request(
    input: &Map<String, Value>,
) -> Result<Option<(usize, String)>, CodingError> {
    if !input.contains_key("insert_line") && !input.contains_key("insert_text") {
        return Ok(None);
    }
    if ["old_string", "new_string", "replace_all", "edits", "patch"]
        .iter()
        .any(|key| input.contains_key(*key))
    {
        return Err(CodingError::new(
            "invalid_arguments",
            "pass either insert_line and insert_text or another edit form, not both",
        ));
    }
    let Some(line) = opt_int(input, "insert_line", 0, i64::from(u32::MAX))? else {
        return Err(CodingError::new(
            "invalid_arguments",
            "insert_text needs insert_line: the line to insert after (0 = top)",
        ));
    };
    let Some(Value::String(text)) = input.get("insert_text") else {
        return Err(CodingError::new(
            "invalid_arguments",
            "\"insert_text\" must be a string",
        ));
    };
    Ok(Some((
        usize::try_from(line).unwrap_or(usize::MAX),
        text.clone(),
    )))
}

/// The `patch` call: apply_patch hunks for `file_path`, bare or inside a
/// `*** Begin Patch` envelope holding one in-place update of that file.
fn parse_patch_request(input: &Map<String, Value>, path: &str) -> Result<Vec<Hunk>, CodingError> {
    if ["old_string", "new_string", "replace_all", "edits"]
        .iter()
        .any(|key| input.contains_key(*key))
    {
        return Err(CodingError::new(
            "invalid_arguments",
            "pass either patch or old_string and new_string, not both",
        ));
    }
    let Some(Value::String(text)) = input.get("patch") else {
        return Err(CodingError::new(
            "invalid_arguments",
            "\"patch\" must be a string",
        ));
    };
    if !text.trim_start().starts_with("*** Begin Patch") {
        return parse_hunks(text);
    }
    let mut ops = parse_patch(text)?.ops;
    match (ops.pop(), ops.is_empty()) {
        (
            Some(FileOp::Update {
                path: named,
                move_to: None,
                hunks,
            }),
            true,
        ) if named == path => Ok(hunks),
        _ => Err(CodingError::new(
            "invalid_patch",
            format!(
                "edit_file takes one in-place update of {path}; use write_file or the shell for other operations"
            ),
        )),
    }
}

fn apply_patch_hunks(text: &str, hunks: &[Hunk], path: &str) -> Result<AppliedEdits, CodingError> {
    let output = apply_hunks(text, hunks)?;
    if output == text {
        return Err(CodingError::new(
            "edit_no_change",
            format!("No changes made to {path}: the patch produced identical content."),
        ));
    }
    Ok(AppliedEdits {
        base_content: normalize_to_lf(text),
        new_content: normalize_to_lf(&output),
        output,
    })
}

/// The engine's messages speak of the legacy `oldText`; the flat call names
/// its parameter `old_string` and has a bulk option worth pointing at.
fn flat_edit_error(mut error: CodingError) -> CodingError {
    error.message = error.message.replace("oldText", "old_string");
    if error.code == "edit_ambiguous" {
        error
            .message
            .push_str(" Or set replace_all to true to replace every occurrence.");
    }
    error
}

pub fn edit_file_tool(env: &Arc<PackEnv>) -> Arc<dyn Tool> {
    let env = Arc::clone(env);
    define_tool(
        ToolSpec {
            name: "edit_file",
            effect: ToolEffect::Write,
            capability: "fs.write",
            description: "Replace exact text in an existing file: old_string becomes \
                          new_string, once per call. old_string must match exactly one place in \
                          the file (whitespace and quotes are matched leniently only when no \
                          exact match exists); keep it as small as possible while unique, or set \
                          replace_all to change every occurrence. Line endings and any BOM are \
                          preserved, and the call is refused with file_changed if the file \
                          changed since you last read it. Read the file first. Returns a \
                          unified diff and the new sha256."
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "File to edit, relative to the workspace root.",
                    },
                    "old_string": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Exact text to replace; it must match one place in the file.",
                    },
                    "new_string": {
                        "type": "string",
                        "description": "Replacement text. An empty string deletes the matched text.",
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "Replace every occurrence instead of requiring a unique match. Default false.",
                    },
                    "patch": {
                        "type": "string",
                        "description": "Alternative to a single replacement: apply_patch hunks for this file (@@ anchor, then lines starting with space, - or +), matched by whole lines.",
                    },
                    "insert_line": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10_000_000,
                        "description": "Alternative: insert insert_text after this line number (0 = top of the file).",
                    },
                    "insert_text": {
                        "type": "string",
                        "description": "The text insert_line inserts.",
                    },
                },
                "required": ["file_path"],
                "additionalProperties": false,
            }),
            timeout_ms: env.limits.tool_timeout_ms,
            examples: vec![
                json!({
                    "file_path": "src/lib.rs",
                    "old_string": "let retries = 3;",
                    "new_string": "let retries = 5;",
                }),
                json!({
                    "file_path": "src/lib.rs",
                    "old_string": "old_name",
                    "new_string": "new_name",
                    "replace_all": true,
                }),
            ],
            constraints: vec![ConstraintSpec {
                constraint: agentkit_core::ToolConstraint {
                    code: "edit_insert_pair".to_owned(),
                    params: vec!["insert_line".to_owned(), "insert_text".to_owned()],
                    rule: "insert_line and insert_text are given together".to_owned(),
                    teaching_error: "edit_insert_pair: insert_line and insert_text go together. Why: one names where to insert, the other what. Next: send both, or use old_string and new_string instead.".to_owned(),
                    violating_example: json!({ "file_path": "a.txt", "insert_line": 0 }),
                },
                violated: |input| input.contains_key("insert_line") != input.contains_key("insert_text"),
            }],
            aliases: &[],
        },
        move |ctx: ToolContext, raw: Value| {
            let env = Arc::clone(&env);
            async move {
                let input = as_record(&raw)?;
                let path = req_string(input, "file_path", 4096)?;
                let insert = parse_insert_request(input)?;
                let (edits, replace_all, flat, hunks) = if insert.is_some() {
                    (vec![], false, false, None)
                } else if input.contains_key("patch") {
                    (
                        vec![],
                        false,
                        false,
                        Some(parse_patch_request(input, &path)?),
                    )
                } else {
                    let (edits, replace_all, flat) = parse_edit_request(input)?;
                    (edits, replace_all, flat, None)
                };
                let explicit = parse_expected_sha(input)?;
                let root = env.root().await?;
                let options = ConfineOptions {
                    access: PathAccess::Write,
                    allow_sensitive: env.allow_sensitive,
                };
                let target = confine(&root, &path, options).await?;
                let mut lease = env
                    .coordinator
                    .acquire_file(AcquireFileInput {
                        root: root.clone(),
                        path: target.path.clone(),
                        holder: holder_of(&ctx, "edit_file", &target.relative_path),
                        cancellation: Some(ctx.cancellation.clone()),
                        max_wait_ms: Some(env.coordination_wait_ms),
                        execution_id: Some(file_execution_id(&ctx)),
                    })
                    .await?;
                let result = edit_file_body(
                    &env,
                    &ctx,
                    &root,
                    &path,
                    &edits,
                    replace_all,
                    hunks.as_deref(),
                    insert.as_ref(),
                    &explicit,
                    &target,
                    options,
                )
                .await;
                lease.release().await;
                if flat {
                    result.map_err(flat_edit_error)
                } else {
                    result
                }
            }
        },
    )
}

#[allow(clippy::too_many_arguments)]
async fn edit_file_body(
    env: &Arc<PackEnv>,
    ctx: &ToolContext,
    root: &str,
    path: &str,
    edits: &[Edit],
    replace_all: bool,
    hunks: Option<&[Hunk]>,
    insert: Option<&(usize, String)>,
    explicit: &Option<String>,
    target: &ConfinedPath,
    options: ConfineOptions,
) -> Result<Outcome, CodingError> {
    throw_if_aborted(ctx)?;
    let buffer = read_regular_file_in_root(
        Some(&target.root),
        &target.path,
        path,
        env.limits.edit_max_file_bytes,
    )
    .await?;
    if looks_binary(&buffer) {
        return Err(CodingError::new(
            "binary_file",
            format!("{path} looks binary; not edited"),
        ));
    }
    let before = sha256(&buffer);
    // A partial read is enough here: edits are anchored on oldText.
    let expected = match explicit {
        Some(value) => Some(value.clone()),
        None => ledger::expected(ctx.chat_id.as_deref(), &target.path).map(|entry| entry.sha256),
    };
    if expected.is_some() && expected.as_deref() != Some(before.as_str()) {
        return Err(file_changed_error(&target.relative_path));
    }
    let decoded = decode_utf8(&buffer).ok_or_else(|| {
        CodingError::new(
            "encoding_unsupported",
            format!("{path} is not valid UTF-8; not edited (editing would corrupt it)"),
        )
    })?;
    let mut split = split_bom(&decoded);
    // Pure CPU work over up to the file-size cap; keep it off the async
    // workers so a large file cannot stall other tools.
    let (text, edits_owned, path_owned) = (
        std::mem::take(&mut split.text),
        edits.to_vec(),
        path.to_owned(),
    );
    let hunks_owned = hunks.map(<[Hunk]>::to_vec);
    let insert_owned = insert.cloned();
    let applied = tokio::task::spawn_blocking(move || {
        if let Some((line, added)) = insert_owned {
            apply_insert(&text, line, &added, &path_owned)
        } else if let Some(hunks) = hunks_owned {
            apply_patch_hunks(&text, &hunks, &path_owned)
        } else if replace_all {
            apply_replace_all(
                &text,
                &edits_owned[0].old_text,
                &edits_owned[0].new_text,
                &path_owned,
            )
        } else {
            apply_edits(&text, &edits_owned, &path_owned)
        }
    })
    .await
    .map_err(|error| CodingError::new("io_error", error.to_string()))??;
    let out = format!("{}{}", split.bom, applied.output).into_bytes();
    throw_if_aborted(ctx)?;
    let verify = verify_callback(
        root,
        path,
        &target.path,
        &target.relative_path,
        &before,
        env.limits.edit_max_file_bytes,
        options,
    );
    atomic_write_in_root(Some(&target.root), &target.path, &out, path, Some(verify)).await?;
    let after = sha256(&out);
    ledger::record_write(ctx.chat_id.as_deref(), &target.path, &after);
    let count = if insert.is_some() {
        1
    } else {
        hunks.map_or(edits.len(), <[Hunk]>::len)
    };
    let patch = unified_diff(
        &target.relative_path,
        &applied.base_content,
        &applied.new_content,
    );
    let cut = truncate_head(
        &patch.diff,
        TruncationLimits {
            max_lines: usize::MAX,
            max_bytes: env.limits.edit_max_diff_bytes,
        },
    );
    let diff_text = if cut.truncated {
        format!(
            "{}\n[diff truncated at {}]",
            cut.content,
            format_size(env.limits.edit_max_diff_bytes)
        )
    } else {
        patch.diff
    };
    Ok(Outcome {
        ok: true,
        text: format!(
            "Edited {} ({} edit{}, +{} -{})\nsha256: {after}\n{diff_text}",
            target.relative_path,
            count,
            if count == 1 { "" } else { "s" },
            patch.added,
            patch.removed
        ),
        summary: Some(format!(
            "edited {} (+{} -{})",
            target.relative_path, patch.added, patch.removed
        )),
        truncated: cut.truncated,
        warnings: vec![],
        details: Some(json!({
            "path": target.relative_path,
            "sha256": after,
            "diff": diff_text,
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::CodingLimits;
    use crate::types::SandboxMode;
    use agentkit_core::{CancellationToken, Tool, ToolContext, ToolResult};
    use std::path::PathBuf;

    struct Harness {
        env: Arc<PackEnv>,
        root: PathBuf,
        chat: String,
        read_file: Arc<dyn Tool>,
        list_dir: Arc<dyn Tool>,
        write_file: Arc<dyn Tool>,
        edit_file: Arc<dyn Tool>,
    }

    impl Harness {
        fn new(limits: CodingLimits) -> Self {
            Self::with_read_only_roots(limits, vec![])
        }

        fn with_read_only_roots(limits: CodingLimits, read_only_roots: Vec<String>) -> Self {
            let base = std::env::temp_dir().join(format!(
                "ak-fstools-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&base).unwrap();
            let root = std::fs::canonicalize(&base).unwrap();
            let env = Arc::new(
                PackEnv::new(crate::context::EnvInit {
                    workspace_root: root.to_string_lossy().into_owned(),
                    limits,
                    allow_sensitive: false,
                    clock: crate::types::system_clock(),
                    sandbox: SandboxMode::Off,
                    network: false,
                    allow_git_writes: false,
                    test_commands: vec![],
                    platform: "linux".to_owned(),
                    sandbox_exec_path: String::new(),
                    coordinator: crate::coordination::create_in_process_workspace_coordinator(None),
                    coordination_wait_ms: 5_000,
                    environment: None,
                })
                .with_read_only_roots(read_only_roots),
            );
            Harness {
                chat: format!("chat-{}", uuid::Uuid::new_v4().simple()),
                env: Arc::clone(&env),
                read_file: read_file_tool(&env),
                list_dir: list_dir_tool(&env),
                write_file: write_file_tool(&env),
                edit_file: edit_file_tool(&env),
                root,
            }
        }

        fn put(&self, rel: &str, content: &[u8]) {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, content).unwrap();
        }

        fn contents(&self, rel: &str) -> Vec<u8> {
            std::fs::read(self.root.join(rel)).unwrap()
        }

        fn remove(&self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }

        async fn run(&self, tool: &Arc<dyn Tool>, input: Value) -> ToolResult {
            self.run_with(
                tool,
                input,
                Some(self.chat.as_str()),
                CancellationToken::new(),
            )
            .await
        }

        async fn run_with(
            &self,
            tool: &Arc<dyn Tool>,
            input: Value,
            chat: Option<&str>,
            cancellation: CancellationToken,
        ) -> ToolResult {
            let context = ToolContext {
                suspension: None,
                run_id: "run-1".to_owned(),
                tool_call_id: None,
                attempt_id: None,
                chat_id: chat.map(str::to_owned),
                scope_id: None,
                user_id: None,
                bindings: vec![],
                limits: Default::default(),
                cancellation,
                dispatch_guard: None,
                metadata: Default::default(),
            };
            tool.execute(context, input).await.unwrap()
        }

        /// A `read_file` call under a run whose tool metadata is `metadata`.
        async fn read_meta(&self, input: Value, metadata: Map<String, Value>) -> ToolResult {
            let context = ToolContext {
                suspension: None,
                run_id: "r1".to_owned(),
                tool_call_id: Some("c1".to_owned()),
                attempt_id: None,
                chat_id: Some(self.chat.clone()),
                scope_id: None,
                user_id: None,
                bindings: vec![],
                limits: Default::default(),
                cancellation: CancellationToken::new(),
                dispatch_guard: None,
                metadata,
            };
            self.read_file.execute(context, input).await.unwrap()
        }

        fn context_with_live_reads(&self, call_id: &str, reads: Vec<Value>) -> ToolContext {
            let mut metadata = Map::new();
            metadata.insert(agentkit_core::LIVE_READS_METADATA_KEY.into(), json!(reads));
            ToolContext {
                suspension: None,
                run_id: "r1".into(),
                tool_call_id: Some(call_id.into()),
                attempt_id: None,
                chat_id: Some(self.chat.clone()),
                scope_id: None,
                user_id: None,
                bindings: vec![],
                limits: Default::default(),
                cancellation: CancellationToken::new(),
                dispatch_guard: None,
                metadata,
            }
        }

        /// A `read_file` call whose run view still shows `live` reads.
        async fn read_as(&self, input: Value, live: Vec<Value>) -> ToolResult {
            let mut metadata = Map::new();
            metadata.insert(
                agentkit_core::LIVE_READS_METADATA_KEY.to_owned(),
                Value::Array(live),
            );
            self.read_meta(input, metadata).await
        }

        async fn read_file_with(&self, input: Value, chat: Option<&str>) -> ToolResult {
            self.run_with(&self.read_file, input, chat, CancellationToken::new())
                .await
        }

        fn text(result: &ToolResult) -> String {
            result
                .model_data
                .as_ref()
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        }

        /// The `code: message` line; the Why and Next lines follow it.
        fn first_line(result: &ToolResult) -> String {
            Self::text(result)
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned()
        }

        fn summary(result: &ToolResult) -> String {
            result.summary.clone().unwrap_or_default()
        }
    }

    fn lines(n: usize) -> String {
        (1..=n)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn text_only_content_segments_normalize_idempotently() {
        let h = Harness::new(CodingLimits::default());
        let context = h.context_with_live_reads("text-only", vec![]);
        let raw = json!({
            "file_path":"text.txt",
            "segments":[{"text":"first\r\n"},{"text":"λ second\n"}]
        });
        let once = h
            .write_file
            .prepare_arguments(context.clone(), raw)
            .await
            .unwrap();
        assert_eq!(once["content"].as_str(), Some("first\r\nλ second\n"));
        assert!(once.get("source_ranges").is_none());
        let twice = h
            .write_file
            .prepare_arguments(context.clone(), once.clone())
            .await
            .unwrap();
        assert_eq!(twice, once);
        let result = h.write_file.execute(context, twice).await.unwrap();
        assert!(result.ok, "{:?}", result.data);
        assert_eq!(h.contents("text.txt"), b"first\r\n\xce\xbb second\n");
        h.env.dispose().await;
        h.remove();
    }

    #[tokio::test]
    async fn write_file_source_ranges_preserve_visible_utf8_and_crlf_bytes() {
        let h = Harness::new(CodingLimits::default());
        let original = "header\r\nλ<&tool_call> &lt;literal&gt;\r\nfooter\n";
        h.put("source.txt", original.as_bytes());
        let read = h
            .read_meta(
                json!({"file_path": h.root.join("source.txt").to_string_lossy()}),
                Map::new(),
            )
            .await;
        assert!(read.ok);
        let details = read.data.as_ref().unwrap().clone();
        let live_read = json!({
            "path": details["canonicalPath"],
            "sha256": details["sha256"],
            "offset": 1,
            "lines": details["lines"],
        });
        let context = h.context_with_live_reads("copy-call", vec![live_read]);
        let raw = json!({
            "file_path":"copy.txt",
            "segments":[
                {"text":"prefix\r\n"},
                {"source_path":"source.txt","start_line":2,"end_line":2},
                {"text":"\r\nend\n"}
            ]
        });
        let canonical = h
            .write_file
            .prepare_arguments(context.clone(), raw)
            .await
            .unwrap();
        assert_eq!(canonical["source_ranges"][0]["source_path"], "source.txt");
        assert!(
            !canonical
                .to_string()
                .contains(&h.root.to_string_lossy().to_string())
        );
        let expected = "prefix\r\nλ<&tool_call> &lt;literal&gt;\r\n\r\nend\n";
        assert_eq!(
            canonical["content"].as_str().unwrap().as_bytes(),
            expected.as_bytes()
        );
        let result = h.write_file.execute(context, canonical).await.unwrap();
        assert!(result.ok, "{:?}", result.data);
        assert_eq!(h.contents("copy.txt"), expected.as_bytes());
        h.env.dispose().await;
        h.remove();
    }

    #[tokio::test]
    async fn write_file_takes_exactly_one_of_content_and_segments() {
        let h = Harness::new(CodingLimits::default());
        let context = h.context_with_live_reads("both-call", vec![]);
        for args in [
            json!({"file_path":"a.txt","content":"a","segments":[{"text":"b"}]}),
            json!({"file_path":"a.txt"}),
        ] {
            let error = h
                .write_file
                .prepare_arguments(context.clone(), args.clone())
                .await
                .unwrap_err();
            assert_eq!(error.code, "invalid_arguments", "{args}");
            assert!(
                error
                    .message
                    .contains("exactly one of content and segments")
            );
            assert_eq!(
                h.write_file.check_constraints(&args).as_deref(),
                Some("write_content_or_segments")
            );
        }
        assert!(!h.root.join("a.txt").exists());
        h.env.dispose().await;
        h.remove();
    }

    #[tokio::test]
    async fn write_file_takes_final_newline_only_with_content() {
        let h = Harness::new(CodingLimits::default());
        let context = h.context_with_live_reads("ending-call", vec![]);
        let args = json!({
            "file_path":"a.txt","segments":[{"text":"a"}],"final_newline":"lf"
        });
        let error = h
            .write_file
            .prepare_arguments(context.clone(), args.clone())
            .await
            .unwrap_err();
        assert_eq!(error.code, "invalid_arguments");
        assert!(
            error
                .message
                .contains("final_newline is only for literal content"),
            "{}",
            error.message
        );
        assert_eq!(
            h.write_file.check_constraints(&args).as_deref(),
            Some("write_final_newline_needs_content")
        );

        let fine = json!({"file_path":"a.txt","content":"a","final_newline":"lf"});
        assert_eq!(h.write_file.check_constraints(&fine), None);
        let prepared = h.write_file.prepare_arguments(context, fine).await.unwrap();
        assert_eq!(prepared, json!({"file_path":"a.txt","content":"a\n"}));
        assert!(!h.root.join("a.txt").exists());
        h.env.dispose().await;
        h.remove();
    }

    #[tokio::test]
    async fn write_file_segments_are_text_alone_or_one_line_range() {
        let h = Harness::new(CodingLimits::default());
        for segment in [
            json!({"text":"a","source_path":"b.txt"}),
            json!({"source_path":"b.txt","start_line":3,"end_line":2}),
            json!({"source_path":"b.txt","start_line":1,"end_line":1001}),
            json!({"source_path":"b.txt","start_line":1}),
        ] {
            let args = json!({"file_path":"a.txt","segments":[segment.clone()]});
            assert_eq!(
                h.write_file.check_constraints(&args).as_deref(),
                Some("write_segment_shape"),
                "{segment}"
            );
        }
        let fine = json!({"file_path":"a.txt","segments":[
            {"text":"a"},
            {"source_path":"b.txt","start_line":1,"end_line":1000}
        ]});
        assert_eq!(h.write_file.check_constraints(&fine), None);
        h.env.dispose().await;
        h.remove();
    }

    #[tokio::test]
    async fn write_file_refuses_segments_that_were_never_prepared() {
        let h = Harness::new(CodingLimits::default());
        let context = h.context_with_live_reads("raw-call", vec![]);
        let result = h
            .write_file
            .execute(
                context,
                json!({"file_path":"a.txt","segments":[{"text":"a"}]}),
            )
            .await
            .unwrap();
        assert!(!result.ok);
        assert!(Harness::text(&result).contains("segments were not prepared"));
        assert!(!h.root.join("a.txt").exists());
        h.env.dispose().await;
        h.remove();
    }

    #[test]
    fn write_file_offers_segments_and_keeps_provenance_host_side() {
        let h = Harness::new(CodingLimits::default());
        let offered = &h.write_file.definition().input_schema["properties"];
        assert!(offered.get("segments").is_some());
        assert!(offered.get("source_ranges").is_none());
        assert_eq!(offered["content"]["type"], "string");
        let prepared = h.write_file.prepared_input_schema().unwrap();
        assert!(prepared["properties"].get("source_ranges").is_some());
        assert!(prepared["properties"].get("segments").is_none());
        h.remove();
    }

    #[tokio::test]
    async fn write_file_source_ranges_require_the_full_visible_read() {
        let h = Harness::new(CodingLimits::default());
        h.put("source.txt", b"one\ntwo\nthree\n");
        let read = h
            .read_meta(json!({"file_path":"source.txt"}), Map::new())
            .await;
        assert!(read.ok);
        let details = read.data.as_ref().unwrap().clone();
        let partial = json!({
            "path": details["canonicalPath"],
            "sha256": details["sha256"],
            "offset": 2,
            "lines": 1,
        });
        let context = h.context_with_live_reads("partial-call", vec![partial]);
        let error = h
            .write_file
            .prepare_arguments(
                context,
                json!({
                    "file_path":"copy.txt",
                    "segments":[{"source_path":"source.txt","start_line":1,"end_line":1}]
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, "file_not_read");
        assert!(!h.root.join("copy.txt").exists());
        h.env.dispose().await;
        h.remove();
    }

    #[tokio::test]
    async fn write_file_source_ranges_refuse_stale_bytes_after_preview() {
        let h = Harness::new(CodingLimits::default());
        h.put("source.txt", b"visible line\r\n");
        let read = h
            .read_meta(json!({"file_path":"source.txt"}), Map::new())
            .await;
        assert!(read.ok);
        let details = read.data.as_ref().unwrap().clone();
        let context = h.context_with_live_reads(
            "stale-call",
            vec![json!({
                "path": details["canonicalPath"],
                "sha256": details["sha256"],
                "offset": 1,
                "lines": details["lines"],
            })],
        );
        let canonical = h
            .write_file
            .prepare_arguments(
                context.clone(),
                json!({
                    "file_path":"copy.txt",
                    "segments":[{"source_path":"source.txt","start_line":1,"end_line":1}]
                }),
            )
            .await
            .unwrap();
        h.put("source.txt", b"changed line\r\n");
        let result = h.write_file.execute(context, canonical).await.unwrap();
        assert!(!result.ok);
        assert!(Harness::first_line(&result).starts_with("file_changed"));
        assert!(!h.root.join("copy.txt").exists());
        h.env.dispose().await;
        h.remove();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_reads_a_scratch_log_by_absolute_path() {
        let h = Harness::new(CodingLimits::default());
        let scratch = h.env.scratch().await.unwrap();
        let log = format!("{scratch}/cmd-1.log");
        std::fs::write(&log, "one\ntwo\nthree\n").unwrap();
        let r = h.run(&h.read_file, json!({ "path": log })).await;
        assert!(r.ok, "{}", Harness::text(&r));
        assert_eq!(Harness::text(&r), "1\tone\n2\ttwo\n3\tthree");
        let r = h
            .run(
                &h.read_file,
                json!({ "path": log, "offset": 2, "limit": 1 }),
            )
            .await;
        assert!(Harness::text(&r).starts_with("2\ttwo\n[Showing lines 2-2 of 3."));
        h.env.dispose().await;
        h.remove();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_refuses_scratch_escapes_and_other_tools_stay_confined() {
        let h = Harness::new(CodingLimits::default());
        let scratch = h.env.scratch().await.unwrap();
        let outside = format!("{}-outside.txt", h.root.display());
        std::fs::write(&outside, "secret\n").unwrap();
        std::fs::write(format!("{scratch}/ok.log"), "ok\n").unwrap();
        // `<scratch>/../x` resolves to the scratch parent.
        let parent_file = format!("{scratch}/../ak-scratch-escape-{}", std::process::id());
        std::fs::write(&parent_file, "x").unwrap();
        let r = h.run(&h.read_file, json!({ "path": parent_file })).await;
        assert!(!r.ok);
        assert!(Harness::first_line(&r).starts_with("path_outside_root"));
        std::fs::remove_file(&parent_file).ok();
        // A symlink in scratch pointing outside scratch.
        std::os::unix::fs::symlink(&outside, format!("{scratch}/link.log")).unwrap();
        let r = h
            .run(
                &h.read_file,
                json!({ "path": format!("{scratch}/link.log") }),
            )
            .await;
        assert!(!r.ok);
        assert!(Harness::first_line(&r).starts_with("path_outside_root"));
        // A relative path stays confined to the root, and list_dir does not
        // get the scratch exception.
        let r = h
            .run(&h.read_file, json!({ "path": "../ak-scratch-nothing" }))
            .await;
        assert!(!r.ok);
        let r = h.run(&h.list_dir, json!({ "path": scratch })).await;
        assert!(!r.ok);
        std::fs::remove_file(&outside).ok();
        h.env.dispose().await;
        h.remove();
    }

    #[tokio::test]
    async fn read_only_roots_are_readable_listable_and_never_writable() {
        let ro_base = std::env::temp_dir().join(format!("ak-ro-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(ro_base.join("references")).unwrap();
        let ro = std::fs::canonicalize(&ro_base)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        std::fs::write(format!("{ro}/SKILL.md"), "skill\n").unwrap();
        std::fs::write(format!("{ro}/references/a.md"), "ref\n").unwrap();
        std::fs::write(format!("{ro}/.env"), "SECRET=1\n").unwrap();
        let outside =
            std::env::temp_dir().join(format!("ak-ro-out-{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&outside, "outside\n").unwrap();
        std::os::unix::fs::symlink(&outside, format!("{ro}/link.md")).unwrap();
        let h = Harness::with_read_only_roots(CodingLimits::default(), vec![ro.clone()]);

        let r = h
            .run(&h.read_file, json!({ "path": format!("{ro}/SKILL.md") }))
            .await;
        assert!(r.ok, "{}", Harness::text(&r));
        assert_eq!(Harness::text(&r), "1\tskill");
        let r = h
            .run(
                &h.read_file,
                json!({ "path": format!("{ro}/references/a.md") }),
            )
            .await;
        assert!(r.ok);
        let r = h.run(&h.list_dir, json!({ "path": ro })).await;
        assert!(r.ok, "{}", Harness::text(&r));
        assert!(Harness::text(&r).contains("SKILL.md"));
        assert!(Harness::text(&r).contains("references/"));
        assert!(!Harness::text(&r).contains(".env"));
        let r = h
            .run(&h.list_dir, json!({ "path": format!("{ro}/references") }))
            .await;
        assert!(r.ok);

        // Escapes, symlinks out, sensitive names.
        for path in [
            format!("{ro}/../ak-ro-nothing"),
            format!("{ro}/link.md"),
            format!("{ro}/.env"),
        ] {
            let r = h.run(&h.read_file, json!({ "path": path })).await;
            assert!(!r.ok, "{path}");
        }
        let r = h
            .run(&h.read_file, json!({ "path": format!("{ro}/link.md") }))
            .await;
        assert!(Harness::first_line(&r).starts_with("path_outside_root"));
        let r = h
            .run(&h.list_dir, json!({ "path": format!("{ro}/..") }))
            .await;
        assert!(!r.ok);

        // Writes and edits stay confined to the workspace.
        let r = h
            .run(
                &h.write_file,
                json!({ "path": format!("{ro}/x.md"), "content": "x" }),
            )
            .await;
        assert!(!r.ok);
        assert!(!std::path::Path::new(&format!("{ro}/x.md")).exists());
        let r = h
            .run(
                &h.edit_file,
                json!({ "path": format!("{ro}/SKILL.md"), "old_string": "skill", "new_string": "hacked" }),
            )
            .await;
        assert!(!r.ok);
        assert_eq!(
            std::fs::read_to_string(format!("{ro}/SKILL.md")).unwrap(),
            "skill\n"
        );

        // Without the grant the same path is refused.
        let plain = Harness::new(CodingLimits::default());
        let r = plain
            .run(
                &plain.read_file,
                json!({ "path": format!("{ro}/SKILL.md") }),
            )
            .await;
        assert!(!r.ok);
        std::fs::remove_file(&outside).ok();
        std::fs::remove_dir_all(&ro_base).ok();
        h.env.dispose().await;
        h.remove();
        plain.remove();
    }

    #[tokio::test]
    async fn read_numbers_lines_with_a_tab() {
        let h = Harness::new(CodingLimits::default());
        h.put("a.txt", b"alpha\nbeta\ngamma\n");
        let r = h.run(&h.read_file, json!({ "path": "a.txt" })).await;
        assert!(r.ok);
        assert_eq!(Harness::text(&r), "1\talpha\n2\tbeta\n3\tgamma");
        assert!(!r.truncated);
        let details = r.data.unwrap();
        assert_eq!(details["sha256"], json!(sha256(b"alpha\nbeta\ngamma\n")));
        assert_eq!(details["totalLines"], json!(3));
        assert_eq!(details["path"], json!("a.txt"));
        h.remove();
    }

    #[tokio::test]
    async fn read_offset_limit_and_continuation_notice() {
        let h = Harness::new(CodingLimits::default());
        h.put("a.txt", lines(10).as_bytes());
        let r = h
            .run(
                &h.read_file,
                json!({ "path": "a.txt", "offset": 3, "limit": 2 }),
            )
            .await;
        assert_eq!(
            Harness::text(&r),
            "3\tline 3\n4\tline 4\n[Showing lines 3-4 of 10. Use offset=5 to continue.]"
        );
        let tail = h
            .run(&h.read_file, json!({ "path": "a.txt", "offset": 9 }))
            .await;
        assert_eq!(Harness::text(&tail), "9\tline 9\n10\tline 10");
        h.remove();
    }

    #[tokio::test]
    async fn read_offset_past_end_fails() {
        let h = Harness::new(CodingLimits::default());
        h.put("a.txt", lines(3).as_bytes());
        let r = h
            .run(&h.read_file, json!({ "path": "a.txt", "offset": 4 }))
            .await;
        assert!(!r.ok);
        assert!(Harness::text(&r).contains("offset_out_of_range"));
        h.remove();
    }

    #[tokio::test]
    async fn read_stops_at_max_lines_with_notice() {
        let h = Harness::new(CodingLimits::default());
        h.put("big.txt", ["x"; 2500].join("\n").as_bytes());
        let r = h.run(&h.read_file, json!({ "path": "big.txt" })).await;
        assert!(r.ok);
        assert!(r.truncated);
        let text = Harness::text(&r);
        assert!(text.contains("2000\tx"));
        assert!(!text.contains("2001\tx"));
        assert!(text.ends_with("[Showing lines 1-2000 of 2500. Use offset=2001 to continue.]"));
        let next = h
            .run(&h.read_file, json!({ "path": "big.txt", "offset": 2001 }))
            .await;
        assert!(Harness::text(&next).contains("2500\tx"));
        assert!(!next.truncated);
        h.remove();
    }

    #[tokio::test]
    async fn read_cuts_at_byte_limit_on_line_boundary() {
        let h = Harness::new(CodingLimits::default());
        h.put(
            "wide.txt",
            lines(100)
                .lines()
                .map(|_| "y".repeat(1000))
                .collect::<Vec<_>>()
                .join("\n")
                .as_bytes(),
        );
        let r = h.run(&h.read_file, json!({ "path": "wide.txt" })).await;
        let text = Harness::text(&r);
        assert!(r.truncated);
        assert!(text.len() < 51_200 + 200);
        assert!(text.contains("50.0KB limit"));
        assert!(text.ends_with("to continue.]"));
        h.remove();
    }

    #[tokio::test]
    async fn read_refuses_line_over_byte_limit() {
        let h = Harness::new(CodingLimits::default());
        h.put("one.txt", "z".repeat(60_000).as_bytes());
        let r = h.run(&h.read_file, json!({ "path": "one.txt" })).await;
        assert!(!r.ok);
        assert!(Harness::text(&r).contains("line_too_long"));
        h.remove();
    }

    #[tokio::test]
    async fn read_refuses_binary_missing_directory_and_oversized() {
        let h = Harness::new(CodingLimits {
            read_max_file_bytes: 100,
            ..CodingLimits::default()
        });
        h.put("b.bin", &[1, 2, 0, 3, 4]);
        let r = h.run(&h.read_file, json!({ "path": "b.bin" })).await;
        assert!(!r.ok);
        assert!(Harness::text(&r).contains("binary_file"));
        assert!(Harness::text(&r).contains("b.bin looks binary (5B); not shown"));
        let missing = h.run(&h.read_file, json!({ "path": "nope.txt" })).await;
        assert!(!missing.ok);
        assert_eq!(
            Harness::first_line(&missing),
            "not_found: nope.txt does not exist"
        );
        h.put("dir/x.txt", b"x");
        let dir = h.run(&h.read_file, json!({ "path": "dir" })).await;
        assert!(Harness::text(&dir).contains("not_a_file"));
        h.put("huge.txt", &[b'q'; 101]);
        let huge = h.run(&h.read_file, json!({ "path": "huge.txt" })).await;
        assert!(Harness::text(&huge).contains("file_too_large"));
        h.remove();
    }

    #[tokio::test]
    async fn read_empty_file_and_bad_arguments() {
        let h = Harness::new(CodingLimits::default());
        h.put("e.txt", b"");
        let empty = h.run(&h.read_file, json!({ "path": "e.txt" })).await;
        assert_eq!(Harness::text(&empty), "(empty file)");
        let bad = h
            .run(&h.read_file, json!({ "path": "e.txt", "offset": 0 }))
            .await;
        assert!(!bad.ok);
        assert!(Harness::text(&bad).contains("invalid_arguments"));
        let nul = h.run(&h.read_file, Value::Null).await;
        assert!(!nul.ok);
        let both = h
            .run(&h.read_file, json!({ "path": "e.txt", "paths": ["e.txt"] }))
            .await;
        assert!(!both.ok);
        assert!(Harness::text(&both).contains("pass \"file_path\" with the one file to read"));
        let none = h.run(&h.read_file, json!({})).await;
        assert!(!none.ok);
        let dup = h
            .run(&h.read_file, json!({ "paths": ["e.txt", "e.txt"] }))
            .await;
        assert!(!dup.ok);
        assert!(Harness::text(&dup).contains("\"paths\" must be unique"));
        h.remove();
    }

    #[tokio::test]
    async fn read_paths_reports_missing_file_inline() {
        let h = Harness::new(CodingLimits::default());
        h.put("a.txt", b"alpha\n");
        h.put("b.txt", b"beta\n");
        let r = h
            .run(
                &h.read_file,
                json!({ "paths": ["a.txt", "nope.txt", "b.txt"] }),
            )
            .await;
        assert!(r.ok);
        let text = Harness::text(&r);
        assert!(text.contains("==> a.txt <==\n1\talpha"));
        assert!(text.contains("==> nope.txt <==\nnot_found"));
        assert!(text.contains("==> b.txt <==\n1\tbeta"));
        assert_eq!(Harness::summary(&r), "read 2 of 3 files");
        let all = h
            .run(&h.read_file, json!({ "paths": ["x.txt", "y.txt"] }))
            .await;
        assert!(!all.ok);
        h.remove();
    }

    #[tokio::test]
    async fn read_invalid_utf8_warns() {
        let h = Harness::new(CodingLimits::default());
        h.put("bad.txt", &[0x68, 0x69, 0xff, 0x0a]);
        let r = h.run(&h.read_file, json!({ "path": "bad.txt" })).await;
        assert!(r.ok);
        assert!(r.warnings.contains(&INVALID_UTF8_WARNING.to_owned()));
        assert_eq!(r.data.unwrap()["encoding"], json!("invalid-utf8"));
        h.remove();
    }

    #[tokio::test]
    async fn write_creates_parents_and_reports_sha256() {
        let h = Harness::new(CodingLimits::default());
        let r = h
            .run(
                &h.write_file,
                json!({ "path": "a/b/c.txt", "content": "hi\n" }),
            )
            .await;
        assert!(r.ok);
        assert_eq!(h.contents("a/b/c.txt"), b"hi\n");
        let text = Harness::text(&r);
        assert!(text.contains(&format!("sha256: {}", sha256(b"hi\n"))));
        assert!(text.starts_with("Created a/b/c.txt (3 bytes)"));
        assert_eq!(Harness::summary(&r), "created a/b/c.txt");
        let again = h
            .run(
                &h.write_file,
                json!({
                    "path": "a/b/c.txt",
                    "content": "yo\n",
                    "expectedSha256": sha256(b"hi\n"),
                }),
            )
            .await;
        assert!(again.ok);
        assert!(Harness::text(&again).starts_with("Overwrote a/b/c.txt"));
        assert_eq!(h.contents("a/b/c.txt"), b"yo\n");
        h.remove();
    }

    #[tokio::test]
    async fn write_without_encoding_preserves_markup_and_entity_text_verbatim() {
        let h = Harness::new(CodingLimits::default());
        let source = "<tool_call> &lt;literal&gt; Ž";
        let result = h
            .run(
                &h.write_file,
                json!({"path":"literal.txt","content":source}),
            )
            .await;
        assert!(result.ok, "{}", Harness::text(&result));
        assert_eq!(h.contents("literal.txt"), source.as_bytes());
        h.remove();
    }

    #[tokio::test]
    async fn direct_write_refuses_transport_that_was_not_normalized() {
        let h = Harness::new(CodingLimits::default());
        let result = h
            .run(
                &h.write_file,
                json!({
                    "path":"literal.txt",
                    "content":"&lt;literal&gt;",
                    "content_encoding":"angle-escape-v1"
                }),
            )
            .await;
        assert!(!result.ok);
        assert!(Harness::text(&result).contains("content_encoding was not normalized"));
        assert!(!h.root.join("literal.txt").exists());
        h.remove();
    }

    #[tokio::test]
    async fn write_overwrite_requires_prior_read() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"old\n");
        let r = h
            .run(
                &h.write_file,
                json!({ "path": "f.txt", "content": "new\n" }),
            )
            .await;
        assert!(!r.ok);
        assert_eq!(
            Harness::first_line(&r),
            "file_not_read: f.txt already exists. Read it before overwriting it."
        );
        // A full read in the same session authorises the overwrite.
        let read = h
            .read_file_with(json!({ "path": "f.txt" }), Some(&h.chat))
            .await;
        assert!(read.ok);
        let ok = h
            .run(
                &h.write_file,
                json!({ "path": "f.txt", "content": "new\n" }),
            )
            .await;
        assert!(ok.ok);
        assert_eq!(h.contents("f.txt"), b"new\n");
        h.remove();
    }

    #[tokio::test]
    async fn write_needs_a_full_read_not_a_partial_one() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"1\n2\n3\n");
        let partial = h
            .read_file_with(json!({ "path": "f.txt", "offset": 2 }), Some(&h.chat))
            .await;
        assert!(partial.ok);
        let r = h
            .run(
                &h.write_file,
                json!({ "path": "f.txt", "content": "new\n" }),
            )
            .await;
        assert!(!r.ok);
        assert_eq!(
            Harness::first_line(&r),
            "file_not_read: f.txt already exists and you only read part of it. \
             Read the whole file (no offset or limit, nothing truncated) before \
             overwriting it."
        );
        h.remove();
    }

    const STUB: &str = "[unchanged since call 0123abcd (turn 4) · 3 lines · sha256 ";

    /// The live read the host derives from a persisted, complete result.
    fn live_read(result: &ToolResult) -> Value {
        let details = result.data.as_ref().unwrap();
        assert_eq!(details["complete"], json!(true), "{details}");
        json!({
            "path": details["canonicalPath"],
            "offset": details["offset"],
            "limit": details["limit"],
            "sha256": details["sha256"],
            "lines": details["lines"],
            "messageId": "msg_0000000000000000000000000123abcd",
            "turn": 4,
        })
    }

    #[tokio::test]
    async fn a_live_unchanged_read_is_a_stub() {
        let h = Harness::new(CodingLimits::default());
        h.put("s.txt", b"a\nb\nc\n");
        let input = json!({ "file_path": "s.txt" });
        let first = h.read_as(input.clone(), vec![]).await;
        assert_eq!(Harness::text(&first), "1\ta\n2\tb\n3\tc");
        // The same run, a retry or a resume never lists its own result.
        let unlisted = h.read_as(input.clone(), vec![]).await;
        assert_eq!(Harness::text(&unlisted), "1\ta\n2\tb\n3\tc");
        let live = live_read(&first);
        let text = Harness::text(&h.read_as(input.clone(), vec![live.clone()]).await);
        assert!(text.starts_with(STUB), "{text}");
        assert!(text.ends_with("…]"), "{text}");
        // A range the view does not show is not covered by the stub.
        let other = h
            .read_as(
                json!({ "file_path": "s.txt", "offset": 2 }),
                vec![live.clone()],
            )
            .await;
        assert_eq!(Harness::text(&other), "2\tb\n3\tc");
        let forced = h
            .read_as(json!({ "file_path": "s.txt", "force": true }), vec![live])
            .await;
        assert_eq!(Harness::text(&forced), "1\ta\n2\tb\n3\tc");
        h.remove();
    }

    #[tokio::test]
    async fn a_stub_result_is_not_complete() {
        let h = Harness::new(CodingLimits::default());
        h.put("t.txt", b"a\nb\n");
        let input = json!({ "file_path": "t.txt" });
        let first = h.read_as(input.clone(), vec![]).await;
        let stub = h.read_as(input, vec![live_read(&first)]).await;
        assert_eq!(stub.data.as_ref().unwrap()["complete"], json!(false));
        h.remove();
    }

    #[tokio::test]
    async fn a_changed_file_is_read_again() {
        let h = Harness::new(CodingLimits::default());
        h.put("e.txt", b"a\nb\n");
        let input = json!({ "file_path": "e.txt" });
        let live = live_read(&h.read_as(input.clone(), vec![]).await);
        h.put("e.txt", b"x\ny\n");
        let after = h.read_as(input, vec![live]).await;
        assert_eq!(Harness::text(&after), "1\tx\n2\ty");
        h.remove();
    }

    #[tokio::test]
    async fn parallel_reads_without_a_live_set_both_return_text() {
        let h = Harness::new(CodingLimits::default());
        h.put("p.txt", b"a\nb\n");
        let input = json!({ "file_path": "p.txt" });
        let (one, two) = tokio::join!(
            h.read_as(input.clone(), vec![]),
            h.read_as(input.clone(), vec![])
        );
        assert_eq!(Harness::text(&one), "1\ta\n2\tb");
        assert_eq!(Harness::text(&two), "1\ta\n2\tb");
        h.remove();
    }

    #[tokio::test]
    async fn a_cut_read_is_not_complete() {
        let h = Harness::new(CodingLimits::default());
        let body = (1..=3000).map(|n| format!("l{n}\n")).collect::<String>();
        h.put("big.txt", body.as_bytes());
        let cut = h.read_as(json!({ "file_path": "big.txt" }), vec![]).await;
        assert_eq!(cut.data.as_ref().unwrap()["complete"], json!(false));
        let ranged = h
            .read_as(json!({ "file_path": "big.txt", "limit": 5 }), vec![])
            .await;
        assert_eq!(ranged.data.as_ref().unwrap()["complete"], json!(true));
        h.remove();
    }

    #[tokio::test]
    async fn a_read_shown_as_a_preview_is_not_complete() {
        let h = Harness::new(CodingLimits::default());
        h.put("a.txt", b"one\ntwo\nthree\n");
        h.put("b.txt", b"four\nfive\n");
        let mut metadata = Map::new();
        metadata.insert(agentkit_core::OUTPUT_STORE_METADATA_KEY.into(), true.into());
        metadata.insert(
            agentkit_core::OUTPUT_INLINE_LIMIT_METADATA_KEY.into(),
            8.into(),
        );
        let single = h
            .read_meta(json!({ "file_path": "a.txt" }), metadata.clone())
            .await;
        assert_eq!(single.data.as_ref().unwrap()["complete"], json!(false));
        let many = h
            .read_meta(json!({ "paths": ["a.txt", "b.txt"] }), metadata)
            .await;
        let files = many.data.as_ref().unwrap()["files"]
            .as_array()
            .unwrap()
            .clone();
        assert!(files.iter().all(|file| file["complete"] == json!(false)));
        h.remove();
    }

    #[tokio::test]
    async fn write_other_chat_is_not_authorised() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"old\n");
        let read = h.read_file_with(json!({ "path": "f.txt" }), None).await;
        assert!(read.ok);
        let r = h
            .run(
                &h.write_file,
                json!({ "path": "f.txt", "content": "new\n" }),
            )
            .await;
        assert!(!r.ok);
        assert!(Harness::text(&r).starts_with("file_not_read"));
        h.remove();
    }

    #[tokio::test]
    async fn write_refuses_stale_hash_and_missing_expected() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"v1\n");
        let read = h
            .read_file_with(json!({ "path": "f.txt" }), Some(&h.chat))
            .await;
        assert!(read.ok);
        // External modification after the read: the ledger hash is stale.
        h.put("f.txt", b"tampered\n");
        let stale = h
            .run(
                &h.write_file,
                json!({ "path": "f.txt", "content": "new\n" }),
            )
            .await;
        assert!(!stale.ok);
        assert_eq!(
            Harness::first_line(&stale),
            "file_changed: f.txt changed since this session last read it \
             (another session or an external editor modified it). Read it \
             again and redo the edit."
        );
        // An explicit expected version for a file that is gone.
        std::fs::remove_file(h.root.join("g.txt")).ok();
        let gone = h
            .run(
                &h.write_file,
                json!({
                    "path": "g.txt",
                    "content": "x\n",
                    "expectedSha256": sha256(b"whatever\n"),
                }),
            )
            .await;
        assert!(!gone.ok);
        assert!(Harness::text(&gone).starts_with("file_changed"));
        h.remove();
    }

    #[tokio::test]
    async fn write_identical_content_succeeds_unchanged() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"same\n");
        let read = h
            .read_file_with(json!({ "path": "f.txt" }), Some(&h.chat))
            .await;
        assert!(read.ok);
        let r = h
            .run(
                &h.write_file,
                json!({ "path": "f.txt", "content": "same\n" }),
            )
            .await;
        assert!(r.ok);
        assert!(Harness::text(&r).starts_with("Overwrote f.txt (5 bytes)"));
        assert_eq!(h.contents("f.txt"), b"same\n");
        h.remove();
    }

    #[tokio::test]
    async fn write_refuses_bad_paths_and_content() {
        let h = Harness::new(CodingLimits {
            write_max_bytes: 10,
            ..CodingLimits::default()
        });
        let outside = h
            .run(
                &h.write_file,
                json!({ "path": "../esc.txt", "content": "x" }),
            )
            .await;
        assert!(Harness::text(&outside).contains("path_outside_root"));
        assert!(!h.root.join("..").join("esc.txt").exists());
        let git = h
            .run(
                &h.write_file,
                json!({ "path": ".git/HEAD", "content": "x" }),
            )
            .await;
        assert!(Harness::text(&git).contains("path_git_write"));
        let env_file = h
            .run(&h.write_file, json!({ "path": ".env", "content": "x" }))
            .await;
        assert!(Harness::text(&env_file).contains("path_sensitive"));
        let big = h
            .run(
                &h.write_file,
                json!({ "path": "big.txt", "content": "x".repeat(11) }),
            )
            .await;
        assert!(
            Harness::text(&big).contains("content_too_large: content is 11 bytes; the limit is 10")
        );
        let not_string = h
            .run(&h.write_file, json!({ "path": "n.txt", "content": 5 }))
            .await;
        assert_eq!(
            Harness::first_line(&not_string),
            "invalid_arguments: \"content\" must be a string"
        );
        let bad_sha = h
            .run(
                &h.write_file,
                json!({ "path": "n.txt", "content": "x", "expectedSha256": "zz" }),
            )
            .await;
        assert!(Harness::text(&bad_sha).contains("\"expectedSha256\" must be 64 hex characters"));
        h.remove();
    }

    #[tokio::test]
    async fn write_over_directory_fails_cleanly() {
        let h = Harness::new(CodingLimits::default());
        h.put("d/x.txt", b"x");
        let r = h
            .run(&h.write_file, json!({ "path": "d", "content": "x" }))
            .await;
        assert!(!r.ok);
        h.remove();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn write_create_race_reports_created_elsewhere() {
        // A raw writer slips in between `read_existing` seeing no file and
        // `create_if_absent` linking the temp file: the link fails EEXIST.
        // DETERMINISTIC via the fs_util create/link seam: the tool is
        // PAUSED exactly between the temp write and `link()`, the rival
        // file is planted inside that window, and only then is the link
        // released. No polling, no retry loop, no runner-load dependence.
        let h = Harness::new(CodingLimits::default());
        let name = "race.txt";
        let target = h.root.join(name);
        crate::fs_util::clear_temp_hooks();
        let (temp_seen_tx, temp_seen_rx) = std::sync::mpsc::channel::<()>();
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel::<()>();
        // `Receiver` is Send but not Sync; the hook trait demands Sync, so
        // the recv side is parked behind a mutex the test never contends.
        let proceed_rx = std::sync::Arc::new(std::sync::Mutex::new(proceed_rx));
        let proceed_gate = std::sync::Arc::clone(&proceed_rx);
        crate::fs_util::on_temp_written(".race.txt.", move |_temp| {
            let _ = temp_seen_tx.send(());
            // Hold the link until the rival file exists on disk.
            let _ = proceed_gate.lock().unwrap().recv();
        });
        let tool = Arc::clone(&h.write_file);
        let chat = h.chat.clone();
        let content = json!({ "path": name, "content": "A\n" });
        let execution = tokio::spawn(async move {
            let context = ToolContext {
                suspension: None,
                run_id: "run-race".to_owned(),
                tool_call_id: None,
                attempt_id: None,
                chat_id: Some(chat),
                scope_id: None,
                user_id: None,
                bindings: vec![],
                limits: Default::default(),
                cancellation: CancellationToken::new(),
                dispatch_guard: None,
                metadata: Default::default(),
            };
            tool.execute(context, content).await.unwrap()
        });
        temp_seen_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("create_if_absent reached the link seam");
        // The rival write is sequenced INTO the window, not raced against it.
        tokio::fs::write(&target, b"B\n").await.unwrap();
        proceed_tx.send(()).unwrap();
        let result = execution.await.unwrap();
        crate::fs_util::clear_temp_hooks();
        assert!(!result.ok);
        let text = Harness::text(&result);
        // `failure()` renders `code: message` first, then Why/Next lines.
        let expected = format!(
            "file_changed: {name} was created by someone else while writing it. \
             Read it, then edit or overwrite it."
        );
        assert_eq!(text.lines().next().unwrap(), expected);
        // The rival's bytes survive; the failed attempt leaves only its
        // (removed) temp behind.
        assert_eq!(h.contents(name), b"B\n");
        h.remove();
    }

    #[tokio::test]
    async fn write_aborted_signal_leaves_file_untouched() {
        let h = Harness::new(CodingLimits::default());
        h.put("ab.txt", b"keep\n");
        let token = CancellationToken::new();
        token.cancel();
        let r = h
            .run_with(
                &h.write_file,
                json!({ "path": "ab.txt", "content": "lost" }),
                Some(&h.chat),
                token,
            )
            .await;
        assert!(!r.ok);
        assert!(Harness::text(&r).contains("aborted"));
        assert_eq!(h.contents("ab.txt"), b"keep\n");
        h.remove();
    }

    #[tokio::test]
    async fn edit_single_returns_diff_and_new_sha256() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"one\ntwo\nthree\n");
        let r = h
            .run(
                &h.edit_file,
                json!({
                    "path": "f.txt",
                    "edits": [{ "oldText": "two", "newText": "TWO" }],
                }),
            )
            .await;
        assert!(r.ok);
        assert_eq!(h.contents("f.txt"), b"one\nTWO\nthree\n");
        let text = Harness::text(&r);
        assert!(text.starts_with("Edited f.txt (1 edit, +1 -1)"));
        assert!(text.contains(&format!("sha256: {}", sha256(b"one\nTWO\nthree\n"))));
        assert!(text.contains("--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@"));
        assert!(text.contains("\n one\n-two\n+TWO\n three"));
        assert_eq!(Harness::summary(&r), "edited f.txt (+1 -1)");
        h.remove();
    }

    #[tokio::test]
    async fn edit_patch_matches_whole_lines_and_leaves_file_on_failure() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"prefixfoo\r\nkeep\r\n");
        let bad = h
            .run(
                &h.edit_file,
                json!({ "file_path": "f.txt", "patch": "@@\n-foo\n+bar\n" }),
            )
            .await;
        assert!(!bad.ok);
        assert!(Harness::text(&bad).contains("Invalid Context"));
        assert_eq!(h.contents("f.txt"), b"prefixfoo\r\nkeep\r\n");
        let good = h
            .run(
                &h.edit_file,
                json!({ "file_path": "f.txt", "patch": "@@\n-prefixfoo\n+bar\n+baz\n keep\n" }),
            )
            .await;
        assert!(good.ok, "{}", Harness::text(&good));
        assert_eq!(h.contents("f.txt"), b"bar\r\nbaz\r\nkeep\r\n");
        h.remove();
    }

    #[tokio::test]
    async fn edit_patch_refuses_mixed_forms_and_foreign_envelopes() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"a\n");
        for input in [
            json!({ "file_path": "f.txt", "patch": "@@\n-a\n+b\n", "old_string": "a" }),
            json!({ "file_path": "f.txt", "patch": "*** Begin Patch\n*** Update File: g.txt\n@@\n-a\n+b\n*** End Patch" }),
            json!({ "file_path": "f.txt", "patch": "*** Begin Patch\n*** Delete File: f.txt\n*** End Patch" }),
        ] {
            assert!(!h.run(&h.edit_file, input).await.ok);
        }
        let ok = h
            .run(
                &h.edit_file,
                json!({ "file_path": "f.txt", "patch": "*** Begin Patch\n*** Update File: f.txt\n@@\n-a\n+b\n*** End Patch" }),
            )
            .await;
        assert!(ok.ok, "{}", Harness::text(&ok));
        assert_eq!(h.contents("f.txt"), b"b\n");
        h.remove();
    }

    #[tokio::test]
    async fn edit_flat_old_and_new_string_replace_one_unique_match() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"one\ntwo\nthree\n");
        let r = h
            .run(
                &h.edit_file,
                json!({ "file_path": "f.txt", "old_string": "two", "new_string": "TWO" }),
            )
            .await;
        assert!(r.ok, "{}", Harness::text(&r));
        assert_eq!(h.contents("f.txt"), b"one\nTWO\nthree\n");
        // The old names map onto the same call.
        let old_names = h
            .run(
                &h.edit_file,
                json!({ "path": "f.txt", "oldText": "TWO", "newText": "two" }),
            )
            .await;
        assert!(old_names.ok, "{}", Harness::text(&old_names));
        assert_eq!(h.contents("f.txt"), b"one\ntwo\nthree\n");
        assert!(
            old_names
                .warnings
                .iter()
                .any(|warning| warning.contains("path->file_path"))
        );
        h.remove();
    }

    #[tokio::test]
    async fn edit_flat_ambiguous_match_points_at_replace_all() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"x\nx\n");
        let r = h
            .run(
                &h.edit_file,
                json!({ "file_path": "f.txt", "old_string": "x", "new_string": "y" }),
            )
            .await;
        assert!(!r.ok);
        let text = Harness::text(&r);
        assert!(text.contains("edit_ambiguous"), "{text}");
        assert!(text.contains("old_string must be unique"), "{text}");
        assert!(text.contains("replace_all"), "{text}");
        assert_eq!(h.contents("f.txt"), b"x\nx\n");
        h.remove();
    }

    #[tokio::test]
    async fn edit_replace_all_changes_every_occurrence_and_keeps_line_endings() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"a x\r\nb x\r\nc\r\n");
        let r = h
            .run(
                &h.edit_file,
                json!({
                    "file_path": "f.txt",
                    "old_string": "x",
                    "new_string": "yy",
                    "replace_all": true,
                }),
            )
            .await;
        assert!(r.ok, "{}", Harness::text(&r));
        assert_eq!(h.contents("f.txt"), b"a yy\r\nb yy\r\nc\r\n");
        let missing = h
            .run(
                &h.edit_file,
                json!({
                    "file_path": "f.txt",
                    "old_string": "absent",
                    "new_string": "z",
                    "replace_all": true,
                }),
            )
            .await;
        assert!(!missing.ok);
        assert!(Harness::text(&missing).contains("edit_no_match"));
        h.remove();
    }

    #[tokio::test]
    async fn edit_flat_rejects_empty_old_string_and_mixed_forms() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"a\n");
        let empty = h
            .run(
                &h.edit_file,
                json!({ "file_path": "f.txt", "old_string": "", "new_string": "b" }),
            )
            .await;
        assert!(Harness::text(&empty).contains("edit_empty_old_text"));
        let mixed = h
            .run(
                &h.edit_file,
                json!({
                    "file_path": "f.txt",
                    "old_string": "a",
                    "new_string": "b",
                    "edits": [{ "oldText": "a", "newText": "b" }],
                }),
            )
            .await;
        assert!(Harness::text(&mixed).contains("one replacement per call"));
        assert_eq!(h.contents("f.txt"), b"a\n");
        h.remove();
    }

    #[tokio::test]
    async fn edit_insert_adds_text_after_a_line_and_refuses_mixed_forms() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"one\ntwo\n");
        let r = h
            .run(
                &h.edit_file,
                json!({ "file_path": "f.txt", "insert_line": 1, "insert_text": "1.5" }),
            )
            .await;
        assert!(r.ok, "{}", Harness::text(&r));
        assert_eq!(h.contents("f.txt"), b"one\n1.5\ntwo\n");
        let beyond = h
            .run(
                &h.edit_file,
                json!({ "file_path": "f.txt", "insert_line": 9, "insert_text": "x" }),
            )
            .await;
        assert!(Harness::text(&beyond).contains("edit_insert_out_of_range"));
        let mixed = h
            .run(
                &h.edit_file,
                json!({
                    "file_path": "f.txt",
                    "insert_line": 0,
                    "insert_text": "x",
                    "old_string": "one",
                    "new_string": "ONE",
                }),
            )
            .await;
        assert!(
            Harness::text(&mixed).contains("not both"),
            "{}",
            Harness::text(&mixed)
        );
        let no_line = h
            .run(
                &h.edit_file,
                json!({ "file_path": "f.txt", "insert_text": "x" }),
            )
            .await;
        assert!(Harness::text(&no_line).contains("edit_insert_pair"));
        assert_eq!(h.contents("f.txt"), b"one\n1.5\ntwo\n");
        h.remove();
    }

    #[tokio::test]
    async fn write_over_an_unread_file_does_not_need_a_model_supplied_hash() {
        // The check behind expectedSha256 stays: the session ledger refuses an
        // overwrite of a file this session never read.
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"old\n");
        let r = h
            .run(
                &h.write_file,
                json!({ "file_path": "f.txt", "content": "new\n" }),
            )
            .await;
        assert!(!r.ok);
        assert!(Harness::text(&r).contains("file_not_read"));
        assert_eq!(h.contents("f.txt"), b"old\n");
        h.remove();
    }

    #[tokio::test]
    async fn edit_multiple_disjoint_match_the_original() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"a\nb\nc\nd\n");
        let r = h
            .run(
                &h.edit_file,
                json!({
                    "path": "f.txt",
                    "edits": [
                        { "oldText": "a", "newText": "b-new" },
                        { "oldText": "d", "newText": "a" },
                    ],
                }),
            )
            .await;
        assert!(r.ok);
        assert_eq!(h.contents("f.txt"), b"b-new\nb\nc\na\n");
        assert!(Harness::text(&r).starts_with("Edited f.txt (2 edits, "));
        h.remove();
    }

    #[tokio::test]
    async fn edit_no_match_and_ambiguous_are_refused() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"hello\n");
        let miss = h
            .run(
                &h.edit_file,
                json!({
                    "path": "f.txt",
                    "edits": [{ "oldText": "absent", "newText": "x" }],
                }),
            )
            .await;
        assert!(!miss.ok);
        assert!(Harness::text(&miss).contains("edit_no_match"));
        assert_eq!(h.contents("f.txt"), b"hello\n");

        h.put("x.txt", b"x = 1\nx = 1\n");
        let ambiguous = h
            .run(
                &h.edit_file,
                json!({
                    "path": "x.txt",
                    "edits": [{ "oldText": "x = 1", "newText": "x = 2" }],
                }),
            )
            .await;
        assert!(!ambiguous.ok);
        assert!(Harness::text(&ambiguous).contains("edit_ambiguous"));
        assert_eq!(h.contents("x.txt"), b"x = 1\nx = 1\n");
        h.remove();
    }

    #[tokio::test]
    async fn edit_refuses_stale_base() {
        let h = Harness::new(CodingLimits::default());
        h.put("f.txt", b"v1\n");
        let bad = h
            .run(
                &h.edit_file,
                json!({
                    "path": "f.txt",
                    "expectedSha256": sha256(b"something else"),
                    "edits": [{ "oldText": "v1", "newText": "v2" }],
                }),
            )
            .await;
        assert!(!bad.ok);
        assert!(Harness::text(&bad).starts_with("file_changed"));
        assert_eq!(h.contents("f.txt"), b"v1\n");
        let good = h
            .run(
                &h.edit_file,
                json!({
                    "path": "f.txt",
                    "expectedSha256": sha256(b"v1\n"),
                    "edits": [{ "oldText": "v1", "newText": "v2" }],
                }),
            )
            .await;
        assert!(good.ok);
        assert_eq!(h.contents("f.txt"), b"v2\n");

        // Ledger-backed staleness: read, external edit, then the edit fails.
        h.put("g.txt", b"one\n");
        let read = h
            .read_file_with(json!({ "path": "g.txt" }), Some(&h.chat))
            .await;
        assert!(read.ok);
        let read_sha = read.data.as_ref().unwrap()["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let ok = h
            .run(
                &h.edit_file,
                json!({
                    "path": "g.txt",
                    "edits": [{ "oldText": "one", "newText": "ONE" }],
                    "expectedSha256": read_sha,
                }),
            )
            .await;
        assert!(ok.ok);
        let stale = h
            .run(
                &h.edit_file,
                json!({
                    "path": "g.txt",
                    "edits": [{ "oldText": "ONE", "newText": "uno" }],
                    "expectedSha256": read_sha,
                }),
            )
            .await;
        assert!(!stale.ok);
        assert!(Harness::text(&stale).contains("file_changed"));
        h.remove();
    }

    #[tokio::test]
    async fn edit_refuses_missing_binary_sensitive_and_malformed() {
        let h = Harness::new(CodingLimits::default());
        let edits = json!([{ "oldText": "a", "newText": "b" }]);
        let missing = h
            .run(&h.edit_file, json!({ "path": "nope.txt", "edits": edits }))
            .await;
        assert!(Harness::text(&missing).contains("not_found"));
        h.put("x.bin", b"a\0b");
        let binary = h
            .run(&h.edit_file, json!({ "path": "x.bin", "edits": edits }))
            .await;
        assert_eq!(
            Harness::first_line(&binary),
            "binary_file: x.bin looks binary; not edited"
        );
        h.put(".env", b"a");
        let sensitive = h
            .run(&h.edit_file, json!({ "path": ".env", "edits": edits }))
            .await;
        assert!(Harness::text(&sensitive).contains("path_sensitive"));
        assert_eq!(h.contents(".env"), b"a");
        h.put("f.txt", b"a");
        let empty_edits = h
            .run(&h.edit_file, json!({ "path": "f.txt", "edits": [] }))
            .await;
        assert_eq!(
            Harness::first_line(&empty_edits),
            "invalid_arguments: \"edits\" must be an array of 1..50 {oldText,newText}"
        );
        let malformed = h
            .run(
                &h.edit_file,
                json!({ "path": "f.txt", "edits": [{ "oldText": 1 }] }),
            )
            .await;
        assert!(Harness::text(&malformed).contains("edits[0] needs string oldText and newText"));
        let outside = h
            .run(
                &h.edit_file,
                json!({ "path": "../outside.txt", "edits": edits }),
            )
            .await;
        assert!(Harness::text(&outside).contains("path_outside_root"));
        h.remove();
    }

    #[tokio::test]
    async fn edit_aborted_signal_leaves_file_untouched() {
        let h = Harness::new(CodingLimits::default());
        h.put("ab.txt", b"keep\n");
        let token = CancellationToken::new();
        token.cancel();
        let r = h
            .run_with(
                &h.edit_file,
                json!({
                    "path": "ab.txt",
                    "edits": [{ "oldText": "keep", "newText": "lost" }],
                }),
                Some(&h.chat),
                token,
            )
            .await;
        assert!(!r.ok);
        assert!(Harness::text(&r).contains("aborted"));
        assert_eq!(h.contents("ab.txt"), b"keep\n");
        h.remove();
    }

    #[tokio::test]
    async fn list_dir_marks_hides_and_caps() {
        let h = Harness::new(CodingLimits {
            list_max_entries: 3,
            ..CodingLimits::default()
        });
        h.put("a/x.txt", b"x");
        h.put("b.txt", b"b");
        h.put("c.txt", b"c");
        h.put("d.txt", b"d");
        h.put(".env", b"A=1");
        let r = h.run(&h.list_dir, json!({})).await;
        assert!(r.ok);
        assert_eq!(
            Harness::text(&r),
            "a/\nb.txt\nc.txt\n[1 more entries not shown]\n\
             [1 sensitive entries hidden]"
        );
        assert!(r.truncated);
        assert_eq!(Harness::summary(&r), "listed . (3 entries)");
        let sub = h.run(&h.list_dir, json!({ "path": "a" })).await;
        assert_eq!(Harness::text(&sub), "x.txt");
        std::fs::create_dir(h.root.join("empty")).unwrap();
        let empty = h.run(&h.list_dir, json!({ "path": "empty" })).await;
        assert_eq!(Harness::text(&empty), "(empty directory)");
        let missing = h.run(&h.list_dir, json!({ "path": "nope" })).await;
        assert_eq!(
            Harness::first_line(&missing),
            "not_found: nope does not exist"
        );
        let not_dir = h.run(&h.list_dir, json!({ "path": "b.txt" })).await;
        assert_eq!(
            Harness::first_line(&not_dir),
            "not_a_directory: b.txt is not a directory"
        );
        h.remove();
    }

    #[tokio::test]
    async fn list_dir_reads_a_blank_path_as_the_workspace_root() {
        let h = Harness::new(CodingLimits::default());
        h.put("b.txt", b"b");
        for path in ["", "  "] {
            let r = h.run(&h.list_dir, json!({ "path": path })).await;
            assert!(r.ok, "{path:?}: {}", Harness::text(&r));
            assert_eq!(Harness::text(&r), "b.txt");
            assert_eq!(Harness::summary(&r), "listed . (1 entries)");
        }
        h.remove();
    }

    #[tokio::test]
    async fn list_dir_orders_by_utf16_code_units_like_js() {
        // JS `<` orders by UTF-16 code units: z(0x007A) < 😀(0xD83D..) <
        // \u{e000}(0xE000). UTF-8 byte order would flip the last two and
        // change which entries survive the list_max_entries cap.
        let h = Harness::new(CodingLimits {
            list_max_entries: 2,
            ..CodingLimits::default()
        });
        h.put("\u{e000}.txt", b"pua");
        h.put("\u{1f600}.txt", b"emoji");
        h.put("z.txt", b"z");
        let r = h.run(&h.list_dir, json!({})).await;
        assert!(r.ok);
        assert_eq!(
            Harness::text(&r),
            "z.txt\n\u{1f600}.txt\n[1 more entries not shown]"
        );
        h.remove();
    }

    #[tokio::test]
    async fn list_dir_stops_reading_huge_directories() {
        let h = Harness::new(CodingLimits {
            list_max_entries: 2,
            ..CodingLimits::default()
        });
        for i in 0..(2 + LIST_COLLECT_SLACK + 50) {
            h.put(&format!("f{i:05}.txt"), b"x");
        }
        let r = h.run(&h.list_dir, json!({})).await;
        assert!(r.ok);
        let text = Harness::text(&r);
        assert!(
            text.contains(&format!(
                "[directory has more entries; only the first {} were read]",
                2 + LIST_COLLECT_SLACK
            )),
            "{text}"
        );
        assert!(r.truncated);
        h.remove();
    }
}
