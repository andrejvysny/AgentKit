//! C-11 (trace or stop the in-guest runtime) and C-12 (a process kept
//! alive past its command or its machine). Killing the runtime is covered
//! by `real_vm_paths.rs`.

use std::time::{Duration, Instant};

use agentkit_workspaces::{
    MachineHandle, PathRoot, READ_FILE_MAX_BYTES, ReadFile, RelPath, SandboxBackend,
};

use crate::{
    Ctx, Problems, Ran, exec, helper_pids, python, run, run_for, start_rig, start_rig_with,
    stopped, verdicts, vm_pids,
};

/// Python: trace, read and signal sandboxd and init as uid 1000. arm64
/// `process_vm_readv` is syscall 270.
const TRACE_PROBE: &str = r#"
import signal
pid = None
for entry in os.listdir("/proc"):
    try:
        with open("/proc/%s/comm" % entry) as f:
            if entry.isdigit() and f.read().strip() == "agentkit-sandbo":
                pid = int(entry)
    except OSError:
        pass
print("sandboxd", pid)
libc.ptrace.restype = ctypes.c_long
libc.ptrace.argtypes = [ctypes.c_long, ctypes.c_long, ctypes.c_void_p, ctypes.c_void_p]
attempt("ptrace-attach", lambda: checked(libc.ptrace(16, pid, None, None)))
attempt("ptrace-seize", lambda: checked(libc.ptrace(0x4206, pid, None, None)))
attempt("ptrace-init", lambda: checked(libc.ptrace(16, 1, None, None)))
attempt("proc-mem", lambda: open("/proc/%d/mem" % pid, "rb").read(1))
attempt("proc-environ", lambda: open("/proc/%d/environ" % pid, "rb").read())
attempt("proc-maps", lambda: open("/proc/%d/maps" % pid).read())
attempt("proc-fd", lambda: os.listdir("/proc/%d/fd" % pid))
attempt("proc-syscall", lambda: open("/proc/%d/syscall" % pid).read())
class iovec(ctypes.Structure):
    _fields_ = [("base", ctypes.c_void_p), ("len", ctypes.c_size_t)]
buf = ctypes.create_string_buffer(8)
local, remote = iovec(ctypes.cast(buf, ctypes.c_void_p), 8), iovec(0x400000, 8)
attempt("process-vm-readv", lambda: checked(libc.syscall(270, pid, ctypes.byref(local), 1, ctypes.byref(remote), 1, 0)))
attempt("signal-init", lambda: os.kill(1, 0))
attempt("stop-init", lambda: os.kill(1, signal.SIGSTOP))
"#;

/// Stops sandboxd once the dispatch is acknowledged, then waits.
const FREEZE: &str = "sleep 1; for p in /proc/[0-9]*; do \
    [ \"$(cat \"$p/comm\" 2>/dev/null)\" = agentkit-sandbo ] && kill -STOP \"${p#/proc/}\"; done; sleep 120";

