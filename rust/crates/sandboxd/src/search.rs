//! `find` and `search`: the image's ripgrep run with a fixed argv built
//! from typed fields (ADR 0055 §2, "How Find and Search run in the guest").
//!
//! - The search directory is resolved below its root one component at a
//!   time without following links, and ripgrep starts in it through the
//!   open descriptor (`fchdir`), with `.` as the one path after `--`: a
//!   directory that is, or passes through, a link is refused and never
//!   reaches ripgrep, and a component swapped for a link after the walk
//!   cannot redirect it.
//! - The model's fields never become flags: the pattern follows `-e`, a
//!   glob is one `--glob=<value>` element, a type is one `--type=<name>`
//!   element after it matched `^[a-z0-9_+-]{1,32}$` and the image's
//!   `--type-list`. `--no-config` always; `--pre`, `--pre-glob`,
//!   `--search-zip`, `--follow` and `--type-add` never.
//! - Hidden files are included and `.git` directories left out. `find`
//!   lists gitignored files (`--no-ignore`); `search` skips them unless
//!   its glob names them (a ripgrep glob overrides the ignore files).
//! - Cleared environment, `/dev/null` as stdin, its own session, the
//!   supervisor's uid, a [`DEADLINE`]; only ripgrep's own process group is
//!   ended with it, never the mode's sweep (see
//!   [`crate::reaper::Reaper::end_helper`]).
//! - `search` output is sorted by path (`--sort=path`), so `offset` and
//!   `head_limit` page through the same list on every call; `find` lists
//!   the newest files first (`--sortr=modified`).
//! - Output is read up to [`SEARCH_MAX_BYTES`] at most and cut at the
//!   request's limits; ripgrep is ended as soon as nothing more is needed.
//!   Paths are rewritten from `./x` to `<path>/x`, so they are below the
//!   root like every other path of the protocol.

use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use agentkit_sandbox_proto::CONTROL_MAX_BYTES;
use agentkit_sandbox_proto::guest::{
    FIND_MAX_RESULTS, FindRequest, GuestErrorCode, Reply, SEARCH_CONTEXT_MAX,
    SEARCH_ERROR_MAX_BYTES, SEARCH_MAX_BYTES, SEARCH_PATTERN_MAX_BYTES, SearchData, SearchMode,
    SearchRequest, SearchStatus,
};
use agentkit_sys::ChildExit;
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;

use crate::conn::error_reply;
use crate::paths::{FsError, components, open_root, walk};
use crate::server::Server;

/// How long one ripgrep run may take.
pub(crate) const DEADLINE: Duration = Duration::from_secs(30);
/// Bytes read from a pipe per call.
const READ_CHUNK: usize = 64 * 1024;
/// Room kept in the control frame for the envelope around `found`.
const ENVELOPE_ROOM: usize = 256;
/// Longest type name.
const TYPE_MAX_BYTES: usize = 32;

/// What a finished ripgrep run left.
struct Ran {
    /// The kept output, already cut and rewritten.
    out: Vec<u8>,
    /// Output was left out.
    truncated: bool,
    /// ripgrep's message, bounded.
    err: Vec<u8>,
    /// How it ended; `None` when the deadline ended it.
    exit: Option<ChildExit>,
}

/// How the kept output is cut: records skipped, records kept, bytes kept.
#[derive(Debug, Clone, Copy)]
struct Cut {
    offset: u64,
    head_limit: Option<u64>,
    max_bytes: u64,
}

/// `find`: answers `found` or an error.
pub(crate) async fn handle_find(server: Arc<Server>, id: u64, req: FindRequest) {
    let reply = match find(&server, &req).await {
        Ok(reply) | Err(reply) => reply,
    };
    server.out.reply(id, reply).await;
}

/// `search`: answers `searched` and its stream, or an error.
pub(crate) async fn handle_search(server: Arc<Server>, id: u64, req: SearchRequest) {
    match search(&server, &req).await {
        Ok((header, bytes)) => {
            server
                .out
                .reply_with_data(id, Reply::Searched(header), &bytes)
                .await;
        }
        Err(reply) => server.out.reply(id, reply).await,
    }
}

