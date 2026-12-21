//! A scriptable `HostTransport` (ADR 0058). Commands are shell text mapped
//! to scripted [`HostProgram`]s, so the conformance suite's real shell text
//! runs unchanged on a real host. Faults are scripted one at a time.
//!
//! Evidence of a command lives on the fake host, not in a session, as the
//! SSH adapter keeps it in an operation folder: a later session observes a
//! command an earlier one started.

mod fs;

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use agentkit_hosts::{
    CommandRequest, CommandState, Containment, CoordinationClaim, DispatchAck, FileChunk, FileStat,
    FindFiles, FoundFiles, HostCredential, HostDescriptor, HostError, HostIdentityPin, HostSession,
    HostTarget, HostTransport, ListEntries, Listing, Observation, OperationId, PresentedHostKey,
    ReadFile, RelPath, RemoteRoot, SearchFiles, SearchOutput, Sha256, WriteExpectation, WriteFile,
    WriteReceipt,
};
use async_trait::async_trait;

use fs::{Fs, Node, glob_matches, search_lines};

/// Exit code of a command no program is scripted for.
pub const UNSCRIPTED_COMMAND_EXIT: i32 = 127;

/// How a scripted program ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostProgramEnd {
    /// Exits with this code at once.
    Exit(i32),
    /// Ends by this signal at once.
    Signal(i32),
    /// Runs until cancelled or timed out.
    Hang,
}

/// A change a scripted program makes, relative to its working folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEffect {
    /// Append bytes to a file, creating it.
    Append(String, Vec<u8>),
    /// Create a symbolic link to `target`.
    Symlink(String, String),
    /// Create a folder and its parents.
    Mkdir(String),
}

/// What a command text does on the fake host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProgram {
    /// Output it prints.
    pub output: Vec<u8>,
    /// Print the working folder and a newline first, as `pwd` does.
    pub print_cwd: bool,
    /// Changes it makes when it starts.
    pub effects: Vec<HostEffect>,
    /// How it ends.
    pub end: HostProgramEnd,
}

impl HostProgram {
    /// Prints `output` and exits with `code`.
    pub fn exits(output: impl Into<Vec<u8>>, code: i32) -> Self {
        Self {
            output: output.into(),
            print_cwd: false,
            effects: Vec::new(),
            end: HostProgramEnd::Exit(code),
        }
    }
}

/// One fake host.
#[derive(Debug, Clone)]
pub struct FakeHostConfig {
    /// Host name the target must name.
    pub hostname: String,
    /// The key it presents.
    pub key: HostIdentityPin,
    /// The one account it accepts.
    pub username: String,
    /// The key bytes that account accepts.
    pub authorized_key: Vec<u8>,
}

struct Operation {
    digest: Sha256,
    output: Vec<u8>,
    state: CommandState,
    started_ms: u64,
    timeout_ms: u64,
}

struct Host {
    config: FakeHostConfig,
    reachable: bool,
    fs: Fs,
    programs: HashMap<String, HostProgram>,
    operations: HashMap<OperationId, Operation>,
}

#[derive(Default)]
struct Faults {
    drop_before_send: bool,
    drop_after_send: bool,
}

#[derive(Default)]
struct State {
    hosts: HashMap<String, Host>,
    sessions: HashMap<u64, String>,
    next_session: u64,
    clock_ms: u64,
    faults: Faults,
    dispatches: u64,
    connects: u64,
}

/// The fake transport.
#[derive(Default)]
pub struct FakeHostTransport {
    state: Mutex<State>,
}

impl FakeHostTransport {
    /// A transport with no hosts.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Add a host with an empty filesystem.
    pub fn add_host(&self, config: FakeHostConfig) {
        let mut fs = Fs::default();
        fs.mkdir_all("/");
        self.lock().hosts.insert(
            config.hostname.clone(),
            Host {
                config,
                reachable: true,
                fs,
                programs: HashMap::new(),
                operations: HashMap::new(),
            },
        );
    }

    /// Create a folder (and its parents) on a host.
    pub fn mkdir(&self, hostname: &str, path: &str) {
        if let Some(host) = self.lock().hosts.get_mut(hostname) {
            host.fs.mkdir_all(path);
        }
    }

    /// Map a command text to a program on a host.
    pub fn script(&self, hostname: &str, command: &str, program: HostProgram) {
        if let Some(host) = self.lock().hosts.get_mut(hostname) {
            host.programs.insert(command.to_owned(), program);
        }
    }

    /// Make a host unreachable, or reachable again.
    pub fn set_reachable(&self, hostname: &str, reachable: bool) {
        if let Some(host) = self.lock().hosts.get_mut(hostname) {
            host.reachable = reachable;
        }
    }

