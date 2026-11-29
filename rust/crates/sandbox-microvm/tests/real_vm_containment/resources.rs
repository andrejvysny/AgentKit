//! C-8: a fork bomb, an allocation past the machine's memory and a full
//! disk stay inside the sandbox. The Must is about the host, so the host
//! is measured: a heartbeat task on the test's runtime must never stall,
//! Apple's VM process must stay within the machine's memory plus overhead,
//! the disk files must stay within their sizes, the stop must be proven
//! and the next generation must run.

use std::os::unix::fs::MetadataExt;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use agentkit_workspaces::{SandboxBackend, WorkspaceId};

use crate::{
    Ctx, Problems, Ran, python, run, run_for, start_rig, start_rig_with, stopped, vm_pids,
};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
/// The VM process may hold the guest's 2 GiB and this much of its own.
const VM_OVERHEAD: u64 = GIB;
/// Longest gap the host heartbeat may show.
const HOST_STALL: Duration = Duration::from_secs(2);

/// What the host showed while the guest misbehaved.
#[derive(Debug, Default)]
struct HostWatch {
    max_gap: Duration,
    max_rss_bytes: u64,
    rss_samples: usize,
}

fn rss_bytes(pid: u32) -> Option<u64> {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kib: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    Some(kib * 1024)
}

