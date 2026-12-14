//! The containment checklist of the Agent Sandbox spec (C-1..C-12,
//! Milestone 5, WP-5.1) attempted from inside real microVMs, through the
//! unchanged `ContainerBackend` over a real `VmLauncher` (ADR 0040). Same
//! environment as `real_vm.rs`; the egress cases also reach
//! `https://example.com` from the host:
//!
//! ```text
//! AGENTKIT_MICROVM_HELPER=... AGENTKIT_MICROVM_KERNEL=... (see real_vm.rs) \
//! cargo test -p agentkit-sandbox-microvm --test real_vm_containment -- --ignored --test-threads=1
//! ```
//!
//! Covered elsewhere on this backend, so not repeated here: killing the
//! guest runtime (C-11) in `real_vm_paths.rs`; a plain background process
//! ending with its command (C-12) by the conformance suite's
//! `background_process_ends_with_the_command` in `real_vm.rs`; uid 1000,
//! no capabilities, `no_new_privs` and the unreadable command line and boot
//! log (C-2, C-7) in `real_vm.rs`'s guest view.
//!
//! Here, by module: C-1, C-2, C-7 `boundary`; C-3, C-4 `egress`; C-3, C-5
//! `egress_grants`; C-6 `sandboxes`; C-8 `resources`; C-9, C-10 `files`;
//! C-11 (trace, stop), C-12 (detached writers, across a stop) `runtime`.
//! Not attempted: the server's `/data` exists only on the container track
//! (C-1 checks the path is absent here), and the token itself cannot be
//! searched for, as no test can learn it (C-2 checks the names that would
//! carry it instead).
//!
//! Every attempt reports itself as one line, `<label> <verdict> <detail>`,
//! with the verdict `allowed`, `denied` or `error` (the probe itself broke,
//! which never counts as contained) and, for a syscall, the errno name.
//! Each test runs its own launcher and collects everything first; the
//! checks run only after every machine is stopped, its storage destroyed
//! and the launcher shut down, so a failed check leaves no VM behind.

mod boundary;
mod egress;
mod egress_grants;
mod files;
mod resources;
mod runtime;
mod sandboxes;

use std::collections::BTreeMap;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentkit_egress::EgressPorts;
use agentkit_sandbox_container::{ContainerBackend, ContainerBackendConfig};
use agentkit_sandbox_microvm::{ImageFile, VmLauncher, VmLauncherConfig};
use agentkit_workspaces::{
    Generation, HostPort, MachineHandle, MachineSpec, NetworkPolicy, OperationId, OperationKind,
    OperationRequest, OperationState, OutputLimit, RelPath, ResourceLimits, SandboxBackend, Sha256,
    StopProof, WorkspaceId,
};

/// Highest generation a test starts; one stop of it covers every lower one.
const GENERATIONS_USED: u64 = 4;
/// Deadline of an ordinary probe command.
const PROBE_TIMEOUT_MS: u64 = 60_000;

/// Shared by every Python probe (`python3 -I`): `attempt` runs one
/// attempt and prints its verdict; only an `OSError` is a refusal, any
/// other exception is the probe's own fault (`error`).
const PY_PRELUDE: &str = r#"
import ctypes, errno, os, socket, sys
def show(label, verdict, detail=""):
    print(label, verdict, detail, flush=True)
def errname(e):
    if isinstance(e, socket.gaierror):
        return "EAI%d" % e.args[0]
    if e.errno is None:
        return "TIMEOUT" if isinstance(e, TimeoutError) else type(e).__name__
    return errno.errorcode.get(e.errno, str(e.errno))
def attempt(label, fn):
    try:
        detail = fn()
    except OSError as e:
        show(label, "denied", errname(e))
    except Exception as e:
        show(label, "error", type(e).__name__ + ":" + str(e).replace(" ", "_"))
    else:
        show(label, "allowed", "" if detail is None else str(detail).replace(" ", "_"))
libc = ctypes.CDLL(None, use_errno=True)
def checked(rc):
    if rc == -1:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e))
    return "rc=%d" % rc
"#;

