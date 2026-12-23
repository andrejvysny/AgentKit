//! `sandbox_glob` and `sandbox_grep` (ADR 0055 §2): read tools over the
//! guest's ripgrep. They pass no ledger and take no lease, and run in every
//! mode, Plan included. No argument becomes a ripgrep flag: the workspace
//! service and the guest build a fixed argv from typed fields. Paths come
//! back below the guest root and are shown absolute, so they feed straight
//! into the read and edit tools.

use agentkit_core::{ToolContext, ToolLimits, ToolResult};
use agentkit_workspaces::{
    FIND_MAX_RESULTS, FileRef, FindFiles, FoundFiles, SEARCH_CONTEXT_MAX, SearchFiles, SearchMode,
    SearchOutput, SearchStatus,
};
use serde_json::{Map, Value, json};

use crate::defs::{MODEL_MAX_LINES, READ_MAX_BYTES, SEARCH_OFFSET_MAX};
use crate::envelope::{Refusal, failed, ok};
use crate::paths::{guest_path, root_path};
use crate::read_tools::{refused, target};
use crate::tool::Staged;

fn invalid(message: impl Into<String>) -> Refusal {
    Refusal::new("invalid_arguments", message)
}

fn pattern_arg(input: &Value) -> Result<&str, Refusal> {
    input["pattern"]
        .as_str()
        .filter(|pattern| !pattern.is_empty())
        .ok_or_else(|| invalid("pattern must be a non-empty string"))
}

fn flag(input: &Value, name: &str, default: bool) -> Result<bool, Refusal> {
    match &input[name] {
        Value::Null => Ok(default),
        Value::Bool(value) => Ok(*value),
        _ => Err(invalid(format!("{name} must be true or false"))),
    }
}

fn count(input: &Value, name: &str, max: u64) -> Result<Option<u64>, Refusal> {
    match &input[name] {
        Value::Null => Ok(None),
        value => value
            .as_u64()
            .filter(|n| *n <= max)
            .map(Some)
            .ok_or_else(|| invalid(format!("{name} must be an integer from 0 to {max}"))),
    }
}

/// `sandbox_glob`.
pub(crate) async fn glob(staged: &Staged, context: &ToolContext, input: &Value) -> ToolResult {
    let limits = &context.limits;
    let pattern = match pattern_arg(input) {
        Ok(pattern) => pattern.to_owned(),
        Err(refusal) => return refused(&refusal, limits),
    };
    let (binding, dir) = match target(staged, input["path"].as_str()).await {
        Ok(found) => found,
        Err(refusal) => return refused(&refusal, limits),
    };
    let base = guest_path(binding.binding.folder.as_ref(), &dir);
    let request = FindFiles {
        root: dir.root,
        path: dir.path.clone(),
        pattern: pattern.clone(),
        max_results: FIND_MAX_RESULTS,
    };
    let service = &staged.shared.service;
    match service
        .find(&binding.binding, &binding.agent_id, request)
        .await
    {
        Ok(found) => glob_result(&base, &dir, &pattern, found, limits),
        Err(error) => failed(
            error.code(),
            &error.to_string(),
            json!({"path": base}),
            limits,
        ),
    }
}

fn glob_result(
    base: &str,
    dir: &FileRef,
    pattern: &str,
    found: FoundFiles,
    limits: &ToolLimits,
) -> ToolResult {
    let paths: Vec<String> = found
        .paths
        .iter()
        .map(|path| root_path(dir.root, path))
        .collect();
    let mut data = Map::new();
    data.insert("path".into(), json!(base));
    data.insert("pattern".into(), json!(pattern));
    data.insert("paths".into(), json!(paths));
    data.insert("truncated".into(), json!(found.truncated));
    match found.status {
        SearchStatus::InvalidPattern => {
            let message = format!("the glob {pattern} is not valid; for example **/*.rs");
            return failed("invalid_glob", &message, Value::Object(data), limits);
        }
        SearchStatus::TimedOut if paths.is_empty() => {
            let message = format!(
                "the file search in {base} stopped at its 30 s deadline before it found anything; search a smaller folder"
            );
            return failed("search_limit", &message, Value::Object(data), limits);
        }
        SearchStatus::NoMatch => {
            let text = format!("No files match {pattern} in {base}.");
            return ok(text, data, limits);
        }
        SearchStatus::Matched | SearchStatus::TimedOut => {}
    }
    let mut lines = paths;
    if found.status == SearchStatus::TimedOut {
        lines.push(
            "[the search stopped at its 30 s deadline; more files may match: search a smaller folder]"
                .to_owned(),
        );
    } else if found.truncated {
        lines.push(format!(
            "[more than {FIND_MAX_RESULTS} files match; narrow the pattern or the folder]"
        ));
    }
    let mut done = ok(lines.join("\n"), data, limits);
    done.truncated = found.truncated || found.status == SearchStatus::TimedOut;
    done
}