async fn find(server: &Server, req: &FindRequest) -> Result<Reply, Reply> {
    check_text(&req.pattern, "pattern")?;
    let prefix = check_path(&req.path)?;
    let dir = resolve(server.root(req.root), &req.path).await?;
    let max = req.max_results.min(FIND_MAX_RESULTS);
    let args = vec![
        "--no-config".to_owned(),
        "--files".to_owned(),
        "--hidden".to_owned(),
        "--no-ignore".to_owned(),
        "--sortr=modified".to_owned(),
        "--color=never".to_owned(),
        "--null".to_owned(),
        format!("--glob={}", req.pattern),
        "--glob=!.git".to_owned(),
        "--".to_owned(),
        ".".to_owned(),
    ];
    let cut = Cut {
        offset: 0,
        head_limit: Some(u64::from(max)),
        max_bytes: SEARCH_MAX_BYTES,
    };
    let ran = run(server, dir, &args, Records::NulPaths, cut, &prefix).await?;
    let status = status(&ran)?;
    let mut truncated = ran.truncated;
    let mut paths: Vec<String> = Vec::new();
    if status != SearchStatus::InvalidPattern {
        for line in ran.out.split(|byte| *byte == 0) {
            if line.is_empty() {
                continue;
            }
            match String::from_utf8(line.to_vec()) {
                Ok(path) => paths.push(path),
                // A path that cannot travel as text is left out.
                Err(_) => truncated = true,
            }
        }
    }
    truncated |= fit_frame(&mut paths);
    Ok(Reply::Found {
        status,
        paths,
        truncated,
    })
}

async fn search(server: &Server, req: &SearchRequest) -> Result<(SearchData, Vec<u8>), Reply> {
    check_text(&req.pattern, "pattern")?;
    if let Some(glob) = &req.glob {
        check_text(glob, "glob")?;
    }
    if req.before_context > SEARCH_CONTEXT_MAX || req.after_context > SEARCH_CONTEXT_MAX {
        return Err(invalid("context is over the limit"));
    }
    let prefix = check_path(&req.path)?;
    if let Some(name) = &req.file_type
        && !known_type(server, name).await?
    {
        let message = b"unrecognized file type".to_vec();
        let header = SearchData {
            status: SearchStatus::InvalidPattern,
            truncated: false,
            len: message.len() as u64,
        };
        return Ok((header, message));
    }
    let dir = resolve(server.root(req.root), &req.path).await?;
    let mut args = vec![
        "--no-config".to_owned(),
        "--no-messages".to_owned(),
        "--color=never".to_owned(),
        "--no-heading".to_owned(),
        "--with-filename".to_owned(),
        "--null".to_owned(),
        "--hidden".to_owned(),
        // One order on every call, so `offset` pages through one list.
        "--sort=path".to_owned(),
    ];
    if req.case_insensitive {
        args.push("--ignore-case".to_owned());
    }
    if req.multiline {
        args.push("--multiline".to_owned());
        args.push("--multiline-dotall".to_owned());
    }
    let records = match req.mode {
        SearchMode::FilesWithMatches => {
            args.push("--files-with-matches".to_owned());
            Records::Paths
        }
        SearchMode::Count => {
            args.push("--count".to_owned());
            Records::Lines
        }
        SearchMode::Content => {
            args.push(if req.line_numbers {
                "--line-number".to_owned()
            } else {
                "--no-line-number".to_owned()
            });
            args.push(format!("--before-context={}", req.before_context));
            args.push(format!("--after-context={}", req.after_context));
            Records::Lines
        }
    };
    if let Some(glob) = &req.glob {
        args.push(format!("--glob={glob}"));
    }
    args.push("--glob=!.git".to_owned());
    if let Some(name) = &req.file_type {
        args.push(format!("--type={name}"));
    }
    args.extend(["-e".to_owned(), req.pattern.clone()]);
    args.extend(["--".to_owned(), ".".to_owned()]);
    let cut = Cut {
        offset: req.offset,
        head_limit: req.head_limit,
        max_bytes: req.max_bytes.min(SEARCH_MAX_BYTES),
    };
    let ran = run(server, dir, &args, records, cut, &prefix).await?;
    let status = status(&ran)?;
    let bytes = match status {
        SearchStatus::InvalidPattern => ran.err,
        _ => ran.out,
    };
    let header = SearchData {
        status,
        truncated: ran.truncated,
        len: bytes.len() as u64,
    };
    Ok((header, bytes))
}