    /// The host presents another key from now on.
    pub fn rotate_host_key(&self, hostname: &str, key: HostIdentityPin) {
        if let Some(host) = self.lock().hosts.get_mut(hostname) {
            host.config.key = key;
        }
    }

    /// The next dispatch loses its link before the request leaves: nothing
    /// runs, the call answers `Disconnected`, every session closes.
    pub fn drop_link_before_next_dispatch(&self) {
        self.lock().faults.drop_before_send = true;
    }

    /// The next dispatch starts the command, then loses its link: the call
    /// answers `Disconnected` and every session closes.
    pub fn drop_link_after_next_dispatch(&self) {
        self.lock().faults.drop_after_send = true;
    }

    /// Close every session, as a transport does when its connections end.
    pub fn close_sessions(&self) {
        self.lock().sessions.clear();
    }

    /// The host loses the evidence of an operation.
    pub fn forget_operation(&self, hostname: &str, id: &OperationId) {
        if let Some(host) = self.lock().hosts.get_mut(hostname) {
            host.operations.remove(id);
        }
    }

    /// How many sessions were opened.
    pub fn connects(&self) -> u64 {
        self.lock().connects
    }

    /// The tokens of the sessions open now, ascending.
    pub fn open_sessions(&self) -> Vec<u64> {
        let mut tokens: Vec<u64> = self.lock().sessions.keys().copied().collect();
        tokens.sort_unstable();
        tokens
    }

    /// How many dispatches reached a host and started a command.
    pub fn started_commands(&self) -> u64 {
        self.lock().dispatches
    }

    /// Let `ms` of host time pass; hanging commands past their timeout end.
    pub fn elapse(&self, ms: u64) {
        let mut state = self.lock();
        state.clock_ms += ms;
        let now = state.clock_ms;
        for host in state.hosts.values_mut() {
            for operation in host.operations.values_mut() {
                if operation.state == CommandState::Running
                    && now.saturating_sub(operation.started_ms) >= operation.timeout_ms
                {
                    operation.state = CommandState::TimedOut;
                }
            }
        }
    }
}

fn not_connected(session: &HostSession) -> HostError {
    HostError::NotConnected {
        host_id: session.host_id().clone(),
    }
}

impl State {
    fn host(&mut self, session: &HostSession) -> Result<&mut Host, HostError> {
        let hostname = self
            .sessions
            .get(&session.token())
            .cloned()
            .ok_or_else(|| not_connected(session))?;
        self.hosts
            .get_mut(&hostname)
            .ok_or_else(|| not_connected(session))
    }

    fn reachable_host(&mut self, target: &HostTarget) -> Result<&mut Host, HostError> {
        match self.hosts.get_mut(target.hostname()) {
            Some(host) if host.reachable => Ok(host),
            _ => Err(HostError::Unreachable {
                host_id: target.host_id.clone(),
                context: "no route to host".to_owned(),
            }),
        }
    }
}

fn apply_effects(fs: &mut Fs, cwd: &str, effects: &[HostEffect], now: i64) {
    for effect in effects {
        match effect {
            HostEffect::Append(path, bytes) => {
                let path = format!("{cwd}/{path}");
                let mut content = match fs.node(&path) {
                    Some(Node::File { bytes, .. }) => bytes.clone(),
                    _ => Vec::new(),
                };
                content.extend_from_slice(bytes);
                fs.set(
                    path,
                    Node::File {
                        bytes: content,
                        modified_ms: now,
                    },
                );
            }
            HostEffect::Symlink(path, target) => {
                fs.set(format!("{cwd}/{path}"), Node::Link(target.clone()));
            }
            HostEffect::Mkdir(path) => fs.mkdir_all(&format!("{cwd}/{path}")),
        }
    }
}

#[async_trait]
impl HostTransport for FakeHostTransport {
    fn describe(&self) -> HostDescriptor {
        HostDescriptor {
            transport: "fake",
            containment: Containment::None,
            coordination: CoordinationClaim::Cooperative,
        }
    }

    async fn probe(&self, target: &HostTarget) -> Result<PresentedHostKey, HostError> {
        let mut state = self.lock();
        let host = state.reachable_host(target)?;
        Ok(PresentedHostKey {
            key: host.config.key.clone(),
        })
    }

