//! The nine tool definitions: names, effects, strict schemas (closed, with
//! bounds; they pass the runtime schema lint), descriptions and examples.
//! No schema has a workspace argument: the workspace is the host's pinned
//! attachment (SBX-11).

use agentkit_core::ToolDefinition;
use agentkit_workspaces::{
    EXEC_TIMEOUT_DEFAULT_MS, EXEC_TIMEOUT_MAX_MS, LEASE_WAIT_MS, LIST_DEPTH_MAX, LIST_DEPTH_MIN,
    READ_FILE_MAX_BYTES, SEARCH_CONTEXT_MAX, SEARCH_PATTERN_MAX_BYTES, WRITE_FILE_MAX_BYTES,
};
use serde_json::{Value, json};

pub(crate) const RUN: &str = "sandbox_run";
pub(crate) const READ_FILE: &str = "sandbox_read_file";
pub(crate) const WRITE_FILE: &str = "sandbox_write_file";
pub(crate) const LIST_FILES: &str = "sandbox_list_files";
pub(crate) const EXPORT_FILE: &str = "sandbox_export_file";
pub(crate) const GET_STATUS: &str = "sandbox_get_status";
pub(crate) const EDIT_FILE: &str = "sandbox_edit_file";
pub(crate) const GLOB: &str = "sandbox_glob";
pub(crate) const GREP: &str = "sandbox_grep";

/// Bytes one read returns at most (the model output cap).
pub(crate) const READ_MAX_BYTES: u64 = 50 * 1024;
/// Lines one read or one command tail shows at most.
pub(crate) const MODEL_MAX_LINES: usize = 2_000;
const PATH_MAX_CHARS: u64 = 4_096;
const COMMAND_MAX_CHARS: u64 = 65_536;
/// Longest export title: it is shown on the approval card.
pub(crate) const TITLE_MAX_CHARS: u64 = 200;
/// Highest line a read by lines may start at: a file of at most
/// `READ_FILE_MAX_BYTES` has no more lines than bytes plus one.
pub(crate) const START_LINE_MAX: u64 = READ_FILE_MAX_BYTES + 1;
/// Highest output line a search may skip to.
pub(crate) const SEARCH_OFFSET_MAX: u64 = 1_000_000;
const SEARCH_TEXT_MAX_CHARS: usize = SEARCH_PATTERN_MAX_BYTES;

/// Which of the nine tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ToolKind {
    Run,
    ReadFile,
    WriteFile,
    ListFiles,
    ExportFile,
    GetStatus,
    EditFile,
    Glob,
    Grep,
}

impl ToolKind {
    pub(crate) const ALL: [ToolKind; 9] = [
        ToolKind::Run,
        ToolKind::ReadFile,
        ToolKind::WriteFile,
        ToolKind::ListFiles,
        ToolKind::ExportFile,
        ToolKind::GetStatus,
        ToolKind::EditFile,
        ToolKind::Glob,
        ToolKind::Grep,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            ToolKind::Run => RUN,
            ToolKind::ReadFile => READ_FILE,
            ToolKind::WriteFile => WRITE_FILE,
            ToolKind::ListFiles => LIST_FILES,
            ToolKind::ExportFile => EXPORT_FILE,
            ToolKind::GetStatus => GET_STATUS,
            ToolKind::EditFile => EDIT_FILE,
            ToolKind::Glob => GLOB,
            ToolKind::Grep => GREP,
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<ToolKind> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// Write-effect tools: they pass the durable ledger and the mode table.
    /// An edit is a write (ADR 0050 §3).
    pub(crate) fn changes(self) -> bool {
        matches!(
            self,
            ToolKind::Run | ToolKind::WriteFile | ToolKind::EditFile | ToolKind::ExportFile
        )
    }

    /// Tools whose effect is a sandbox operation: a refusal before its row
    /// is reported as not started.
    pub(crate) fn operates(self) -> bool {
        matches!(
            self,
            ToolKind::Run | ToolKind::WriteFile | ToolKind::EditFile
        )
    }

    /// Own capability strings, not `process.exec`/`fs.*`: the sandbox mode
    /// table (D-13) is not the coding matrix, and a capability-keyed host
    /// guard must not judge a sandbox command as a host command.
    fn capability(self) -> &'static str {
        match self {
            ToolKind::Run => "sandbox.exec",
            ToolKind::WriteFile | ToolKind::EditFile => "sandbox.write",
            ToolKind::ExportFile => "sandbox.export",
            ToolKind::ReadFile
            | ToolKind::ListFiles
            | ToolKind::GetStatus
            | ToolKind::Glob
            | ToolKind::Grep => "sandbox.read",
        }
    }

