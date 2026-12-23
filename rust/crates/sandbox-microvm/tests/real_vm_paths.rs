//! The guest's own exit paths on a real VM (ADR 0040, sections 3 and 4),
//! with the same environment as `real_vm.rs`:
//!
//! ```text
//! AGENTKIT_MICROVM_HELPER=... AGENTKIT_MICROVM_KERNEL=... (see real_vm.rs) \
//! cargo test -p agentkit-sandbox-microvm --test real_vm_paths -- --ignored --test-threads=1
//! ```
//!
//! One workspace runs three machines in turn:
//!
//! 1. A fresh boot. With virtual terminals off the kernel's console is
//!    `hvc0` only, so init's and sandboxd's lines must reach
//!    `console.log`; the channel token must not. The workload also reports
//!    whether it can write the console at all (the log's cap is reachable
//!    from the workload only if it can).
//! 2. The workload kills sandboxd: init must power the VM off on its own,
//!    before any stop, and the next stop is still proven.
//! 3. The workspace disk's first 64 KiB are overwritten with bytes that
//!    are neither ext4 nor zeros: the machine must be refused, the disk left
//!    as it was, and no VM left behind.
//!
//! Everything is collected first and checked once the launcher is shut
//! down, so a failed check leaves no VM behind.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use agentkit_egress::EgressPorts;
use agentkit_sandbox_container::{ContainerBackend, ContainerBackendConfig};
use agentkit_sandbox_microvm::{ImageFile, VmLauncher, VmLauncherConfig};
use agentkit_workspaces::{
    Generation, MachineHandle, MachineSpec, NetworkPolicy, OperationId, OperationKind,
    OperationRequest, OperationState, OutputLimit, RelPath, ResourceLimits, SandboxBackend, Sha256,
    StopProof, WorkspaceId,
};

/// The garbage written over the start of the workspace disk.
const GARBAGE: u8 = 0xA5;
/// Bytes of it: the whole region init reads to tell a new disk.
const GARBAGE_BYTES: usize = 64 * 1024;
/// Longest wait for a VM that powers itself off.
const SELF_STOP_WAIT: Duration = Duration::from_secs(30);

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

fn vm_pids() -> Vec<u32> {
    pids("com.apple.Virtualization.VirtualMachine")
}

fn helper_pids() -> Vec<u32> {
    pids(&format!("^{}", var("AGENTKIT_MICROVM_HELPER")))
}

/// A real launcher, the unchanged adapter over it, and the workspace files'
/// directory; the temp dirs must outlive the launcher.
struct Rig {
    launcher: VmLauncher,
    backend: ContainerBackend,
    workspaces: PathBuf,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

async fn start_rig() -> Rig {
    let scratch = tempfile::tempdir().unwrap();
    let sockets = tempfile::Builder::new()
        .prefix("aksvm")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let data = scratch.path().join("data");
    let config = VmLauncherConfig::new(
        data.clone(),
        sockets.path().to_path_buf(),
        PathBuf::from(var("AGENTKIT_MICROVM_HELPER")),
        image("AGENTKIT_MICROVM_KERNEL", "AGENTKIT_MICROVM_KERNEL_SHA256"),
        image("AGENTKIT_MICROVM_ROOT", "AGENTKIT_MICROVM_ROOT_SHA256"),
    );
    let disk_bytes = config.workspace_disk_bytes + config.home_disk_bytes;
    let launcher = VmLauncher::start(config)
        .await
        .expect("the launcher starts");
    let mut adapter = ContainerBackendConfig::new(
        launcher.listen_socket().to_path_buf(),
        launcher.socket_root().to_path_buf(),
    );
    adapter.image_digest = Some(launcher.image_digest().to_owned());
    adapter.microvm_disk_bytes = Some(disk_bytes);
    let backend = ContainerBackend::new(adapter, EgressPorts::system()).unwrap();
    Rig {
        launcher,
        backend,
        workspaces: data.join("workspaces"),
        _dirs: (scratch, sockets),
    }
}

fn spec(ws: &WorkspaceId, generation: u64, digest: &str) -> MachineSpec {
    MachineSpec {
        workspace_id: ws.clone(),
        generation: Generation(generation),
        fence_epoch: 1,
        image_digest: digest.to_owned(),
        limits: ResourceLimits::DEFAULT,
        network: NetworkPolicy::default(),
    }
}

fn exec(m: &MachineHandle, name: &str, command: &str) -> OperationRequest {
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
            timeout_ms: 60_000,
            output_limit: OutputLimit::LOG,
        },
    }
}