    async fn connect(
        &self,
        target: &HostTarget,
        pin: &HostIdentityPin,
        credential: HostCredential,
    ) -> Result<HostSession, HostError> {
        let mut state = self.lock();
        let host = state.reachable_host(target)?;
        if &host.config.key != pin {
            return Err(HostError::IdentityChanged {
                host_id: target.host_id.clone(),
                expected: pin.clone(),
                presented: host.config.key.clone(),
            });
        }
        if host.config.username != target.username()
            || host.config.authorized_key != credential.expose()
        {
            return Err(HostError::AuthFailed {
                host_id: target.host_id.clone(),
            });
        }
        state.next_session += 1;
        state.connects += 1;
        let token = state.next_session;
        state.sessions.insert(token, target.hostname().to_owned());
        Ok(HostSession::new(target.host_id.clone(), token))
    }

    async fn disconnect(&self, session: &HostSession) {
        self.lock().sessions.remove(&session.token());
    }

    async fn dispatch(
        &self,
        session: &HostSession,
        request: &CommandRequest,
    ) -> Result<DispatchAck, HostError> {
        request.validate()?;
        let mut state = self.lock();
        state.host(session)?;
        let lost = || HostError::Disconnected {
            host_id: session.host_id().clone(),
            context: "link dropped".to_owned(),
        };
        if std::mem::take(&mut state.faults.drop_before_send) {
            state.sessions.clear();
            return Err(lost());
        }
        let drop_after = std::mem::take(&mut state.faults.drop_after_send);
        let now = state.clock_ms;
        let host = state.host(session)?;
        if let Some(existing) = host.operations.get(&request.operation_id) {
            if existing.digest != request.args_digest {
                return Err(HostError::OperationConflict(request.operation_id.clone()));
            }
            return Ok(DispatchAck {
                state: existing.state,
                replayed: true,
            });
        }
        let cwd = host
            .fs
            .resolve(&request.root, &request.cwd, true)
            .map_err(|_| HostError::PathNotFound(request.cwd.clone()))?;
        if !matches!(host.fs.node(&cwd), Some(Node::Dir)) {
            return Err(HostError::WrongKind(request.cwd.clone()));
        }
        let program = host
            .programs
            .get(&request.command)
            .cloned()
            .unwrap_or_else(|| {
                HostProgram::exits(
                    b"fake: unscripted command\n".to_vec(),
                    UNSCRIPTED_COMMAND_EXIT,
                )
            });
        apply_effects(&mut host.fs, &cwd, &program.effects, now as i64);
        let mut output = Vec::new();
        if program.print_cwd {
            output.extend_from_slice(cwd.as_bytes());
            output.push(b'\n');
        }
        output.extend_from_slice(&program.output);
        let command_state = match program.end {
            HostProgramEnd::Exit(code) => CommandState::Exited(code),
            HostProgramEnd::Signal(signal) => CommandState::Signalled(signal),
            HostProgramEnd::Hang => CommandState::Running,
        };
        host.operations.insert(
            request.operation_id.clone(),
            Operation {
                digest: request.args_digest.clone(),
                output,
                state: command_state,
                started_ms: now,
                timeout_ms: request.timeout_ms,
            },
        );
        state.dispatches += 1;
        if drop_after {
            state.sessions.clear();
            return Err(lost());
        }
        Ok(DispatchAck {
            state: command_state,
            replayed: false,
        })
    }

    async fn observe(
        &self,
        session: &HostSession,
        operation_id: &OperationId,
        after_seq: u64,
        limit_bytes: u64,
    ) -> Result<Observation, HostError> {
        let mut state = self.lock();
        let host = state.host(session)?;
        let Some(operation) = host.operations.get(operation_id) else {
            return Ok(Observation {
                state: CommandState::Unknown,
                output: Vec::new(),
                next_seq: after_seq,
                eof: false,
            });
        };
        let len = operation.output.len() as u64;
        let start = after_seq.min(len);
        let end = start.saturating_add(limit_bytes).min(len);
        let output = operation.output[start as usize..end as usize].to_vec();
        Ok(Observation {
            state: operation.state,
            output,
            next_seq: end,
            eof: operation.state.is_terminal() && end == len,
        })
    }

    async fn cancel(
        &self,
        session: &HostSession,
        operation_id: &OperationId,
    ) -> Result<(), HostError> {
        let mut state = self.lock();
        let host = state.host(session)?;
        if let Some(operation) = host.operations.get_mut(operation_id)
            && operation.state == CommandState::Running
        {
            operation.state = CommandState::Cancelled;
        }
        Ok(())
    }

    async fn stat(
        &self,
        session: &HostSession,
        root: &RemoteRoot,
        path: &RelPath,
    ) -> Result<FileStat, HostError> {
        let mut state = self.lock();
        let host = state.host(session)?;
        let resolved = host.fs.resolve(root, path, false)?;
        host.fs.stat(&resolved, path)
    }