    /// Longest a call may take: a run's longest deadline plus the lease
    /// wait and machine start; the rest the lease wait plus backend calls.
    /// A search waits for the guest's own 30 s deadline.
    fn timeout_ms(self) -> u64 {
        match self {
            ToolKind::Run => EXEC_TIMEOUT_MAX_MS + LEASE_WAIT_MS + 60_000,
            ToolKind::WriteFile | ToolKind::EditFile | ToolKind::ExportFile => {
                LEASE_WAIT_MS + 100_000
            }
            ToolKind::ReadFile | ToolKind::ListFiles | ToolKind::GetStatus => 60_000,
            ToolKind::Glob | ToolKind::Grep => 90_000,
        }
    }

    pub(crate) fn aliases(self) -> &'static [(&'static str, &'static str)] {
        match self {
            ToolKind::Run => &[("timeoutMs", "timeout")],
            _ => &[],
        }
    }

    pub(crate) fn definition(self) -> ToolDefinition {
        let (description, input_schema, examples) = match self {
            ToolKind::Run => run(),
            ToolKind::ReadFile => read_file(),
            ToolKind::WriteFile => write_file(),
            ToolKind::ListFiles => list_files(),
            ToolKind::ExportFile => export_file(),
            ToolKind::GetStatus => get_status(),
            ToolKind::EditFile => edit_file(),
            ToolKind::Glob => glob(),
            ToolKind::Grep => grep(),
        };
        ToolDefinition {
            name: self.name().to_owned(),
            version: "1".to_owned(),
            effect: if self.changes() { "write" } else { "read" }.to_owned(),
            capability: self.capability().to_owned(),
            description: description.to_owned(),
            input_schema,
            output_schema: None,
            timeout_ms: Some(self.timeout_ms()),
            examples,
        }
    }
}

type Parts = (&'static str, Value, Vec<Value>);

fn closed(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn file_path(verb: &str) -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": PATH_MAX_CHARS,
        "description": format!("File to {verb}: relative to your working folder, or absolute under /workspace or /home/agent (~/ also works).")
    })
}

fn run() -> Parts {
    let schema = closed(
        json!({
            "command": {"type": "string", "minLength": 1, "maxLength": COMMAND_MAX_CHARS,
                "description": "Shell command line, run with bash in a non-login shell."},
            "directory": {"type": "string", "minLength": 1, "maxLength": PATH_MAX_CHARS,
                "description": "Working directory: relative to your working folder, or absolute under /workspace. Default: the working folder."},
            "timeout": {"type": "integer", "minimum": 1000, "maximum": EXEC_TIMEOUT_MAX_MS,
                "description": format!("Deadline in milliseconds. Default {EXEC_TIMEOUT_DEFAULT_MS}.")}
        }),
        &["command"],
    );
    let examples = vec![
        json!({"command": "python3 analyze.py input/data.csv"}),
        json!({"command": "pip install --user pandas", "timeout": 600000}),
        json!({"command": "npm test", "directory": "app"}),
    ];
    (
        "Run a shell command (bash) in your own Linux sandbox, in your working folder under /workspace. Use it to run Python or Node scripts, install packages with pip install --user or npm install, and process data. Do not use it to read, list or write single files: sandbox_read_file, sandbox_list_files and sandbox_write_file are cheaper. The network is closed except for approved hosts. Returns the exit code and the last 2,000 lines or 50 KB of output; the full log stays in the sandbox. Default timeout 120 s, at most 3,600 s; timeout is in milliseconds.",
        schema,
        examples,
    )
}