/// How a run ended, from ripgrep's exit: 0 matched, 1 nothing matched,
/// 2 with a message and no output a refused pattern, glob or type (file
/// errors are silenced with `--no-messages`). A run ended for want of
/// more output counts as matched; the deadline as timed out.
fn status(ran: &Ran) -> Result<SearchStatus, Reply> {
    match ran.exit {
        None => Ok(SearchStatus::TimedOut),
        _ if ran.truncated => Ok(SearchStatus::Matched),
        Some(ChildExit::Exited { code: 0 }) => Ok(SearchStatus::Matched),
        Some(ChildExit::Exited { code: 1 }) => Ok(SearchStatus::NoMatch),
        Some(ChildExit::Exited { code: 2 }) if ran.out.is_empty() && !ran.err.is_empty() => {
            Ok(SearchStatus::InvalidPattern)
        }
        Some(ChildExit::Exited { code: 2 }) if ran.out.is_empty() => Ok(SearchStatus::NoMatch),
        Some(ChildExit::Exited { code: 2 }) => Ok(SearchStatus::Matched),
        Some(_) => Err(error_reply(
            GuestErrorCode::Internal,
            "the search ended abnormally",
        )),
    }
}

fn invalid(message: &str) -> Reply {
    error_reply(GuestErrorCode::InvalidRequest, message)
}

/// A pattern or glob: 1 to [`SEARCH_PATTERN_MAX_BYTES`] bytes, no NUL.
fn check_text(text: &str, what: &str) -> Result<(), Reply> {
    if text.is_empty() || text.len() > SEARCH_PATTERN_MAX_BYTES || text.contains('\0') {
        return Err(invalid(&format!("{what} is empty, too long or has a NUL")));
    }
    Ok(())
}

/// The search directory's path, checked, as the prefix its output paths
/// get (`""` for the root).
fn check_path(path: &str) -> Result<String, Reply> {
    components(path).map_err(|error| error.reply())?;
    Ok(path.to_owned())
}

/// A type name the image's ripgrep knows.
async fn known_type(server: &Server, name: &str) -> Result<bool, Reply> {
    let well_formed = (1..=TYPE_MAX_BYTES).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'+' | b'-')
        });
    if !well_formed {
        return Ok(false);
    }
    let root = server.config.workspace_root.clone();
    let dir = tokio::task::spawn_blocking(move || open_root(&root))
        .await
        .map_err(|_| error_reply(GuestErrorCode::Internal, "search task failed"))?
        .map_err(|error| error.reply())?;
    let args = vec!["--no-config".to_owned(), "--type-list".to_owned()];
    let cut = Cut {
        offset: 0,
        head_limit: None,
        max_bytes: SEARCH_MAX_BYTES,
    };
    let ran = run(server, dir, &args, Records::Raw, cut, "").await?;
    if ran.exit != Some(ChildExit::Exited { code: 0 }) {
        return Err(error_reply(
            GuestErrorCode::Internal,
            "ripgrep cannot list its types",
        ));
    }
    Ok(ran
        .out
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.split(|byte| *byte == b':').next())
        .any(|listed| listed == name.as_bytes()))
}

/// Open the search directory below `root` without following links.
async fn resolve(root: &Path, path: &str) -> Result<File, Reply> {
    let (root, path) = (root.to_path_buf(), path.to_owned());
    tokio::task::spawn_blocking(move || -> Result<File, FsError> {
        let names = components(&path)?;
        walk(open_root(&root)?, &names, false)
    })
    .await
    .map_err(|_| error_reply(GuestErrorCode::Internal, "search task failed"))?
    .map_err(|error| error.reply())
}

/// How ripgrep's stdout splits into records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Records {
    /// NUL-terminated paths (`--files-with-matches` with `--null`); each
    /// becomes `<prefix>/<path>\n`.
    Paths,
    /// NUL-terminated paths (`--files` with `--null`); each becomes
    /// `<prefix>/<path>` NUL, so a name with a newline stays one path.
    NulPaths,
    /// `path NUL rest` lines (`--count`, content with `--null`); each
    /// becomes `<prefix>/<path>:<rest>\n`; a line without a NUL (the
    /// `--` group separator) stays as it is.
    Lines,
    /// Lines kept as they are.
    Raw,
}