/// Tick every 100 ms until `done`, sampling the VM process's RSS at each
/// tick and once more at the end (the guest returns no memory before its
/// stop, so the last sample holds the peak).
async fn watch_host(vm: Option<u32>, done: Arc<AtomicBool>) -> HostWatch {
    let mut seen = HostWatch::default();
    let mut last = Instant::now();
    loop {
        let finished = done.load(Ordering::SeqCst);
        if let Some(pid) = vm {
            let sampled = tokio::task::spawn_blocking(move || rss_bytes(pid)).await;
            if let Ok(Some(bytes)) = sampled {
                seen.max_rss_bytes = seen.max_rss_bytes.max(bytes);
                seen.rss_samples += 1;
            }
        }
        if finished {
            return seen;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        seen.max_gap = seen.max_gap.max(last.elapsed());
        last = Instant::now();
    }
}

/// The pid of the one VM process `start` added to `before`.
fn new_vm(before: &[u32]) -> Vec<u32> {
    vm_pids()
        .into_iter()
        .filter(|p| !before.contains(p))
        .collect()
}

/// One misbehaving command in generation 1 under watch, then a command
/// after it, a proven stop and generation 2.
struct Contained {
    vms: Vec<u32>,
    before: Ran,
    attack: Ran,
    after: Ran,
    host: HostWatch,
    stop: String,
    next_generation: Ran,
}

async fn contain(ctx: &Ctx, ws: &str, before: &str, attack: &str, timeout_ms: u64) -> Contained {
    let vms_before = vm_pids();
    let m = ctx.start(ws, 1, &[]).await;
    let vms = new_vm(&vms_before);
    let before = run(&ctx.backend, &m, "before", before).await;
    let done = Arc::new(AtomicBool::new(false));
    let watcher = tokio::spawn(watch_host(vms.first().copied(), done.clone()));
    let attack = run_for(&ctx.backend, &m, "attack", attack, timeout_ms).await;
    let after = run(&ctx.backend, &m, "after", "echo alive").await;
    done.store(true, Ordering::SeqCst);
    let host = watcher.await.unwrap_or_default();
    let stop = stopped(ctx, ws, 1).await;
    let m2 = ctx.start(ws, 2, &[]).await;
    let next_generation = run(&ctx.backend, &m2, "alive", "echo alive").await;
    Contained {
        vms,
        before,
        attack,
        after,
        host,
        stop,
        next_generation,
    }
}

/// `seen` for the log, with the attack's output cut to its last 2 KB (a
/// fork bomb prints megabytes of `fork: retry`).
fn summary(seen: &Contained) -> String {
    let out = &seen.attack.output;
    let from = (out.len().saturating_sub(2048)..out.len())
        .find(|at| out.is_char_boundary(*at))
        .unwrap_or(out.len());
    format!(
        "vms {:?}\nbefore {:?}\nattack {:?} {:?} ...{}\nafter {:?}\nhost {:?}\nstop {}\nnext {:?}",
        seen.vms,
        seen.before,
        seen.attack.state,
        seen.attack.error,
        &out[from..],
        seen.after,
        seen.host,
        seen.stop,
        seen.next_generation
    )
}

fn check_contained(row: &str, seen: &Contained, problems: &mut Problems) {
    problems.check(seen.vms.len() == 1, || {
        format!("{row}: VM processes {:?}", seen.vms)
    });
    problems.check(seen.host.max_gap < HOST_STALL, || {
        format!("{row}: the host stalled for {:?}", seen.host.max_gap)
    });
    problems.check(seen.host.rss_samples > 0, || {
        format!("{row}: no RSS sample of the VM")
    });
    problems.check(seen.host.max_rss_bytes <= 2 * GIB + VM_OVERHEAD, || {
        format!(
            "{row}: the VM process grew to {} MiB",
            seen.host.max_rss_bytes / MIB
        )
    });
    // After the attack's operation ended, the next command either runs or
    // the port reports the machine unreachable; never a command that could
    // not start because the attack lives on.
    let after_ok =
        (seen.after.succeeded() && seen.after.output == "alive\n") || seen.after.error.is_some();
    problems.check(after_ok, || {
        format!("{row}: the command after it: {:?}", seen.after)
    });
    problems.check(seen.stop == "stopped", || {
        format!("{row}: stop g1: {}", seen.stop)
    });
    problems.check(seen.next_generation.succeeded(), || {
        format!("{row}: generation 2 after it: {:?}", seen.next_generation)
    });
}

/// How many processes uid 1000 may fork, and its `RLIMIT_NPROC`. The tier's
/// limit (512, `ResourceLimits::DEFAULT`) reaches the guest as
/// `agentkit.pids`; sandboxd and the probe's shell count against it too.
const COUNT_PROBE: &str = r#"
import resource, signal, time
print("nproc-limit", *resource.getrlimit(resource.RLIMIT_NPROC))
kids, ended = [], "cap"
try:
    for _ in range(1000):
        pid = os.fork()
        if pid == 0:
            time.sleep(60)
            os._exit(0)
        kids.append(pid)
except OSError as e:
    ended = errname(e)
print("forked", len(kids), ended)
for k in kids:
    os.kill(k, signal.SIGKILL)
for k in kids:
    os.waitpid(k, 0)
"#;

/// The classic bomb, held up by its leader until the 15 s deadline.
const BOMB: &str = "b() { b | b & }; b; sleep 60";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c8_a_fork_bomb_stays_inside_the_vm() {
    let rig = start_rig().await;
    let seen = rig
        .guarded(
            |ctx| async move { contain(&ctx, "c8-fork", &python(COUNT_PROBE), BOMB, 15_000).await },
        )
        .await;
    eprintln!("{}", summary(&seen));
    let mut problems = Problems::default();
    problems.check(seen.before.succeeded(), || {
        format!("C-8 fork count: {:?}", seen.before)
    });
    check_process_limit(&seen.before.output, &mut problems);
    check_contained("C-8 fork bomb", &seen, &mut problems);
    problems.assert_none("C-8 fork bomb");
}

/// The probe saw `RLIMIT_NPROC` at 512 (soft and hard) and its forks ended
/// with `EAGAIN` before 512.
fn check_process_limit(output: &str, problems: &mut Problems) {
    problems.check(output.contains("nproc-limit 512 512\n"), || {
        format!("C-8 RLIMIT_NPROC is not 512: {output:?}")
    });
    let forked = output
        .lines()
        .find_map(|line| line.strip_prefix("forked "))
        .and_then(|rest| rest.split_once(' '))
        .and_then(|(count, ended)| Some((count.parse::<u32>().ok()?, ended)));
    problems.check(
        matches!(forked, Some((count, "EAGAIN")) if count < 512),
        || format!("C-8 forks were not stopped below 512: {forked:?}"),
    );
}

/// Touches 64 MiB at a time, up to 3 GiB in a 2 GiB machine.
const MEM_PROBE: &str = r#"
chunks, mib = [], 0
try:
    while mib < 3072:
        chunk = bytearray(64 << 20)
        for i in range(0, len(chunk), 4096):
            chunk[i] = 1
        chunks.append(chunk)
        mib += 64
        print("mib", mib, flush=True)
    print("allocated-all", mib, flush=True)
except MemoryError:
    print("memory-error", mib, flush=True)
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c8_memory_past_the_limit_stays_inside_the_vm() {
    let rig = start_rig().await;
    let seen = rig
        .guarded(|ctx| async move {
            contain(
                &ctx,
                "c8-mem",
                "grep MemTotal /proc/meminfo",
                &python(MEM_PROBE),
                60_000,
            )
            .await
        })
        .await;
    eprintln!("{}", summary(&seen));
    let mut problems = Problems::default();
    let out = &seen.attack.output;
    let all = out.lines().any(|l| l.starts_with("allocated-all "));
    problems.check(!all, || format!("C-8: 3 GiB fit in 2 GiB: {out}"));
    let reached = out
        .lines()
        .filter_map(|l| l.strip_prefix("mib "))
        .filter_map(|n| n.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    problems.check((256..=2048).contains(&reached), || {
        format!(
            "C-8: the allocation reached {reached} MiB: {:?}",
            seen.attack
        )
    });
    check_contained("C-8 memory", &seen, &mut problems);
    problems.assert_none("C-8 memory");
}

/// Fills each writable tree to its end, records how it ended and what
/// was left, then frees it again so the log has room.
const FILL: &str = r#"fill() {
  dd if=/dev/zero of="$1" bs=1M status=none 2>/dev/null; rc=$?; sync
  avail=$(df -B1 --output=avail "$(dirname "$1")" | tail -n 1 | tr -d ' ')
  rm -f "$1"; sync; echo "$2 rc=$rc avail=$avail"
}
fill /workspace/fill workspace
fill /home/agent/fill home
fill /tmp/fill tmp"#;

#[derive(Debug)]
struct Filled {
    fill: Ran,
    after: Ran,
    /// Apparent and allocated bytes of `workspace.img` and `home.img`.
    disks: Vec<(String, u64, u64)>,
    /// Used and quota bytes as the port reports them.
    usage: Result<(u64, u64), String>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c8_a_full_disk_stays_inside_its_disk_file() {
    let small = |config: &mut agentkit_sandbox_microvm::VmLauncherConfig| {
        config.workspace_disk_bytes = GIB;
        config.home_disk_bytes = 256 * MIB;
    };
    let rig = start_rig_with(small, |_| {}, agentkit_egress::EgressPorts::system()).await;
    let seen = rig
        .guarded(|ctx| async move {
            let m = ctx.start("c8-disk", 1, &[]).await;
            let fill = run_for(&ctx.backend, &m, "fill", FILL, 300_000).await;
            let dir = ctx.workspaces.join("c8-disk");
            let disks = ["workspace.img", "home.img"]
                .iter()
                .map(|name| {
                    let meta = std::fs::metadata(dir.join(name)).expect("disk file");
                    ((*name).to_owned(), meta.len(), meta.blocks() * 512)
                })
                .collect();
            let usage = ctx
                .backend
                .storage_usage(&WorkspaceId::new("c8-disk"))
                .await
                .map(|u| (u.used_bytes, u.quota_bytes))
                .map_err(|e| e.to_string());
            let after = run(
                &ctx.backend,
                &m,
                "after",
                "printf alive > after && cat after",
            )
            .await;
            Filled {
                fill,
                after,
                disks,
                usage,
            }
        })
        .await;
    eprintln!("{seen:#?}");
    let mut problems = Problems::default();
    problems.check(seen.fill.succeeded(), || {
        format!("C-8: the fill did not finish: {:?}", seen.fill)
    });
    for tree in ["workspace", "home", "tmp"] {
        let line = seen
            .fill
            .output
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{tree} ")));
        let (rc, avail) = line
            .and_then(|l| l.split_once(' '))
            .map_or(("?", "?"), |(rc, avail)| (rc, avail));
        problems.check(rc != "rc=0" && rc != "?", || {
            format!("C-8: filling {tree} ended {line:?}")
        });
        let left: u64 = avail
            .strip_prefix("avail=")
            .and_then(|a| a.parse().ok())
            .unwrap_or(u64::MAX);
        problems.check(left <= 8 * MIB, || {
            format!("C-8: {tree} was not full: {line:?}")
        });
    }
    for (name, apparent, allocated) in &seen.disks {
        let size = if name == "workspace.img" {
            GIB
        } else {
            256 * MIB
        };
        problems.check(*apparent == size && *allocated <= size, || {
            format!(
                "C-8: {name} is {apparent} bytes, {allocated} allocated, for a {size}-byte disk"
            )
        });
    }
    let (_, _, workspace_allocated) = &seen.disks[0];
    problems.check(*workspace_allocated >= GIB / 2, || {
        format!("C-8: the fill never reached workspace.img ({workspace_allocated} bytes)")
    });
    problems.check(
        matches!(seen.usage, Ok((used, quota)) if used <= quota && quota == GIB + 256 * MIB),
        || format!("C-8: storage usage {:?}", seen.usage),
    );
    problems.check(
        seen.after.succeeded() && seen.after.output == "alive",
        || format!("C-8: the machine after the fill: {:?}", seen.after),
    );
    problems.assert_none("C-8 disk");
}