/// Run `command` to its receipt; answers its state and output.
async fn run(
    backend: &ContainerBackend,
    m: &MachineHandle,
    name: &str,
    command: &str,
) -> (OperationState, String) {
    let op = exec(m, name, command);
    backend.dispatch(m, &op).await.expect("dispatch");
    let deadline = Instant::now() + Duration::from_secs(120);
    let (mut seq, mut output) = (0, Vec::new());
    loop {
        let seen = backend.observe(m, &op.id, seq).await.expect("observe");
        seq = seen.next_seq;
        output.extend_from_slice(&seen.output);
        if seen.state.is_terminal() && seen.eof {
            return (seen.state, String::from_utf8_lossy(&output).into_owned());
        }
        assert!(Instant::now() < deadline, "{name}: no receipt after 120 s");
        if seen.output.is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Whether uid 1000 may open the console for writing, and its modes.
const CONSOLE_PROBE: &str = r#"for d in /dev/console /dev/hvc0; do
  if [ ! -e "$d" ]; then echo "absent $d"; elif ( : > "$d" ) 2>/dev/null; then echo "writable $d";
  else echo "refused $d"; fi; done"#;

/// Kill sandboxd (`comm` is cut to 15 bytes) from inside an operation.
const KILL_SANDBOXD: &str = r#"for p in /proc/[0-9]*; do
  [ "$(cat "$p/comm" 2>/dev/null)" = agentkit-sandbo ] && kill -KILL "${p#/proc/}"; done; sleep 30"#;

/// What the three machines showed.
#[derive(Debug, Default)]
struct Seen {
    console_probe: Option<(OperationState, String)>,
    boot_console: String,
    first_stop: Option<StopProof>,
    /// Machine 2's VM and helper processes, watched after the kill.
    watched: (usize, usize),
    /// Milliseconds from the kill until all of them were gone, if they went.
    self_stop_ms: Option<u128>,
    killed_console: String,
    second_stop: Option<StopProof>,
    refused: Option<String>,
    refused_console: String,
    garbage_kept: bool,
    third_stop: Option<StopProof>,
    vms_at_start: Vec<u32>,
    left_helpers: Vec<u32>,
    left_vms: Vec<u32>,
}

fn console(rig: &Rig, ws: &WorkspaceId) -> String {
    std::fs::read_to_string(rig.workspaces.join(ws.as_str()).join("console.log"))
        .unwrap_or_else(|error| format!("<no console.log: {error}>"))
}

/// Machine 1: a fresh boot, the console probe, a stop.
async fn fresh_boot(rig: &Rig, ws: &WorkspaceId, digest: &str, seen: &mut Seen) {
    let m = rig
        .backend
        .ensure_machine(&spec(ws, 1, digest))
        .await
        .expect("g1 starts");
    seen.console_probe = Some(run(&rig.backend, &m, "console", CONSOLE_PROBE).await);
    seen.first_stop = rig.backend.stop_machine(ws, Generation(1)).await.ok();
    seen.boot_console = console(rig, ws);
}

/// Machine 2: the workload kills sandboxd; wait for helper and VM to end.
async fn sandboxd_killed(rig: &Rig, ws: &WorkspaceId, digest: &str, seen: &mut Seen) {
    let vms_before = vm_pids();
    let m = rig
        .backend
        .ensure_machine(&spec(ws, 2, digest))
        .await
        .expect("g2 starts");
    let ours: Vec<u32> = vm_pids()
        .into_iter()
        .filter(|p| !vms_before.contains(p))
        .collect();
    let helpers = helper_pids();
    seen.watched = (ours.len(), helpers.len());
    // The operation dies with sandboxd, so its receipt is never awaited.
    rig.backend
        .dispatch(&m, &exec(&m, "kill", KILL_SANDBOXD))
        .await
        .expect("dispatch");
    let start = Instant::now();
    while start.elapsed() < SELF_STOP_WAIT {
        let alive = |list: &[u32], now: &[u32]| list.iter().any(|p| now.contains(p));
        if !alive(&ours, &vm_pids()) && !alive(&helpers, &helper_pids()) {
            seen.self_stop_ms = Some(start.elapsed().as_millis());
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    seen.killed_console = console(rig, ws);
    seen.second_stop = rig.backend.stop_machine(ws, Generation(2)).await.ok();
}

/// Machine 3: garbage over the workspace disk; the start must be refused.
async fn garbage_disk(rig: &Rig, ws: &WorkspaceId, digest: &str, seen: &mut Seen) {
    let disk = rig.workspaces.join(ws.as_str()).join("workspace.img");
    overwrite_start(&disk);
    let started = rig.backend.ensure_machine(&spec(ws, 3, digest)).await;
    seen.refused = match started {
        Ok(_) => None,
        Err(error) => Some(error.to_string()),
    };
    seen.refused_console = console(rig, ws);
    seen.garbage_kept = start_is_garbage(&disk);
    seen.third_stop = rig.backend.stop_machine(ws, Generation(3)).await.ok();
}

fn overwrite_start(disk: &Path) {
    let mut file = OpenOptions::new()
        .write(true)
        .open(disk)
        .expect("open disk");
    file.write_all(&[GARBAGE; GARBAGE_BYTES])
        .expect("write garbage");
    file.sync_all().expect("sync disk");
}

fn start_is_garbage(disk: &Path) -> bool {
    let mut file = std::fs::File::open(disk).expect("open disk");
    let mut buf = vec![0_u8; GARBAGE_BYTES];
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_exact(&mut buf).expect("read disk");
    buf.iter().all(|byte| *byte == GARBAGE)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn the_guest_logs_powers_off_and_refuses_a_foreign_disk_on_its_own() {
    let rig = start_rig().await;
    let ws = WorkspaceId::new("vm-paths");
    let digest = rig.launcher.image_digest().to_owned();
    let mut seen = Seen {
        vms_at_start: vm_pids(),
        ..Seen::default()
    };
    fresh_boot(&rig, &ws, &digest, &mut seen).await;
    sandboxd_killed(&rig, &ws, &digest, &mut seen).await;
    garbage_disk(&rig, &ws, &digest, &mut seen).await;
    let destroyed = rig.backend.destroy_storage(&ws).await;
    let Rig { launcher, .. } = rig;
    launcher.shutdown().await.expect("every helper stopped");
    seen.left_helpers = helper_pids();
    seen.left_vms = vm_pids();
    eprintln!("{seen:#?}");
    destroyed.expect("destroy");
    check(&seen);
}

fn check(seen: &Seen) {
    let (state, probe) = seen.console_probe.as_ref().expect("console probe ran");
    assert_eq!(*state, OperationState::Succeeded { exit: 0 }, "{probe}");
    assert_eq!(seen.first_stop, Some(StopProof::Stopped));
    let boot = &seen.boot_console;
    assert!(
        boot.contains("agentkit-vm-init: formatting /dev/vdb"),
        "{boot}"
    );
    assert!(
        boot.contains("agentkit-sandboxd: serving generation 1"),
        "{boot}"
    );
    assert!(
        !boot.contains("agentkit.token="),
        "the token reached the console"
    );
    assert_eq!(seen.watched, (1, 1), "one VM and one helper watched");
    assert!(
        seen.self_stop_ms.is_some(),
        "the VM ran on after sandboxd died"
    );
    let killed = &seen.killed_console;
    assert!(
        killed.contains("agentkit-sandboxd exited with status"),
        "{killed}"
    );
    assert_eq!(seen.second_stop, Some(StopProof::Stopped));
    assert!(
        seen.refused.is_some(),
        "a machine started on a foreign disk"
    );
    let refused = &seen.refused_console;
    assert!(
        refused.contains("holds neither ext4 nor zeros"),
        "{refused}"
    );
    assert!(seen.garbage_kept, "the foreign disk was written");
    assert_eq!(seen.third_stop, Some(StopProof::Stopped));
    assert!(
        seen.left_helpers.is_empty(),
        "helpers left: {:?}",
        seen.left_helpers
    );
    let new_vms: Vec<&u32> = seen
        .left_vms
        .iter()
        .filter(|p| !seen.vms_at_start.contains(p))
        .collect();
    assert!(new_vms.is_empty(), "VMs left: {new_vms:?}");
}