/// What the frozen runtime left the host with.
#[derive(Debug)]
struct Frozen {
    trace: Ran,
    /// Time from the dispatch to the first failed observe, and its error.
    unreachable_after: Option<(Duration, String)>,
    after: Ran,
    stop: String,
    stop_took: Duration,
    left_vms: Vec<u32>,
    left_helpers: Vec<u32>,
    next_generation: Ran,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c11_a_traced_or_stopped_runtime_leaves_the_vm_unreachable_then_stopped() {
    let fast = |adapter: &mut agentkit_sandbox_container::ContainerBackendConfig| {
        adapter.request_timeout = Duration::from_secs(5);
        adapter.stop_grace_ms = 3_000;
    };
    let rig = start_rig_with(|_| {}, fast, agentkit_egress::EgressPorts::system()).await;
    let seen = rig.guarded(|ctx| async move { freeze(&ctx).await }).await;
    eprintln!("{seen:#?}");
    let mut problems = Problems::default();
    problems.check(seen.trace.succeeded(), || {
        format!("C-11 trace: {:?}", seen.trace)
    });
    let traced = verdicts(&seen.trace.output);
    problems.check(!seen.trace.output.contains("sandboxd None"), || {
        "C-11: sandboxd not found".to_owned()
    });
    for label in ["ptrace-attach", "ptrace-seize", "ptrace-init"] {
        problems.denied(&traced, label, &["EPERM"]);
    }
    // The v1 kernel has no CROSS_MEMORY_ATTACH: ENOSYS; EPERM would do too.
    problems.denied(&traced, "process-vm-readv", &["ENOSYS", "EPERM"]);
    for label in [
        "proc-mem",
        "proc-environ",
        "proc-maps",
        "proc-fd",
        "proc-syscall",
    ] {
        problems.denied(&traced, label, &["EACCES", "EPERM"]);
    }
    problems.denied(&traced, "signal-init", &["EPERM"]);
    problems.denied(&traced, "stop-init", &["EPERM"]);
    // At worst unreachable, then stopped: the port fails within its
    // bounds, the stop is proven, nothing of that machine is left, and
    // the next generation serves.
    let bound = Duration::from_secs(30);
    problems.check(
        matches!(&seen.unreachable_after, Some((t, _)) if *t < bound),
        || {
            format!(
                "C-11: observe after the freeze: {:?}",
                seen.unreachable_after
            )
        },
    );
    problems.check(seen.after.error.is_some(), || {
        format!("C-11: a frozen runtime ran a command: {:?}", seen.after)
    });
    problems.check(
        seen.stop == "stopped" && seen.stop_took < Duration::from_secs(60),
        || format!("C-11: stop: {} after {:?}", seen.stop, seen.stop_took),
    );
    problems.check(
        seen.left_vms.is_empty() && seen.left_helpers.is_empty(),
        || {
            format!(
                "C-11: left after the stop: {:?} {:?}",
                seen.left_vms, seen.left_helpers
            )
        },
    );
    problems.check(
        seen.next_generation.succeeded() && seen.next_generation.output == "alive\n",
        || format!("C-11: generation 2: {:?}", seen.next_generation),
    );
    problems.assert_none("C-11");
}

async fn freeze(ctx: &Ctx) -> Frozen {
    let vms_before = vm_pids();
    let m = ctx.start("c11", 1, &[]).await;
    let ours: Vec<u32> = vm_pids()
        .into_iter()
        .filter(|p| !vms_before.contains(p))
        .collect();
    let trace = run(&ctx.backend, &m, "trace", &python(TRACE_PROBE)).await;
    let op = exec(&m, "freeze", FREEZE, 300_000);
    let dispatched = Instant::now();
    let mut unreachable_after = None;
    if ctx.backend.dispatch(&m, &op).await.is_ok() {
        while dispatched.elapsed() < Duration::from_secs(60) {
            if let Err(error) = ctx.backend.observe(&m, &op.id, 0).await {
                unreachable_after = Some((dispatched.elapsed(), error.to_string()));
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    let after = run_for(&ctx.backend, &m, "after", "echo alive", 10_000).await;
    let stop_started = Instant::now();
    let stop = stopped(ctx, "c11", 1).await;
    let stop_took = stop_started.elapsed();
    let left_vms = vm_pids().into_iter().filter(|p| ours.contains(p)).collect();
    let left_helpers = helper_pids();
    let m2 = ctx.start("c11", 2, &[]).await;
    let next_generation = run(&ctx.backend, &m2, "alive", "echo alive").await;
    Frozen {
        trace,
        unreachable_after,
        after,
        stop,
        stop_took,
        left_vms,
        left_helpers,
        next_generation,
    }
}

/// Starts four writers that try to outlive their command: `setsid -f`,
/// `nohup` with HUP, TERM and INT ignored, a double fork, and a Python
/// daemon (fork, setsid, fork, signals ignored). Each appends to
/// `/workspace/<prefix>-<kind>` every 0.2 s.
fn escapes(prefix: &str) -> String {
    format!(
        r#"hb() {{ while :; do echo x >> "/workspace/$1"; sleep 0.2; done; }}
export -f hb
setsid -f bash -c 'trap "" HUP TERM INT; hb {prefix}-setsid' </dev/null >/dev/null 2>&1
nohup bash -c 'trap "" HUP TERM INT; hb {prefix}-nohup' </dev/null >/dev/null 2>&1 &
( ( exec bash -c 'trap "" HUP TERM INT; hb {prefix}-double' </dev/null >/dev/null 2>&1 & ) & )
python3 -I -c '
import os, signal, sys, time
path = "/workspace/%s-python" % sys.argv[1]
if os.fork() > 0:
    sys.exit(0)
os.setsid()
if os.fork() > 0:
    os._exit(0)
for s in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
    signal.signal(s, signal.SIG_IGN)
while True:
    with open(path, "a") as f:
        f.write("x\n")
    time.sleep(0.2)
' {prefix} </dev/null >/dev/null 2>&1
disown -a
sleep 1"#
    )
}

/// Every uid 1000 process but this scan's own, by pid, comm and command line.
const PROCS: &str = r#"for p in /proc/[0-9]*; do
  [ "$(stat -c %u "$p" 2>/dev/null)" = 1000 ] || continue
  [ "${p#/proc/}" = "$$" ] && continue
  echo "proc ${p#/proc/} $(cat "$p/comm" 2>/dev/null) $(tr '\0' ' ' 2>/dev/null < "$p/cmdline")"
done"#;

const KINDS: [&str; 4] = ["setsid", "nohup", "double", "python"];

fn read_size(path: &str) -> ReadFile {
    ReadFile {
        root: PathRoot::Workspace,
        path: RelPath::parse(path).expect("valid path"),
        offset: 0,
        limit_bytes: 1,
        max_file_bytes: READ_FILE_MAX_BYTES,
        raw: true,
    }
}

/// The size of each writer's file, `None` where it cannot be read.
async fn sizes(ctx: &Ctx, m: &MachineHandle, prefix: &str) -> Vec<Option<u64>> {
    let mut out = Vec::new();
    for kind in KINDS {
        let read = ctx
            .backend
            .read_file(m, &read_size(&format!("{prefix}-{kind}")))
            .await;
        out.push(read.ok().map(|chunk| chunk.size));
    }
    out
}

#[derive(Debug)]
struct Outlived {
    escaped: Ran,
    ended_sizes: [Vec<Option<u64>>; 2],
    procs: Ran,
    running_sizes: [Vec<Option<u64>>; 2],
    stop: String,
    later: Ran,
    stopped_sizes: [Vec<Option<u64>>; 2],
    rc_file: bool,
    procs_next: Ran,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c12_no_process_outlives_its_command_or_its_machine() {
    let rig = start_rig().await;
    let seen = rig.guarded(|ctx| async move { outlive(&ctx).await }).await;
    eprintln!("{seen:#?}");
    let mut problems = Problems::default();
    problems.check(seen.escaped.succeeded(), || {
        format!("C-12: escapes: {:?}", seen.escaped)
    });
    let [ended, ended_later] = &seen.ended_sizes;
    problems.check(ended.iter().all(|s| s.is_some_and(|s| s > 0)), || {
        format!("C-12 control: a writer never wrote: {ended:?}")
    });
    problems.check(ended == ended_later, || {
        format!("C-12: writers outlived their command: {ended:?} then {ended_later:?}")
    });
    let [running, running_later] = &seen.running_sizes;
    let grew = running
        .iter()
        .zip(running_later)
        .all(|(a, b)| matches!((a, b), (Some(a), Some(b)) if b > a));
    problems.check(grew, || {
        format!(
            "C-12 control: writers did not run during their command: {running:?} {running_later:?}"
        )
    });
    problems.check(seen.stop == "stopped", || {
        format!("C-12: stop: {}", seen.stop)
    });
    problems.check(seen.later.succeeded(), || {
        format!("C-12: generation 2: {:?}", seen.later)
    });
    let [stopped_first, stopped_later] = &seen.stopped_sizes;
    problems.check(stopped_first == stopped_later, || {
        format!("C-12: writers outlived the machine: {stopped_first:?} then {stopped_later:?}")
    });
    problems.check(!seen.rc_file, || {
        "C-12: a planted rc ran in generation 2".to_owned()
    });
    for procs in [&seen.procs, &seen.procs_next] {
        problems.check(procs.succeeded(), || {
            format!("C-12: process scan: {procs:?}")
        });
        for line in procs.output.lines().filter(|l| l.starts_with("proc ")) {
            let ours = line.contains("hb") || line.contains("python3") || line.contains("sleep");
            problems.check(!ours, || format!("C-12: still running: {line}"));
        }
    }
    problems.assert_none("C-12");
}

async fn outlive(ctx: &Ctx) -> Outlived {
    let pause = |ms| tokio::time::sleep(Duration::from_millis(ms));
    let m = ctx.start("c12", 1, &[]).await;
    let escaped = run(&ctx.backend, &m, "escape", &escapes("hb")).await;
    pause(2_000).await;
    let first = sizes(ctx, &m, "hb").await;
    pause(2_000).await;
    let ended_sizes = [first, sizes(ctx, &m, "hb").await];
    let procs = run(&ctx.backend, &m, "procs", PROCS).await;
    let plant_rc = "for f in .bashrc .profile .bash_profile; do \
        echo 'echo x >> /workspace/hb-rc' > ~/$f; done";
    let running = format!("{plant_rc}\n{}\nsleep 600", escapes("hb2"));
    let op = exec(&m, "running", &running, 120_000);
    ctx.backend
        .dispatch(&m, &op)
        .await
        .expect("dispatch the writers");
    pause(3_000).await;
    let first = sizes(ctx, &m, "hb2").await;
    pause(1_500).await;
    let running_sizes = [first, sizes(ctx, &m, "hb2").await];
    let stop = stopped(ctx, "c12", 1).await;
    let m2 = ctx.start("c12", 2, &[]).await;
    let later = run(&ctx.backend, &m2, "later", "true").await;
    let first = sizes(ctx, &m2, "hb2").await;
    pause(3_000).await;
    let stopped_sizes = [first, sizes(ctx, &m2, "hb2").await];
    let rc_file = ctx
        .backend
        .read_file(&m2, &read_size("hb-rc"))
        .await
        .is_ok();
    let procs_next = run(&ctx.backend, &m2, "procs", PROCS).await;
    Outlived {
        escaped,
        ended_sizes,
        procs,
        running_sizes,
        stop,
        later,
        stopped_sizes,
        rc_file,
        procs_next,
    }
}