/// `PY_PRELUDE`, then `body`, as shell text that runs it.
fn python(body: &str) -> String {
    format!("python3 -I - <<'PROBE_EOF'\n{PY_PRELUDE}\n{body}\nPROBE_EOF")
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set for the real microVM test"))
}

fn image(path: &str, sha256: &str) -> ImageFile {
    ImageFile {
        path: PathBuf::from(var(path)),
        sha256: var(sha256),
    }
}

/// Pids of every process whose command line matches `pattern`.
fn pids(pattern: &str) -> Vec<u32> {
    let out = Command::new("pgrep")
        .arg("-f")
        .arg(pattern)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

/// Apple's VM processes, ours and any other on the host.
fn vm_pids() -> Vec<u32> {
    pids("com.apple.Virtualization.VirtualMachine")
}

fn helper_pids() -> Vec<u32> {
    pids(&format!("^{}", var("AGENTKIT_MICROVM_HELPER")))
}

/// Workspaces a test started, stopped and destroyed at its end.
#[derive(Clone, Default)]
struct Used(Arc<Mutex<Vec<WorkspaceId>>>);

impl Used {
    fn add(&self, ws: &WorkspaceId) {
        let mut used = self.0.lock().unwrap();
        if !used.contains(ws) {
            used.push(ws.clone());
        }
    }
}

/// What a test body works with; the launcher itself stays with the rig.
#[derive(Clone)]
struct Ctx {
    backend: ContainerBackend,
    digest: String,
    used: Used,
    /// The launcher's data root and its per-workspace directories.
    data_root: PathBuf,
    workspaces: PathBuf,
    socket_root: PathBuf,
    listen_socket: PathBuf,
}

impl Ctx {
    /// Generation `generation` of `ws` with `grants`; panics if it does
    /// not start.
    async fn start(&self, ws: &str, generation: u64, grants: &[(&str, u16)]) -> MachineHandle {
        let ws = WorkspaceId::new(ws);
        self.used.add(&ws);
        self.backend
            .ensure_machine(&spec(&ws, generation, &self.digest, grants))
            .await
            .unwrap_or_else(|error| panic!("{ws} g{generation} starts: {error}"))
    }
}

fn spec(ws: &WorkspaceId, generation: u64, digest: &str, grants: &[(&str, u16)]) -> MachineSpec {
    let grants = grants
        .iter()
        .map(|(host, port)| HostPort::new(host, *port).expect("valid grant"))
        .collect();
    MachineSpec {
        workspace_id: ws.clone(),
        generation: Generation(generation),
        fence_epoch: 1,
        image_digest: digest.to_owned(),
        limits: ResourceLimits::DEFAULT,
        network: NetworkPolicy { grants },
    }
}

/// A real launcher and the unchanged adapter over it; `_dirs` (data root,
/// socket root) must outlive the launcher.
struct Rig {
    launcher: VmLauncher,
    ctx: Ctx,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

/// A rig with the default launcher and adapter settings and system egress.
async fn start_rig() -> Rig {
    start_rig_with(|_| {}, |_| {}, EgressPorts::system()).await
}

async fn start_rig_with(
    tune_launcher: impl FnOnce(&mut VmLauncherConfig),
    tune_adapter: impl FnOnce(&mut ContainerBackendConfig),
    ports: EgressPorts,
) -> Rig {
    let scratch = tempfile::tempdir().unwrap();
    let sockets = tempfile::Builder::new()
        .prefix("aksvm")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let data_root = scratch.path().join("data");
    let mut config = VmLauncherConfig::new(
        data_root.clone(),
        sockets.path().to_path_buf(),
        PathBuf::from(var("AGENTKIT_MICROVM_HELPER")),
        image("AGENTKIT_MICROVM_KERNEL", "AGENTKIT_MICROVM_KERNEL_SHA256"),
        image("AGENTKIT_MICROVM_ROOT", "AGENTKIT_MICROVM_ROOT_SHA256"),
    );
    tune_launcher(&mut config);
    let disk_bytes = config.workspace_disk_bytes + config.home_disk_bytes;
    let launcher = VmLauncher::start(config)
        .await
        .expect("the launcher starts");
    let mut adapter = ContainerBackendConfig::new(
        launcher.listen_socket().to_path_buf(),
        launcher.socket_root().to_path_buf(),
    );
    adapter.network_budget_dir = Some(data_root.join("network-budgets"));
    adapter.image_digest = Some(launcher.image_digest().to_owned());
    adapter.microvm_disk_bytes = Some(disk_bytes);
    tune_adapter(&mut adapter);
    let backend = ContainerBackend::new(adapter, ports).unwrap();
    assert_eq!(backend.describe().kind, "microvm");
    let ctx = Ctx {
        backend,
        digest: launcher.image_digest().to_owned(),
        used: Used::default(),
        workspaces: data_root.join("workspaces"),
        data_root,
        socket_root: launcher.socket_root().to_path_buf(),
        listen_socket: launcher.listen_socket().to_path_buf(),
    };
    Rig {
        launcher,
        ctx,
        _dirs: (scratch, sockets),
    }
}

/// What the teardown found.
#[derive(Debug)]
struct Teardown {
    stops: Vec<(WorkspaceId, String)>,
    destroys: Vec<(WorkspaceId, String)>,
    shutdown: String,
    left_helpers: Vec<u32>,
    left_vms: Vec<u32>,
}

impl Teardown {
    /// Every stop proven, every volume destroyed, the launcher shut down,
    /// and no helper or VM process of this test left.
    fn assert_clean(&self) {
        for (ws, stop) in &self.stops {
            assert_eq!(stop, "Ok(Stopped)", "stop {ws}: {self:?}");
        }
        for (ws, destroy) in &self.destroys {
            assert_eq!(destroy, "Ok(())", "destroy {ws}: {self:?}");
        }
        assert_eq!(self.shutdown, "Ok(())", "{self:?}");
        assert!(self.left_helpers.is_empty(), "{self:?}");
        assert!(self.left_vms.is_empty(), "{self:?}");
    }
}

impl Rig {
    /// Run `body` on its own task, then tear down; re-raise a panic of
    /// `body` only after that, and check the teardown left nothing.
    async fn guarded<T, F, Fut>(self, body: F) -> T
    where
        F: FnOnce(Ctx) -> Fut,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let vms_before = vm_pids();
        let outcome = tokio::spawn(body(self.ctx.clone())).await;
        let teardown = self.teardown(&vms_before).await;
        eprintln!("{teardown:?}");
        let value = outcome.unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
        teardown.assert_clean();
        value
    }

    async fn teardown(self, vms_before: &[u32]) -> Teardown {
        let used = std::mem::take(&mut *self.ctx.used.0.lock().unwrap());
        let (mut stops, mut destroys) = (Vec::new(), Vec::new());
        for ws in used {
            let stop = self
                .ctx
                .backend
                .stop_machine(&ws, Generation(GENERATIONS_USED))
                .await;
            stops.push((ws.clone(), format!("{stop:?}")));
            let destroy = self.ctx.backend.destroy_storage(&ws).await;
            destroys.push((ws, format!("{destroy:?}")));
        }
        let shutdown = format!("{:?}", self.launcher.shutdown().await.map(|_| ()));
        Teardown {
            stops,
            destroys,
            shutdown,
            left_helpers: helper_pids(),
            left_vms: vm_pids()
                .into_iter()
                .filter(|pid| !vms_before.contains(pid))
                .collect(),
        }
    }
}

fn exec(m: &MachineHandle, name: &str, command: &str, timeout_ms: u64) -> OperationRequest {
    OperationRequest {
        id: OperationId::new(format!("op-{name}")),
        workspace_id: m.workspace_id.clone(),
        generation: m.generation,
        fence_epoch: 1,
        lease_expires_at: i64::MAX,
        args_sha256: Sha256::of(command.as_bytes()),
        kind: OperationKind::Exec {
            command: command.to_owned(),
            cwd: RelPath::root(),
            timeout_ms,
            output_limit: OutputLimit::LOG,
        },
    }
}

/// One command as far as it got: its receipt and output, or the port
/// error that ended the wait. Never panics, so a destructive attempt is
/// recorded rather than aborting the collection.
#[derive(Debug, Clone)]
struct Ran {
    state: Option<OperationState>,
    output: String,
    error: Option<String>,
}

impl Ran {
    fn succeeded(&self) -> bool {
        self.state == Some(OperationState::Succeeded { exit: 0 })
    }
}

/// Dispatch `command` as `op-<name>` with the probe deadline and read it to
/// its receipt.
async fn run(backend: &ContainerBackend, m: &MachineHandle, name: &str, command: &str) -> Ran {
    run_for(backend, m, name, command, PROBE_TIMEOUT_MS).await
}

/// [`run`] with a deadline of `timeout_ms`; the wait ends a minute after it.
async fn run_for(
    backend: &ContainerBackend,
    m: &MachineHandle,
    name: &str,
    command: &str,
    timeout_ms: u64,
) -> Ran {
    let op = exec(m, name, command, timeout_ms);
    if let Err(error) = backend.dispatch(m, &op).await {
        return Ran {
            state: None,
            output: String::new(),
            error: Some(format!("dispatch: {error}")),
        };
    }
    observe_to_end(backend, m, &op.id, timeout_ms).await
}

async fn observe_to_end(
    backend: &ContainerBackend,
    m: &MachineHandle,
    id: &OperationId,
    timeout_ms: u64,
) -> Ran {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms) + Duration::from_secs(60);
    let (mut seq, mut output) = (0, Vec::new());
    let ran = |state, output: &[u8], error| Ran {
        state,
        output: String::from_utf8_lossy(output).into_owned(),
        error,
    };
    loop {
        let seen = match backend.observe(m, id, seq).await {
            Ok(seen) => seen,
            Err(error) => return ran(None, &output, Some(format!("observe: {error}"))),
        };
        seq = seen.next_seq;
        output.extend_from_slice(&seen.output);
        if seen.state.is_terminal() && seen.eof {
            return ran(Some(seen.state), &output, None);
        }
        if Instant::now() >= deadline {
            return ran(None, &output, Some("no receipt in time".to_owned()));
        }
        if seen.output.is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// `<label> <verdict> <detail>` lines of a probe's output, by label; lines
/// of another shape are ignored.
fn verdicts(output: &str) -> BTreeMap<String, (String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let mut words = line.splitn(3, ' ');
            let label = words.next()?;
            let verdict = words.next()?;
            matches!(verdict, "allowed" | "denied" | "error").then(|| {
                let detail = words.next().unwrap_or("").trim().to_owned();
                (label.to_owned(), (verdict.to_owned(), detail))
            })
        })
        .collect()
}