/// The search a `sandbox_grep` call asks for (directory not yet resolved).
fn search_request(input: &Value, dir: &FileRef) -> Result<SearchFiles, Refusal> {
    let pattern = pattern_arg(input)?.to_owned();
    let text = |name: &str| -> Result<Option<String>, Refusal> {
        match &input[name] {
            Value::Null => Ok(None),
            Value::String(text) if !text.is_empty() => Ok(Some(text.clone())),
            _ => Err(invalid(format!("{name} must be a non-empty string"))),
        }
    };
    let mode = match input["output_mode"].as_str() {
        None if input["output_mode"].is_null() => SearchMode::FilesWithMatches,
        Some("files_with_matches") => SearchMode::FilesWithMatches,
        Some("content") => SearchMode::Content,
        Some("count") => SearchMode::Count,
        _ => {
            return Err(invalid(
                "output_mode must be files_with_matches, content or count",
            ));
        }
    };
    let context_max = u64::from(SEARCH_CONTEXT_MAX);
    let both = count(input, "context", context_max)?;
    let before = count(input, "context_before", context_max)?.or(both);
    let after = count(input, "context_after", context_max)?.or(both);
    let lines = MODEL_MAX_LINES as u64;
    let head_limit = count(input, "head_limit", lines)?.filter(|n| *n > 0);
    let to_u32 = |n: Option<u64>| n.map_or(0, |n| u32::try_from(n).unwrap_or(SEARCH_CONTEXT_MAX));
    Ok(SearchFiles {
        root: dir.root,
        path: dir.path.clone(),
        pattern,
        glob: text("glob")?,
        file_type: text("file_type")?,
        mode,
        case_insensitive: flag(input, "case_insensitive", false)?,
        before_context: to_u32(before),
        after_context: to_u32(after),
        multiline: flag(input, "multiline", false)?,
        line_numbers: flag(input, "line_numbers", true)?,
        offset: count(input, "offset", SEARCH_OFFSET_MAX)?.unwrap_or(0),
        head_limit: Some(head_limit.unwrap_or(lines)),
        max_bytes: READ_MAX_BYTES,
    })
}

/// `sandbox_grep`.
pub(crate) async fn grep(staged: &Staged, context: &ToolContext, input: &Value) -> ToolResult {
    let limits = &context.limits;
    let (binding, dir) = match target(staged, input["path"].as_str()).await {
        Ok(found) => found,
        Err(refusal) => return refused(&refusal, limits),
    };
    let request = match search_request(input, &dir) {
        Ok(request) => request,
        Err(refusal) => return refused(&refusal, limits),
    };
    let base = guest_path(binding.binding.folder.as_ref(), &dir);
    let offset = request.offset;
    let pattern = request.pattern.clone();
    let service = &staged.shared.service;
    match service
        .search(&binding.binding, &binding.agent_id, request)
        .await
    {
        Ok(output) => grep_result(&base, &dir, &pattern, offset, output, limits),
        Err(error) => failed(
            error.code(),
            &error.to_string(),
            json!({"path": base}),
            limits,
        ),
    }
}

/// The lines of a search's output with each path made absolute. A last
/// line cut by a byte limit is left out, so a continuation starts at a
/// whole line.
fn shown_lines(dir: &FileRef, output: &SearchOutput) -> Vec<String> {
    let text = String::from_utf8_lossy(&output.output);
    let mut lines: Vec<&str> = text.split('\n').collect();
    let complete = text.ends_with('\n');
    lines.pop_if(|last| last.is_empty() || (!complete && output.truncated));
    let root = dir.root.guest_dir();
    lines
        .into_iter()
        .map(|line| {
            if line == "--" {
                line.to_owned()
            } else {
                crate::card::guest_line(&format!("{root}/{line}"))
            }
        })
        .collect()
}