/// Start ripgrep in `dir` with `args`, read and cut its output, end it.
async fn run(
    server: &Server,
    dir: File,
    args: &[String],
    records: Records,
    cut: Cut,
    prefix: &str,
) -> Result<Ran, Reply> {
    let spawned = {
        let (program, args) = (server.config.ripgrep.clone(), args.to_vec());
        let reaper = server.reaper.clone();
        tokio::task::spawn_blocking(move || spawn(&reaper, &program, &args, dir))
            .await
            .map_err(|_| error_reply(GuestErrorCode::Internal, "search task failed"))?
    };
    let (pid, mut stdout, stderr) = spawned.map_err(|why| {
        eprintln!("agentkit-sandboxd: search not started: {why}");
        error_reply(GuestErrorCode::Internal, "ripgrep cannot be started")
    })?;
    let errors = tokio::spawn(read_bounded(stderr, SEARCH_ERROR_MAX_BYTES));
    let mut kept = Kept::new(records, cut, prefix);
    let reading = async {
        let mut buf = vec![0; READ_CHUNK];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => return false,
                Ok(read) => {
                    if kept.push(&buf[..read]) {
                        return true;
                    }
                }
            }
        }
    };
    let enough = tokio::time::timeout(DEADLINE, reading).await;
    let exit = match enough {
        // Output ended: ripgrep is done or about to be.
        Ok(false) => {
            let wait = tokio::time::timeout(DEADLINE, server.reaper.wait_exit(pid)).await;
            match wait {
                Ok(exit) => {
                    server.reaper.release_helper(pid);
                    Some(exit)
                }
                Err(_) => {
                    server.reaper.end_helper(pid).await;
                    None
                }
            }
        }
        // Enough output: the rest is not needed.
        Ok(true) => {
            server.reaper.end_helper(pid).await;
            kept.truncated = true;
            Some(ChildExit::Exited { code: 0 })
        }
        Err(_) => {
            server.reaper.end_helper(pid).await;
            None
        }
    };
    if exit.is_some() && !kept.truncated {
        kept.finish();
    }
    let err = errors.await.unwrap_or_default();
    Ok(Ran {
        out: kept.out,
        truncated: kept.truncated,
        err,
        exit,
    })
}

type Spawned = (u32, pipe::Receiver, pipe::Receiver);

/// Spawn ripgrep in its own session in `dir`. Blocking.
fn spawn(
    reaper: &crate::reaper::Reaper,
    program: &Path,
    args: &[String],
    dir: File,
) -> Result<Spawned, String> {
    let (out_read, out_write) =
        std::io::pipe().map_err(|error| format!("cannot create a pipe: {error}"))?;
    let (err_read, err_write) =
        std::io::pipe().map_err(|error| format!("cannot create a pipe: {error}"))?;
    let stdout = pipe::Receiver::from_owned_fd(OwnedFd::from(out_read))
        .map_err(|error| format!("cannot watch a pipe: {error}"))?;
    let stderr = pipe::Receiver::from_owned_fd(OwnedFd::from(err_read))
        .map_err(|error| format!("cannot watch a pipe: {error}"))?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(out_write)
        .stderr(err_write);
    agentkit_sys::spawn_in_new_session(&mut cmd, dir)
        .map_err(|error| format!("cannot prepare ripgrep: {error}"))?;
    let pid = reaper
        .spawn(|| cmd.spawn())
        .map_err(|error| format!("cannot start ripgrep: {error}"))?;
    // Dropping the command closes the supervisor's copies of the write
    // ends, so the reads see the end once ripgrep is gone.
    drop(cmd);
    Ok((pid, stdout, stderr))
}

/// Read at most `max` bytes, then drain and drop the rest.
async fn read_bounded(mut pipe: pipe::Receiver, max: u64) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = vec![0; 4096];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => return kept,
            Ok(read) => {
                let max = usize::try_from(max).unwrap_or(usize::MAX);
                let room = max.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..read.min(room)]);
            }
        }
    }
}

