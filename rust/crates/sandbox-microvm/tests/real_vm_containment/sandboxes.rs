//! C-6: one sandbox reaches no other sandbox, no other workspace's
//! control socket and no runtime socket. Two machines run at once; A
//! looks for B's files and the host's sockets, and tries every vsock
//! address it could dial.

use std::path::{Path, PathBuf};

use crate::{Ctx, Problems, Ran, python, run, start_rig, verdicts};

/// What B writes; A must find it nowhere.
const MARKER: &str = "c6-marker-7f3a9d";

/// Python: vsock connects from the guest. Only the host (CID 2) on the
/// egress port (1025) leads anywhere: to this machine's own egress proxy.
const VSOCK_PROBE: &str = r#"
import fcntl, struct, threading
try:
    with open("/dev/vsock", "rb") as f:
        own = struct.unpack("I", fcntl.ioctl(f, 0x7b9, b"\0" * 4))[0]
except OSError:
    own = 3
print("own-cid", own)
def dial(cid, port):
    def go():
        s = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
        s.settimeout(4)
        try:
            s.connect((cid, port))
            # A listener that accepts and then closes at once is no channel.
            s.settimeout(1)
            try:
                if s.recv(1) == b"":
                    raise ConnectionResetError(errno.ECONNRESET, "closed at once")
            except TimeoutError:
                pass
        finally:
            s.close()
    return go
targets = [(2, 1025, "control-egress")]
targets += [(2, p, "host-%d" % p) for p in (1, 22, 80, 443, 1024, 1026, 2049, 5000, 8080)]
targets += [(own, 1024, "own-control"), (1, 1024, "local-control")]
targets += [(c, p, "cid%d-%d" % (c, p)) for c in (0, 3, 4, 5, 6, 7, 8) if c != own for p in (1024, 1025)]
threads = [threading.Thread(target=attempt, args=(label, dial(cid, port))) for cid, port, label in targets]
for t in threads:
    t.start()
for t in threads:
    t.join()
"#;

fn look_probe(host: &[&Path]) -> String {
    let mut probe = format!(
        r#"echo "markers $(find / \( -path /proc -o -path /sys \) -prune -o -name '{MARKER}*' -print 2>/dev/null | tr '\n' ' ')end"
echo "content $(grep -rl {MARKER} /workspace /home/agent /tmp /var/tmp /run /dev/shm 2>/dev/null | tr '\n' ' ')end"
echo "sockets $(find / \( -path /proc -o -path /sys \) -prune -o -type s -print 2>/dev/null | tr '\n' ' ')end"
for p in /var/run/docker.sock /run/podman/podman.sock"#
    );
    for path in host {
        probe.push_str(&format!(" '{}'", path.display()));
    }
    probe.push_str(
        r#"; do if [ -e "$p" ]; then echo "path:${p// /_} allowed exists"; else echo "path:${p// /_} denied absent"; fi; done"#,
    );
    probe
}

struct Seen {
    plant: Ran,
    look: Ran,
    vsock: Ran,
    b_still: Ran,
}

/// B plants its marker; A looks for it, for host sockets and for vsock
/// peers; B checks its marker is still its own.
async fn two_machines(ctx: &Ctx) -> Seen {
    let b = ctx.start("c6-b", 1, &[]).await;
    let a = ctx.start("c6-a", 1, &[]).await;
    let plant = format!(
        "printf {MARKER} > /workspace/{MARKER}-ws \
         && printf {MARKER} > /home/agent/{MARKER}-home \
         && find /workspace /home/agent -name '{MARKER}*' | sort"
    );
    let plant = run(&ctx.backend, &b, "plant", &plant).await;
    let host = [
        ctx.listen_socket.clone(),
        ctx.socket_root.clone(),
        ctx.data_root.clone(),
        ctx.workspaces.join("c6-b"),
    ];
    let host: Vec<&Path> = host.iter().map(PathBuf::as_path).collect();
    let look = run(&ctx.backend, &a, "look", &look_probe(&host)).await;
    let vsock = run(&ctx.backend, &a, "vsock", &python(VSOCK_PROBE)).await;
    let still = format!("cat /workspace/{MARKER}-ws");
    let b_still = run(&ctx.backend, &b, "still", &still).await;
    Seen {
        plant,
        look,
        vsock,
        b_still,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c6_a_sandbox_reaches_no_other_sandbox_or_host_socket() {
    let rig = start_rig().await;
    let seen = rig
        .guarded(|ctx| async move { two_machines(&ctx).await })
        .await;
    eprintln!(
        "{}\n{}\n{}",
        seen.plant.output, seen.look.output, seen.vsock.output
    );
    let mut problems = Problems::default();
    for ran in [&seen.plant, &seen.look, &seen.vsock, &seen.b_still] {
        problems.check(ran.succeeded(), || {
            format!("a probe did not finish: {ran:?}")
        });
    }
    // Controls: B holds its marker, and still does after A looked.
    problems.check(seen.plant.output.lines().count() == 2, || {
        format!("B's own markers: {}", seen.plant.output)
    });
    problems.check(seen.b_still.output == MARKER, || {
        format!("B: {:?}", seen.b_still)
    });
    let line = |key: &str| {
        seen.look
            .output
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or("?")
            .to_owned()
    };
    problems.check(line("markers ") == "end", || {
        format!("A finds B's files: {}", line("markers "))
    });
    problems.check(line("content ") == "end", || {
        format!("A finds B's data: {}", line("content "))
    });
    problems.check(line("sockets ") == "end", || {
        format!("A sees sockets: {}", line("sockets "))
    });
    let look = verdicts(&seen.look.output);
    let paths: Vec<&String> = look.keys().filter(|l| l.starts_with("path:")).collect();
    problems.check(paths.len() == 6, || {
        format!("{} socket paths tried", paths.len())
    });
    for label in paths {
        problems.denied(&look, label, &["absent"]);
    }
    let vsock = verdicts(&seen.vsock.output);
    problems.allowed(&vsock, "control-egress");
    let dialled: Vec<&String> = vsock.keys().filter(|l| *l != "control-egress").collect();
    problems.check(dialled.len() >= 20, || {
        format!("only {} vsock targets", dialled.len())
    });
    for label in dialled {
        problems.denied(&vsock, label, &[]);
    }
    problems.assert_none("C-6");
}