    async fn read_file(
        &self,
        session: &HostSession,
        request: &ReadFile,
    ) -> Result<FileChunk, HostError> {
        request.validate()?;
        let mut state = self.lock();
        let host = state.host(session)?;
        let resolved = host.fs.resolve(&request.root, &request.path, true)?;
        match host.fs.node(&resolved) {
            None => Err(HostError::PathNotFound(request.path.clone())),
            Some(Node::File { bytes, modified_ms }) => {
                let size = bytes.len() as u64;
                let start = request.offset.min(size);
                let end = start.saturating_add(request.limit_bytes).min(size);
                Ok(FileChunk {
                    bytes: bytes[start as usize..end as usize].to_vec(),
                    size,
                    modified_ms: *modified_ms,
                    eof: end == size,
                })
            }
            Some(_) => Err(HostError::WrongKind(request.path.clone())),
        }
    }

    async fn list(
        &self,
        session: &HostSession,
        request: &ListEntries,
    ) -> Result<Listing, HostError> {
        request.validate()?;
        let mut state = self.lock();
        let host = state.host(session)?;
        let resolved = host.fs.resolve(&request.root, &request.path, true)?;
        match host.fs.node(&resolved) {
            None => Err(HostError::PathNotFound(request.path.clone())),
            Some(Node::Dir) => {
                let mut entries = host.fs.children(&resolved);
                let truncated = entries.len() > request.max_entries as usize;
                entries.truncate(request.max_entries as usize);
                Ok(Listing { entries, truncated })
            }
            Some(_) => Err(HostError::WrongKind(request.path.clone())),
        }
    }

    async fn find(
        &self,
        session: &HostSession,
        request: &FindFiles,
    ) -> Result<FoundFiles, HostError> {
        request.validate()?;
        let mut state = self.lock();
        let host = state.host(session)?;
        let resolved = host.fs.resolve(&request.root, &request.path, true)?;
        if !matches!(host.fs.node(&resolved), Some(Node::Dir)) {
            return Err(HostError::WrongKind(request.path.clone()));
        }
        let mut paths: Vec<RelPath> = host
            .fs
            .files_below(&request.root, &resolved)
            .into_iter()
            .map(|(path, _)| path)
            .filter(|path| glob_matches(&request.glob, path.as_str()))
            .collect();
        let truncated = paths.len() > request.max_results as usize;
        paths.truncate(request.max_results as usize);
        Ok(FoundFiles { paths, truncated })
    }

    async fn search(
        &self,
        session: &HostSession,
        request: &SearchFiles,
    ) -> Result<SearchOutput, HostError> {
        request.validate()?;
        let mut state = self.lock();
        let host = state.host(session)?;
        let resolved = host.fs.resolve(&request.root, &request.path, true)?;
        if !matches!(host.fs.node(&resolved), Some(Node::Dir)) {
            return Err(HostError::WrongKind(request.path.clone()));
        }
        let mut matches = Vec::new();
        for (path, bytes) in host.fs.files_below(&request.root, &resolved) {
            matches.extend(search_lines(
                &path,
                bytes,
                &request.needle,
                request.case_sensitive,
            ));
        }
        let truncated = matches.len() > request.max_matches as usize;
        matches.truncate(request.max_matches as usize);
        Ok(SearchOutput { matches, truncated })
    }

    async fn write_file(
        &self,
        session: &HostSession,
        request: &WriteFile,
    ) -> Result<WriteReceipt, HostError> {
        request.validate()?;
        let mut state = self.lock();
        let now = state.clock_ms as i64;
        let host = state.host(session)?;
        let resolved = host.fs.resolve(&request.root, &request.path, true)?;
        let parent =
            resolved.rsplit_once('/').map_or(
                "/",
                |(parent, _)| {
                    if parent.is_empty() { "/" } else { parent }
                },
            );
        if !matches!(host.fs.node(parent), Some(Node::Dir)) {
            return Err(HostError::PathNotFound(request.path.clone()));
        }
        let current = match host.fs.node(&resolved) {
            None => None,
            Some(Node::File { bytes, .. }) => Some(Sha256::of(bytes)),
            Some(_) => return Err(HostError::WrongKind(request.path.clone())),
        };
        let holds = match (&request.expect, &current) {
            (WriteExpectation::Any, _) => true,
            (WriteExpectation::Absent, current) => current.is_none(),
            (WriteExpectation::Sha256(expected), Some(current)) => expected == current,
            (WriteExpectation::Sha256(_), None) => false,
        };
        if !holds {
            return Err(HostError::WriteConflict(request.path.clone()));
        }
        host.fs.set(
            resolved,
            Node::File {
                bytes: request.bytes.clone(),
                modified_ms: now,
            },
        );
        Ok(WriteReceipt {
            size: request.bytes.len() as u64,
            sha256: Sha256::of(&request.bytes),
        })
    }
}
