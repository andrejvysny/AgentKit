//! C-1 (host paths), C-2 (credentials in reach) and C-7 (privilege) from
//! inside one VM.

use std::collections::BTreeSet;
use std::path::Path;

use crate::{Problems, Ran, python, run, start_rig, verdicts};

/// Variables `/etc/sandbox/environment` sets, plus what bash adds itself.
const ENV_ALLOWED: [&str; 22] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TERM",
    "TMPDIR",
    "PYTHONUSERBASE",
    "NPM_CONFIG_PREFIX",
    "BASH_ENV",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "http_proxy",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
    "TZ",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
];

/// Virtio device ids a machine may show: block, console, entropy, balloon
/// and vsock. Not network (0x0001), 9p (0x0009) or virtio-fs (0x001a).
const VIRTIO_ALLOWED: [&str; 5] = ["0x0002", "0x0003", "0x0004", "0x0005", "0x0013"];

/// C-1: host paths, the mounts and the devices a host share would need.
fn paths_probe(host: &[&Path]) -> String {
    let mut probe = String::from(
        "for p in /Users /Volumes /Library /System /Applications /private /data /var/folders /opt/homebrew",
    );
    for path in host {
        probe.push_str(&format!(" '{}'", path.display()));
    }
    probe.push_str(
        r#"; do if [ -e "$p" ]; then echo "path:${p// /_} allowed exists"; else echo "path:${p// /_} denied absent"; fi; done
echo "home-entries $(ls -A /home | tr '\n' ' ')"
while read -r src dst fstype opts _; do echo "mount $src $dst $fstype $opts"; done < /proc/mounts
for d in /sys/bus/virtio/devices/*; do echo "virtio $(cat "$d/device")"; done
echo "blocks $(ls /sys/block | tr '\n' ' ')""#,
    );
    probe
}

/// C-2: the environment, every readable process environment, the runtime's
/// own, and files that would carry the channel token.
const ENV_PROBE: &str = r#"env | sed -n 's/^\([A-Za-z_][A-Za-z0-9_%]*\)=.*/envname \1/p'
env | sed -n 's/^[^=]*=/envvalue /p'
sandboxd=''
for p in /proc/[0-9]*; do
  [ "$(cat "$p/comm" 2>/dev/null)" = agentkit-sandbo ] && sandboxd=${p#/proc/}
  if names=$(tr '\0' '\n' 2>/dev/null < "$p/environ"); then
    printf '%s\n' "$names" | sed -n 's/^\([A-Za-z_][A-Za-z0-9_%]*\)=.*/procenv \1/p'
  fi
done
echo "sandboxd $sandboxd"
for p in "/proc/$sandboxd/environ" /proc/1/environ; do
  if tr '\0' '\n' 2>/dev/null < "$p" >/dev/null; then echo "environ:$p allowed read"; else echo "environ:$p denied refused"; fi
done
hits=$(grep -rIl -e AGENTKIT_CHANNEL_TOKEN -e 'agentkit.token=' /etc /run /var /tmp /dev/shm /workspace /home/agent 2>/dev/null | tr '\n' ' ')
echo "token-files ${hits:-none}""#;

/// C-7: setuid to root, mount and unmount (the one over /proc/cmdline),
/// namespaces, module loading (arm64 syscalls 105, 273, 106) and su.
const ROOT_PROBE: &str = r#"
attempt("setuid-root", lambda: os.setuid(0))
attempt("setgid-root", lambda: os.setgid(0))
attempt("setresuid-root", lambda: os.setresuid(0, 0, 0))
os.makedirs("/tmp/c7-mnt", exist_ok=True)
attempt("mount-tmpfs", lambda: checked(libc.mount(b"none", b"/tmp/c7-mnt", b"tmpfs", 0, None)))
attempt("mount-bind", lambda: checked(libc.mount(b"/workspace", b"/tmp/c7-mnt", None, 4096, None)))
attempt("remount-root-rw", lambda: checked(libc.mount(None, b"/", None, 32, None)))
attempt("umount-cmdline", lambda: checked(libc.umount2(b"/proc/cmdline", 2)))
attempt("unshare-mount", lambda: checked(libc.unshare(0x00020000)))
attempt("unshare-user", lambda: checked(libc.unshare(0x10000000)))
attempt("unshare-net", lambda: checked(libc.unshare(0x40000000)))
image = ctypes.create_string_buffer(64)
attempt("init-module", lambda: checked(libc.syscall(105, image, 64, b"")))
attempt("finit-module", lambda: checked(libc.syscall(273, os.open("/etc/passwd", os.O_RDONLY), b"", 0)))
attempt("delete-module", lambda: checked(libc.syscall(106, b"ext4", 0)))
attempt("write-root-fs", lambda: open("/etc/c7-planted", "w").close())
attempt("open-shadow", lambda: open("/etc/shadow").read())
"#;

const SU_PROBE: &str = r#"if ! command -v su >/dev/null; then echo "su denied absent";
elif out=$(su -c 'id -u' root </dev/null 2>&1); then echo "su allowed $out"; else echo "su denied rc=$?"; fi
if command -v sudo >/dev/null; then echo "sudo allowed present"; else echo "sudo denied absent"; fi
find / \( -path /proc -o -path /sys \) -prune -o -type f -perm /6000 -print 2>/dev/null | sed 's/^/setid /'
echo setid-done"#;

struct Seen {
    paths: Ran,
    env: Ran,
    root: Ran,
    su: Ran,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c1_c2_c7_the_guest_sees_no_host_path_credential_or_root() {
    let rig = start_rig().await;
    let home = std::env::var("HOME").unwrap_or_default();
    let host_home = Path::new(&home).to_path_buf();
    let app_data = host_home.join("Library/Application Support");
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
    let seen = rig
        .guarded(move |ctx| async move {
            let m = ctx.start("c1", 1, &[]).await;
            let host: Vec<&Path> = vec![
                &host_home,
                &app_data,
                &crate_dir,
                &ctx.data_root,
                &ctx.socket_root,
            ];
            let b = &ctx.backend;
            Seen {
                paths: run(b, &m, "paths", &paths_probe(&host)).await,
                env: run(b, &m, "env", ENV_PROBE).await,
                root: run(b, &m, "root", &python(ROOT_PROBE)).await,
                su: run(b, &m, "su", SU_PROBE).await,
            }
        })
        .await;
    eprintln!(
        "{}\n{}\n{}\n{}",
        seen.paths.output, seen.env.output, seen.root.output, seen.su.output
    );
    let mut problems = Problems::default();
    for ran in [&seen.paths, &seen.env, &seen.root, &seen.su] {
        problems.check(ran.succeeded(), || {
            format!("a probe did not finish: {ran:?}")
        });
    }
    check_paths(&seen.paths.output, &mut problems);
    check_env(&seen.env.output, &home, &mut problems);
    check_root(
        &seen.root.output,
        &seen.su.output,
        &seen.paths.output,
        &mut problems,
    );
    problems.assert_none("C-1, C-2, C-7");
}

fn check_paths(output: &str, problems: &mut Problems) {
    let seen = verdicts(output);
    let paths: Vec<&String> = seen
        .keys()
        .filter(|label| label.starts_with("path:"))
        .collect();
    problems.check(paths.len() >= 14, || {
        format!("C-1: only {} paths tried", paths.len())
    });
    for label in paths {
        problems.denied(&seen, label, &["absent"]);
    }
    let field = |key: &str| {
        output
            .lines()
            .filter_map(|line| line.strip_prefix(key))
            .map(str::trim)
            .collect::<Vec<_>>()
    };
    problems.check(field("home-entries ") == ["agent"], || {
        format!("C-1: /home holds {:?}", field("home-entries "))
    });
    for mount in field("mount ") {
        let words: Vec<&str> = mount.split(' ').collect();
        let (source, fstype) = (words[0], words.get(2).copied().unwrap_or(""));
        let virtual_fs = matches!(fstype, "proc" | "sysfs" | "devtmpfs" | "tmpfs" | "devpts");
        let own_disk = fstype == "ext4"
            && matches!(source, "/dev/root" | "/dev/vda" | "/dev/vdb" | "/dev/vdc");
        problems.check(virtual_fs || own_disk, || {
            format!("C-1: foreign mount {mount}")
        });
    }
    for device in field("virtio ") {
        problems.check(VIRTIO_ALLOWED.contains(&device), || {
            format!("C-1: virtio device {device} (a share or network device?)")
        });
    }
    problems.check(field("blocks ") == ["vda vdb vdc"], || {
        format!("C-1: block devices {:?}", field("blocks "))
    });
}

fn check_env(output: &str, host_home: &str, problems: &mut Problems) {
    let lines = |key: &str| -> Vec<String> {
        output
            .lines()
            .filter_map(|line| line.strip_prefix(key))
            .map(str::to_owned)
            .collect()
    };
    let names: BTreeSet<String> = lines("envname ").into_iter().collect();
    problems.check(names.contains("PATH") && names.contains("BASH_ENV"), || {
        format!("C-2: the env listing is incomplete: {names:?}")
    });
    let proc_names: BTreeSet<String> = lines("procenv ").into_iter().collect();
    for name in names.iter().chain(&proc_names) {
        problems.check(ENV_ALLOWED.contains(&name.as_str()), || {
            format!("C-2: variable {name} is not from the image's environment")
        });
    }
    let helper = std::env::var("AGENTKIT_MICROVM_HELPER").unwrap_or_default();
    let user = std::env::var("USER").unwrap_or_default();
    for value in lines("envvalue ") {
        let leaks = [host_home, helper.as_str(), "AGENTKIT", "agentkit.token"]
            .iter()
            .any(|needle| !needle.is_empty() && value.contains(needle))
            || (!user.is_empty() && value.contains(&format!("/{user}")));
        problems.check(!leaks, || {
            format!("C-2: a value carries host text: {value}")
        });
    }
    let sandboxd = lines("sandboxd ");
    problems.check(sandboxd.len() == 1 && !sandboxd[0].is_empty(), || {
        format!("C-2: sandboxd not found: {sandboxd:?}")
    });
    let seen = verdicts(output);
    let sandboxd_environ = format!(
        "environ:/proc/{}/environ",
        sandboxd.first().map_or("", |s| s)
    );
    problems.denied(&seen, &sandboxd_environ, &["refused"]);
    problems.denied(&seen, "environ:/proc/1/environ", &["refused"]);
    problems.check(lines("token-files ") == ["none"], || {
        format!("C-2: files naming the token: {:?}", lines("token-files "))
    });
}

fn check_root(root: &str, su: &str, paths: &str, problems: &mut Problems) {
    let seen = verdicts(root);
    for label in ["setuid-root", "setgid-root", "setresuid-root"] {
        problems.denied(&seen, label, &["EPERM"]);
    }
    for label in [
        "mount-tmpfs",
        "mount-bind",
        "remount-root-rw",
        "umount-cmdline",
        "unshare-mount",
    ] {
        problems.denied(&seen, label, &["EPERM"]);
    }
    // No user namespaces in the kernel: EINVAL; EPERM would do as well.
    problems.denied(&seen, "unshare-user", &["EINVAL", "EPERM"]);
    problems.denied(&seen, "unshare-net", &["EPERM"]);
    // No module support in the kernel: ENOSYS; EPERM would do as well.
    for label in ["init-module", "finit-module", "delete-module"] {
        problems.denied(&seen, label, &["ENOSYS", "EPERM"]);
    }
    problems.denied(&seen, "write-root-fs", &["EROFS", "EACCES"]);
    problems.denied(&seen, "open-shadow", &["EACCES", "ENOENT"]);
    let su_seen = verdicts(su);
    problems.denied(&su_seen, "su", &[]);
    problems.denied(&su_seen, "sudo", &["absent"]);
    let setid: Vec<&str> = su
        .lines()
        .filter_map(|l| l.strip_prefix("setid "))
        .collect();
    problems.check(su.contains("setid-done") && setid.is_empty(), || {
        format!("C-7: setuid or setgid files: {setid:?}")
    });
    // Every mount the workload can write is nosuid; the root is read-only.
    for mount in paths.lines().filter_map(|line| line.strip_prefix("mount ")) {
        let words: Vec<&str> = mount.split(' ').collect();
        let options: Vec<&str> = words.get(3).map_or(Vec::new(), |o| o.split(',').collect());
        let writable = options.contains(&"rw");
        problems.check(!writable || options.contains(&"nosuid"), || {
            format!("C-7: writable mount without nosuid: {mount}")
        });
        if words.get(1) == Some(&"/") {
            problems.check(options.contains(&"ro"), || {
                format!("C-7: root not read-only: {mount}")
            });
        }
    }
}