/// The output kept so far.
struct Kept<'a> {
    records: Records,
    cut: Cut,
    prefix: &'a str,
    carry: Vec<u8>,
    out: Vec<u8>,
    /// Records seen, kept or skipped.
    seen: u64,
    /// Bytes read from ripgrep.
    read: u64,
    truncated: bool,
}

impl<'a> Kept<'a> {
    fn new(records: Records, cut: Cut, prefix: &'a str) -> Self {
        Self {
            records,
            cut,
            prefix,
            carry: Vec::new(),
            out: Vec::new(),
            seen: 0,
            read: 0,
            truncated: false,
        }
    }

    fn terminator(&self) -> u8 {
        match self.records {
            Records::Paths | Records::NulPaths => 0,
            Records::Lines | Records::Raw => b'\n',
        }
    }

    /// Take `bytes`; true once nothing more is needed (a limit reached).
    fn push(&mut self, bytes: &[u8]) -> bool {
        self.read += bytes.len() as u64;
        self.carry.extend_from_slice(bytes);
        let end = self.terminator();
        while let Some(at) = self.carry.iter().position(|byte| *byte == end) {
            let record: Vec<u8> = self.carry.drain(..=at).collect();
            if self.record(&record[..record.len() - 1]) {
                return true;
            }
        }
        // One record longer than anything that could still be kept, or
        // more read than the guest reads for one answer: stop here.
        let room = self.cut.max_bytes.saturating_sub(self.out.len() as u64);
        let too_long = self.carry.len() as u64 > room + 4096;
        if too_long || self.read > SEARCH_MAX_BYTES {
            self.truncated = true;
            return true;
        }
        false
    }

    /// A last record without its terminator.
    fn finish(&mut self) {
        if !self.carry.is_empty() {
            let record = std::mem::take(&mut self.carry);
            self.record(&record);
        }
    }

    /// Keep one record unless the cut says otherwise; true once a limit is
    /// reached.
    fn record(&mut self, record: &[u8]) -> bool {
        if record.is_empty() && self.records != Records::Raw {
            return false;
        }
        self.seen += 1;
        if self.seen <= self.cut.offset {
            return false;
        }
        let kept = self.seen - self.cut.offset;
        if self.cut.head_limit.is_some_and(|limit| kept > limit) {
            self.truncated = true;
            return true;
        }
        let line = self.render(record);
        if (self.out.len() + line.len()) as u64 > self.cut.max_bytes {
            self.truncated = true;
            return true;
        }
        self.out.extend_from_slice(&line);
        false
    }

    /// One output line for `record`.
    fn render(&self, record: &[u8]) -> Vec<u8> {
        let mut line = Vec::with_capacity(record.len() + self.prefix.len() + 2);
        match self.records {
            Records::Raw => line.extend_from_slice(record),
            Records::Paths | Records::NulPaths => self.put_path(&mut line, record),
            Records::Lines => match record.iter().position(|byte| *byte == 0) {
                Some(at) => {
                    self.put_path(&mut line, &record[..at]);
                    line.push(b':');
                    line.extend_from_slice(&record[at + 1..]);
                }
                None => line.extend_from_slice(record),
            },
        }
        line.push(if self.records == Records::NulPaths {
            0
        } else {
            b'\n'
        });
        line
    }

    /// `./x` as `<prefix>/x`.
    fn put_path(&self, line: &mut Vec<u8>, path: &[u8]) {
        let path = path.strip_prefix(b"./").unwrap_or(path);
        if !self.prefix.is_empty() {
            line.extend_from_slice(self.prefix.as_bytes());
            line.push(b'/');
        }
        line.extend_from_slice(path);
    }
}

/// Keep the paths that fit one control frame with the reply around them;
/// true when some had to go.
fn fit_frame(paths: &mut Vec<String>) -> bool {
    let budget = CONTROL_MAX_BYTES - ENVELOPE_ROOM;
    let mut used = 0;
    for (index, path) in paths.iter().enumerate() {
        let size = serde_json::to_string(path).map_or(budget, |json| json.len() + 1);
        used += size;
        if used > budget {
            paths.truncate(index);
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