fn read_file() -> Parts {
    let schema = closed(
        json!({
            "file_path": file_path("read"),
            "offset": {"type": "integer", "minimum": 0, "maximum": READ_FILE_MAX_BYTES,
                "description": "Byte position to start at. Default 0."},
            "limit": {"type": "integer", "minimum": 1, "maximum": READ_MAX_BYTES,
                "description": format!("Most bytes to return. Default {READ_MAX_BYTES}.")},
            "start_line": {"type": "integer", "minimum": 1, "maximum": START_LINE_MAX,
                "description": "Line mode: the first line to show, counted from 1. Lines come numbered."},
            "line_count": {"type": "integer", "minimum": 1, "maximum": MODEL_MAX_LINES,
                "description": format!("Line mode: most lines to show. Default {MODEL_MAX_LINES}.")}
        }),
        &["file_path"],
    );
    let examples = vec![
        json!({"file_path": "report.md"}),
        json!({"file_path": "input/data.csv", "offset": 51200, "limit": 51200}),
        json!({"file_path": "src/main.rs", "start_line": 120, "line_count": 80}),
    ];
    (
        "Read a text file in your sandbox. Use it to inspect files you or a command created, and files the user gave you under input/. Do not use it for files on the user's computer: only the sandbox is visible. Paths are relative to your working folder, or absolute under /workspace or /home/agent. Returns up to 2,000 lines or 50 KB from a byte offset, with the file size and the offset to continue from when more remains; or, in line mode, numbered lines from a start line (a byte range and line mode cannot be mixed). A binary file reports its type and size only.",
        schema,
        examples,
    )
}

fn write_file() -> Parts {
    let schema = closed(
        json!({
            "file_path": file_path("write"),
            "content": {"type": "string", "maxLength": WRITE_FILE_MAX_BYTES,
                "description": "The complete new text of the file, at most 5 MiB."}
        }),
        &["file_path", "content"],
    );
    let examples = vec![json!({"file_path": "analyze.py", "content": "print('hello')\n"})];
    (
        "Write a whole text file in your sandbox, replacing it atomically and creating missing folders. Use it to create scripts, data and configuration under your working folder or /home/agent. Do not use it to change a large file in place; run a command for that instead. At most 5 MiB. Returns the path written, its size in bytes and its SHA-256.",
        schema,
        examples,
    )
}

fn list_files() -> Parts {
    let schema = closed(
        json!({
            "path": {"type": "string", "minLength": 1, "maxLength": PATH_MAX_CHARS,
                "description": "Folder to list: relative to your working folder, or absolute under /workspace or /home/agent. Default: the working folder."},
            "depth": {"type": "integer", "minimum": LIST_DEPTH_MIN, "maximum": LIST_DEPTH_MAX,
                "description": "Levels to descend. Default 1."}
        }),
        &[],
    );
    let examples = vec![json!({}), json!({"path": "input", "depth": 2})];
    (
        "List files and folders in your sandbox, up to 4 levels deep. Use it to see what exists before reading a file or running a command. Do not use it for the user's computer: only the sandbox is visible. Returns at most 500 entries, folders marked with a trailing slash and files with their size in bytes.",
        schema,
        examples,
    )
}

fn export_file() -> Parts {
    let schema = closed(
        json!({
            "file_path": file_path("export"),
            "title": {"type": "string", "minLength": 1, "maxLength": TITLE_MAX_CHARS,
                "description": "Name the user sees. Default: the file name."}
        }),
        &["file_path"],
    );
    let examples = vec![json!({"file_path": "out/report.pdf", "title": "Quarterly report"})];
    (
        "Give a file from your sandbox to the user as a file or artifact they keep. Use it for results the user should get, such as a report, a chart or cleaned data. Do not use it for scratch files. Unless the run has full access, the user approves the exact content first, and a file changed after that approval is refused. Regular files only, at most 64 MiB. Returns the id the host stored the file under.",
        schema,
        examples,
    )
}

fn get_status() -> Parts {
    let schema = closed(json!({}), &[]);
    (
        "Show the state of your sandbox: image, operating system, working folder, disk used and quota, allowed network hosts, pending host requests, and whether a command is running and who started it. Use it after an unknown outcome or a refused host, before deciding what to do next. Do not use it to read files; use sandbox_read_file instead. Returns a short report.",
        schema,
        vec![json!({})],
    )
}

fn edit_file() -> Parts {
    let schema = closed(
        json!({
            "file_path": file_path("edit"),
            "old_string": {"type": "string", "minLength": 1, "maxLength": WRITE_FILE_MAX_BYTES,
                "description": "The exact text to replace, including its whitespace and indentation. It must occur exactly once unless every occurrence is replaced."},
            "new_string": {"type": "string", "maxLength": WRITE_FILE_MAX_BYTES,
                "description": "The text that replaces it; must differ from the text replaced."},
            "replace_all": {"type": "boolean",
                "description": "Replace every occurrence. Default false."}
        }),
        &["file_path", "old_string", "new_string"],
    );
    let examples = vec![
        json!({"file_path": "src/app.py", "old_string": "DEBUG = True", "new_string": "DEBUG = False"}),
        json!({"file_path": "src/app.py", "old_string": "old_name", "new_string": "new_name", "replace_all": true}),
    ];
    (
        "Replace exact text in one UTF-8 text file in your sandbox, keeping its permission bits. Use it for targeted changes to code or configuration; use sandbox_write_file instead to create a file or replace it whole. The text must occur exactly once unless every occurrence is replaced: when it occurs more often, add surrounding lines to make it unique; when it is missing, read the file again. If the file changed after this call read it, nothing is written and the call says it is stale. Returns the path, the number of replacements, the new size in bytes and its SHA-256.",
        schema,
        examples,
    )
}