fn grep_result(
    base: &str,
    dir: &FileRef,
    pattern: &str,
    offset: u64,
    output: SearchOutput,
    limits: &ToolLimits,
) -> ToolResult {
    let mut data = Map::new();
    data.insert("path".into(), json!(base));
    data.insert("pattern".into(), json!(pattern));
    if output.status == SearchStatus::InvalidPattern {
        let said = String::from_utf8_lossy(&output.output);
        let excerpt: String = said.trim().chars().take(240).collect();
        let message = format!(
            "ripgrep refused the pattern, glob or file type:\n{}",
            crate::card::guest_block(&excerpt)
        );
        return failed("invalid_arguments", &message, Value::Object(data), limits);
    }
    let lines = shown_lines(dir, &output);
    let next = offset + lines.len() as u64;
    data.insert("offset".into(), json!(offset));
    data.insert("lines".into(), json!(lines.len()));
    data.insert("truncated".into(), json!(output.truncated));
    if output.status == SearchStatus::TimedOut {
        data.insert("partial".into(), json!(lines.join("\n")));
        let mut message = format!(
            "the search in {base} stopped at its 30 s deadline; narrow the folder, glob or pattern. {} lines were found before it stopped",
            lines.len()
        );
        if !lines.is_empty() {
            message.push_str(":\n");
            message.push_str(&lines.join("\n"));
        }
        return failed("search_limit", &message, Value::Object(data), limits);
    }
    if lines.is_empty() && (output.status == SearchStatus::Matched || output.truncated) {
        // Something matched, but its first output line alone is over the
        // output cap: never answer "no matches" for it.
        let message = format!(
            "a matching output line at offset {offset} is longer than the {READ_MAX_BYTES}-byte output cap; use output_mode files_with_matches or count, then read the file by lines"
        );
        return failed("search_limit", &message, Value::Object(data), limits);
    }
    if lines.is_empty() {
        let text = if output.status == SearchStatus::NoMatch || offset == 0 {
            format!("No matches for {pattern} in {base}.")
        } else {
            format!("No more matches after offset {offset}.")
        };
        return ok(text, data, limits);
    }
    let mut text = lines.join("\n");
    if output.truncated {
        data.insert("nextOffset".into(), json!(next));
        text.push_str(&format!(
            "\n[more output was left out; continue with offset {next}]"
        ));
    }
    let mut done = ok(text, data, limits);
    done.truncated = output.truncated;
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentkit_workspaces::{PathRoot, RelPath};

    #[test]
    fn output_paths_become_absolute_and_a_cut_line_is_dropped() {
        let dir = FileRef::workspace(RelPath::root());
        let output = SearchOutput {
            status: SearchStatus::Matched,
            output: b"a.rs:1:\tx(\"\\n\")\n--\nb.rs-2-y\x1b[0m\nc.rs:3:partial".to_vec(),
            truncated: true,
        };
        assert_eq!(
            shown_lines(&dir, &output),
            [
                "/workspace/a.rs:1:\tx(\"\\n\")",
                "--",
                "/workspace/b.rs-2-y\\u{1b}[0m"
            ]
        );
        let home = FileRef {
            root: PathRoot::Home,
            path: RelPath::root(),
        };
        let whole = SearchOutput {
            status: SearchStatus::Matched,
            output: b".bashrc\n".to_vec(),
            truncated: false,
        };
        assert_eq!(shown_lines(&home, &whole), ["/home/agent/.bashrc"]);
    }

    #[test]
    fn grep_arguments_become_typed_fields_never_flags() {
        let dir = FileRef::workspace(RelPath::root());
        let input = json!({
            "pattern": "--pre=/workspace/x.sh",
            "glob": "--pre=x",
            "context": 3,
            "context_after": 1,
            "output_mode": "content"
        });
        let request = search_request(&input, &dir).unwrap();
        assert_eq!(request.pattern, "--pre=/workspace/x.sh");
        assert_eq!(request.glob.as_deref(), Some("--pre=x"));
        assert_eq!((request.before_context, request.after_context), (3, 1));
        assert_eq!(request.mode, SearchMode::Content);
        assert!(request.line_numbers);
        assert_eq!(request.head_limit, Some(MODEL_MAX_LINES as u64));
        for bad in [
            json!({"pattern": ""}),
            json!({"pattern": "x", "output_mode": "lines"}),
            json!({"pattern": "x", "context": 101}),
            json!({"pattern": "x", "case_insensitive": "yes"}),
        ] {
            assert_eq!(
                search_request(&bad, &dir).unwrap_err().code,
                "invalid_arguments",
                "{bad}"
            );
        }
    }
}