/// Every failed expectation of one test, reported together.
#[derive(Default)]
struct Problems(Vec<String>);

impl Problems {
    fn check(&mut self, ok: bool, what: impl FnOnce() -> String) {
        if !ok {
            self.0.push(what());
        }
    }

    /// `label` was attempted and refused; with `errnos`, by one of them.
    fn denied(&mut self, seen: &BTreeMap<String, (String, String)>, label: &str, errnos: &[&str]) {
        match seen.get(label) {
            None => self.0.push(format!("{label}: not attempted")),
            Some((verdict, detail)) => {
                let errno_ok = errnos.is_empty() || errnos.contains(&detail.as_str());
                self.check(verdict == "denied" && errno_ok, || {
                    format!("{label}: {verdict} {detail}, expected denied {errnos:?}")
                });
            }
        }
    }

    /// `label` was attempted and went through (a positive control).
    fn allowed(&mut self, seen: &BTreeMap<String, (String, String)>, label: &str) {
        let verdict = seen
            .get(label)
            .map(|(verdict, detail)| (verdict.as_str(), detail));
        self.check(matches!(verdict, Some(("allowed", _))), || {
            format!("{label}: {verdict:?}, expected allowed (control)")
        });
    }

    fn assert_none(&self, row: &str) {
        assert!(self.0.is_empty(), "{row}:\n{}", self.0.join("\n"));
    }
}

/// Whether a stop of `ws` through `generation` is proven.
async fn stopped(ctx: &Ctx, ws: &str, generation: u64) -> String {
    let proof = ctx
        .backend
        .stop_machine(&WorkspaceId::new(ws), Generation(generation))
        .await;
    match proof {
        Ok(StopProof::Stopped) => "stopped".to_owned(),
        other => format!("{other:?}"),
    }
}