fn search_path() -> Value {
    json!({"type": "string", "minLength": 1, "maxLength": PATH_MAX_CHARS,
        "description": "Folder to search: relative to your working folder, or absolute under /workspace or /home/agent. Default: the working folder."})
}

fn glob() -> Parts {
    let schema = closed(
        json!({
            "pattern": {"type": "string", "minLength": 1, "maxLength": SEARCH_TEXT_MAX_CHARS,
                "description": "Glob matched against paths below the folder, for example **/*.rs, src/**/*.ts or *.{json,yaml}."},
            "path": search_path()
        }),
        &["pattern"],
    );
    let examples = vec![
        json!({"pattern": "**/*.rs"}),
        json!({"pattern": "*.{json,yaml}", "path": "config"}),
    ];
    (
        "Find files in your sandbox by name with a glob pattern such as **/*.rs or src/**/*.ts. Use it to locate files before reading or editing them; use sandbox_grep instead to search file contents. Hidden and gitignored files are included, .git is not, and links are never followed. Returns at most 100 absolute paths, most recently modified first, and says when more were left out.",
        schema,
        examples,
    )
}

fn grep() -> Parts {
    let context = |what: &str| {
        json!({"type": "integer", "minimum": 0, "maximum": SEARCH_CONTEXT_MAX,
            "description": format!("Lines to show {what} each match in content output. Default 0.")})
    };
    let schema = closed(
        json!({
            "pattern": {"type": "string", "minLength": 1, "maxLength": SEARCH_TEXT_MAX_CHARS,
                "description": "Regular expression in ripgrep syntax, for example fn\\s+main or TODO."},
            "path": search_path(),
            "glob": {"type": "string", "minLength": 1, "maxLength": SEARCH_TEXT_MAX_CHARS,
                "description": "Only search files matching this glob, for example *.py or src/**/*.ts."},
            "file_type": {"type": "string", "minLength": 1, "maxLength": 32,
                "description": "Only search files of this ripgrep type, for example rust, py, js or md."},
            "output_mode": {"type": "string", "enum": ["files_with_matches", "content", "count"],
                "description": "files_with_matches (default) lists matching files; content shows matching lines; count shows matches per file."},
            "case_insensitive": {"type": "boolean", "description": "Ignore case. Default false."},
            "context_before": context("before"),
            "context_after": context("after"),
            "context": context("before and after"),
            "line_numbers": {"type": "boolean", "description": "Prefix content lines with their line number. Default true."},
            "multiline": {"type": "boolean", "description": "Let a match span lines; a dot then also matches a newline. Default false."},
            "head_limit": {"type": "integer", "minimum": 1, "maximum": MODEL_MAX_LINES,
                "description": format!("Most output lines to return. Default {MODEL_MAX_LINES}.")},
            "offset": {"type": "integer", "minimum": 0, "maximum": SEARCH_OFFSET_MAX,
                "description": "Output lines to skip first, to continue a long result. Default 0."}
        }),
        &["pattern"],
    );
    let examples = vec![
        json!({"pattern": "TODO"}),
        json!({"pattern": "def \\w+\\(", "file_type": "py", "output_mode": "content", "context_after": 2}),
        json!({"pattern": "error", "glob": "*.log", "case_insensitive": true, "output_mode": "count"}),
    ];
    (
        "Search file contents in your sandbox with a ripgrep regular expression. Use it to find code, definitions and text across many files; use sandbox_glob instead to find files by name, and sandbox_read_file to read one file. Gitignored files are skipped unless a glob names them; links are never followed; the search stops after 30 s. Returns matching files (default), matching lines with paths and line numbers, or counts per file: at most 2,000 lines or 50 KB, with the offset to continue from when more remains.",
        schema,
        examples,
    )
}
