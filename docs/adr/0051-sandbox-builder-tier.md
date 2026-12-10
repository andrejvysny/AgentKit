# ADR 0051: Sandbox builder tier (Docker build and Compose in the microVM)

Status: Proposed (2026-12-10). Implements owner decision D2 ("builder
tier: yes, high priority") and its scope answer: `docker build` and
Docker Compose for tests, on VM backends only.

This ADR amends four earlier ones, once accepted:

- ADR 0038: the workspace record and `BackendDescriptor`;
- ADR 0039: the launcher protocol's `Tier`, `usage` and a new request;
- ADR 0040: the disks, the helper input, the stop-proof disk check, the
  quota and, for builder images only, the init. Its section 4 is the
  hardening this tier loosens;
- ADR 0041: images per profile.

The Linux microVM backend (Cloud Hypervisor, AGENTKIT-211) gets the tier
later, once that backend exists.

Code citations refer to commit `40dac07`. Other changes in the working
tree are not counted, including the egress byte budgets currently being
written; none of the cited files is among those changes, except
`egress/src/config.rs`, which is cited at `40dac07`.

Claims about Docker, RootlessKit and runc come from their documentation
pages, linked where they are used. Those pages were read on 2026-12-10
through a summarising fetch, so the wording here is a paraphrase, not a
quotation. Claims about Linux kernel behaviour that are not cited are
marked **(kernel, unverified)**: they come from general knowledge of the
kernel and were not checked against its source in this session.
Everything marked **to be measured** or **to be verified** has not been
run.

## Context

The default machine cannot run Docker, and that is deliberate. ADR 0040 §4
built the guest kernel from `allnoconfig` and left out what a container
engine needs:

- user namespaces: `# CONFIG_USER_NS is not set`. The stated reason is
  that uid 1000 could build a mount namespace in which the empty file over
  `/proc/cmdline` is undone (`sandbox-image/vm/kernel/agentkit.config:72-74`);
- network devices and netfilter (`agentkit.config:135`, `:137`);
- packet sockets (`:134`), `bpf()` (`:167`), FUSE (`:180`) and loop
  devices (`:181`);
- cgroups. The fragment does not name them, so they stay off from
  `allnoconfig`.

The init enforces the rest of the boundary:

- it starts `agentkit-sandboxd` as uid 1000 with no capabilities and
  `no_new_privs` (`sandbox-image/vm/rootfs/usr/local/sbin/agentkit-vm-init:237-238`);
- it applies the tier's process limit as `RLIMIT_NPROC` for uid 1000,
  because the kernel has no pids cgroup (`agentkit-vm-init:13-17`, `:235-238`);
- its header states the rule this ADR must keep: "Workloads must never
  run as root: root could read the token and remount the disks"
  (`agentkit-vm-init:18-19`).

The image strips every setuid and setgid bit and checks that none is left
(`sandbox-image/vm/root/Dockerfile:36-38`). Containment row C-7 asserts
that `unshare` of the user, mount and network namespaces fails, and that
no setid file exists (`rust/crates/sandbox-microvm/tests/real_vm_containment/boundary.rs:75-103`).

The owner asked for `docker build` and `docker compose` for tests inside a
workspace. The scope answer requires all of the following:

- the namespaces, user namespaces included;
- cgroups v2;
- overlayfs;
- netfilter and bridges for compose networks;
- a 10–40 GB disk;
- a registry preset;
- an image cache per workspace;
- compose services that reach the outside only through the existing egress.

The tier runs on VM backends only. Hosts without KVM and the gVisor tier
get no builder.

So the tier must loosen §4 hardening inside the guest without loosening
anything the host enforces. This ADR decides where that line is.

## Decision

### 1. What the boundary is, and what gets weaker

The containment guarantees split into two kinds.

**Host-enforced.** These do not depend on the guest kernel or on guest
root, and the tier keeps them unchanged:

- The helper attaches **no network device**: only block, console, entropy,
  balloon and vsock (ADR 0040 §3). C-1 checks the guest's virtio device
  ids (`boundary.rs:35-36`).
- The only way out is the egress proxy over vsock 1025. It enforces exact
  `HostPort` grants and resolves names on the host (ADR 0039 "Egress
  proxy", ADR 0040 §3).
- The root disk is attached read-only (ADR 0040 §3).
- The disks are sparse files of fixed size, and their sizes are the quota
  (ADR 0040 §1–2).
- The control channel is dialled from the host, once per machine (ADR 0040
  §3–4).
- Each workspace runs in its own VM.

**Guest-enforced.** These hold only while the guest kernel and the
uid 1000 rule hold:

- C-7 (no root, no namespaces, no mounts);
- the cover over `/proc/cmdline`;
- sandboxd binds the control port (vsock 1024) "before any user process
  exists, so no other process can take it" (ADR 0040 §4). The host checks
  only that the guest answers the channel token in `hello`
  (`rust/crates/sandbox-proto/src/launcher.rs:106-109`). So a uid 1000
  process that bound the port first and knew the token would be taken for
  the supervisor. Port 1024 is not a privileged vsock port, so the init's
  start order is what keeps it for sandboxd **(kernel, unverified)**;
- the supervisor's path, output and process-sweep checks (ADR 0039
  "Supervisor");
- the per-uid process limit.

The builder tier weakens only this second kind. It exposes more kernel
code to uid 1000: user namespaces and everything gated behind them, such
as netfilter, overlayfs and the mount APIs. A guest kernel bug reachable
that way turns a hijacked agent into guest root. Unprivileged user
namespaces have been the entry path for several past Linux local privilege
escalations **(kernel, unverified)**: no specific CVE was checked in this
session.

Guest root is still bounded by the VM. The init names what root could do,
"read the token and remount the disks" (`agentkit-vm-init:18-19`). This
ADR adds that root could also kill, stop or ptrace the supervisor: root
passes the ptrace check despite `PR_SET_DUMPABLE 0`, which ADR 0040 §4
relies on only against uid 1000 **(kernel, unverified)**. All of these
harm only that workspace's machine, because its disks are its own and the
root disk is read-only at the VMM. Guest root gets no route out, no host
path and no other workspace: those are the host-enforced rows above. The
host-side network policy and the stop proofs hold against it.

This is why the tier exists only on VM backends. On the server's container
backend (ADR 0039), the same bug would be a **host** kernel bug. The
gVisor tier and the plain container backend get no builder tier, as the
scope answers decide; running Docker inside gVisor is unverified and not
planned (gap analysis, "Scope answers").

### 2. The guest runs rootless dockerd as uid 1000

**Rootful dockerd** keeps the kernel surface smaller, because no user
namespaces are needed for uid 1000. But it gives the workload guest root
outright:

- Whoever can use the socket of a rootful daemon can run
  `docker run --privileged --pid=host -v /:/host`. Docker's security page
  says that only trusted users should control the daemon, because it can
  share host directories with containers without limit
  (https://docs.docker.com/engine/security/#docker-daemon-attack-surface).
- So the workload is "uid 1000" in name only.
- Guest root defeats the cover over `/proc/cmdline`.
- Guest root can ptrace the non-dumpable supervisor (section 1,
  **kernel, unverified**). It can then falsify the supervisor's answers,
  which turns every guest-side check of ADR 0039 into advice.
- The ADR 0040 §4 argument that a learned token is harmless still holds,
  because the control listener is closed after one host connection. The
  supervisor-integrity argument does not.

A filtering proxy in front of the socket could restore some of this. It
would have to refuse privileged mode, host namespaces, devices, added
capabilities and bind mounts outside `/workspace`. But the Docker API is
large, and such a filter becomes our own security-critical parser of
it. Rejected for v1.

**Rootless dockerd** (https://docs.docker.com/engine/security/rootless/)
runs the daemon and its containers inside a user namespace owned by
uid 1000:

- A container's "root" and `--privileged` hold capabilities only inside
  that namespace.
- Guest root stays behind a kernel bug, as it does today, instead of
  behind a socket permission.
- Bind mounts of `/workspace` work, because the daemon runs as the files'
  owner.

The cost is the larger kernel surface from section 1. **Decision: rootless.**

How rootless fits the existing image and init:

- **ID mapping.** Rootless needs `newuidmap` and `newgidmap`, plus at
  least 65,536 subordinate ids in `/etc/subuid` and `/etc/subgid`
  (Docker's rootless page). The read-only builder root carries
  `agent:100000:65536` in both files. The two helpers get **file
  capabilities** (`cap_setuid`, `cap_setgid`), not setuid bits. So the
  setid strip and check in `root/Dockerfile:36-38` and the setid scan in
  C-7 stay as they are; a file-capability scan is added beside them
  (below).
- **Two process trees.** The init starts the daemon tree as uid 1000,
  separately from sandboxd:
  - without `no_new_privs`, and with a bounding set that keeps only
    `CAP_SETUID` and `CAP_SETGID`, so the file capabilities can take
    effect;
  - the sandboxd tree keeps `--no-new-privs` and an empty bounding set
    (`agentkit-vm-init:237-238`). Under `no_new_privs` an exec does not
    gain file capabilities, and the bounding set caps them anyway, so for
    the workload the file capabilities are inert **(kernel, unverified)**.
  - Neither tree's environment carries the channel token. The init passes
    the token to sandboxd only (`agentkit-vm-init:218-241`), and the
    daemon tree starts from the builder root's fixed environment. Both
    trees run as uid 1000, so C-2's environment scan reaches the daemon
    tree; that is intended.
  - **sandboxd starts first.** The daemon tree is not inert: dockerd
    reads its data root, which lives on the guest-writable builder disk
    and was written by the previous generation's workload (section 6).
    Anything it starts from that state is workload code. If the daemon
    tree started before sandboxd, such code could bind vsock 1024 before
    sandboxd and receive the host's one control connection (section 1).
    So the builder init starts sandboxd first and starts the daemon tree
    only after sandboxd reports that it holds the host connection and has
    closed its listener. From then on the token is spent: no listener
    accepts it, and the helper never re-dials (ADR 0040 §3). This needs a
    readiness signal from sandboxd to the init, for example an inherited
    pipe that sandboxd closes at that point. The mechanism is **to be
    decided** in the implementation. If the signal does not come within
    the helper's 30 s connect deadline, the init powers off.
- **What the two trees do not separate.** The two trees are not a
  security boundary from each other:
  - The workload owns the daemon's user namespace (same uid). So it can
    enter that namespace and switch to a subordinate uid there. Docker's
    rootless troubleshooting page shows exactly this, with
    `nsenter -U --preserve-credentials -n -m -t <daemon pid>`
    (https://docs.docker.com/engine/security/rootless/troubleshoot/).
  - With or without Yama, the workload can therefore do what the daemon
    can. That is the tier's grant: the `/etc/subuid` range inside a user
    namespace, never initial-namespace root. `newuidmap` maps only the
    ranges `/etc/subuid` and `/etc/subgid` list for the user
    (https://man7.org/linux/man-pages/man1/newuidmap.1.html).
- **File capabilities need a check of their own.** The setid scan
  (`find -perm /6000`) does not see file capabilities. So the builder
  image build and C-7 add a scan (for example `getcap -r /`) that allows
  file capabilities on exactly `newuidmap` and `newgidmap`, with exactly
  `cap_setuid` and `cap_setgid`, and fails on any other file. Debian
  packages can ship other binaries with file capabilities.
- **File capabilities must survive the disk build.** The root disk is
  made with `tar` and `mkfs.ext4 -d` (`sandbox-image/vm/root/Dockerfile:74-83`),
  and that `tar` call passes no `--xattrs` option, so it would drop the
  `security.capability` attribute. The builder disk build keeps that one
  attribute and checks it on the finished disk. **To be verified** that
  `mkfs.ext4 -d` writes it.
- **Yama.** The builder kernel turns on Yama with `ptrace_scope=1`
  (https://docs.kernel.org/admin-guide/LSM/Yama.html), so a process can
  ptrace only its own descendants, unless it holds `CAP_SYS_PTRACE` over
  the target. This protects the processes of the initial user namespace:
  sandboxd, which is also non-dumpable, and RootlessKit's outer process.
  It does **not** protect the processes inside the daemon's user
  namespace (dockerd, containerd, the builder shim and the containers).
  The workload owns that namespace, so it holds `CAP_SYS_PTRACE` there,
  and Yama's relational mode lets such a process trace anyway
  **(kernel, unverified)**. That gives nothing beyond the grant above. Yama
  is defence in depth; the point above shows it is not what bounds the
  workload.
- **Daemon exit.** A daemon that exits is logged and does not power off
  the VM. `docker` commands then fail, and the next generation starts the
  daemon again. The workload can kill the daemon (same uid), and that
  harms only its own machine.
- **Startup parameters** come from the builder root only, never from the
  workspace: `XDG_RUNTIME_DIR=/run/user/1000` on a tmpfs, the daemon's
  data root on the builder disk (section 5), and the daemon's
  configuration.
- **Exact flags** of `dockerd-rootless.sh` and RootlessKit: **to be
  measured**.

The default init and root disk are not changed. The builder root disk
carries its own init, `agentkit-vm-init-builder`. Its order:

1. Steps 1 and 2 of ADR 0040 §4: mounts, keys, the command-line cover,
   the kernel restrictions, and the workspace and home disks.
2. Builder steps that run no workload code:
   - mount the builder disk (section 5);
   - mount cgroup v2 and create the tier's cgroups (section 6);
   - remove the previous generation's containers (section 6). This step
     runs as uid 1000, not as root, because the builder disk's contents
     are written by the workload. It is the init's own fixed command and
     ends before sandboxd starts.
3. Step 3 of ADR 0040 §4: start sandboxd in its cgroup, then wait for its
   readiness signal (above).
4. Start the daemon tree, then the builder shim in the daemon's network
   namespace (section 4).

The init's power-off path also unmounts the builder disk, as it does the
workspace and home disks today (`agentkit-vm-init:38-53`).

For builder images the launcher composes
`init=/usr/local/sbin/agentkit-vm-init-builder`. That is the only
command-line difference. The `agentkit.*` keys are unchanged.

**The cover and container procfs.** runc mounts a fresh procfs for each
container inside the daemon's user namespace. The kernel allows that
mount in a user namespace only when an existing procfs mount is fully
visible, and a file mounted over `/proc/cmdline` makes it not fully
visible. The same applies to sysfs and the cover over the device tree's
`bootargs` **(kernel, unverified)**. This is the known reason rootless
container engines fail to start containers inside a container whose
`/proc` has masked paths. So the cover may stop every container from
starting. **To be verified first**, before any other builder work. If it
is confirmed, the builder init unmounts both covers after the readiness
signal and before the daemon tree starts. The token is then readable but
spent: no listener accepts it (ADR 0040 §4, "a token a guest process did
learn is harmless"). C-2 and C-21 are restated for that case. Other
designs, such as a pid-only procfs, are not decided.

**Kernel and root disk are a pair.** The builder kernel's larger surface
is accepted only for a workspace whose owner opted in, and the default
init's reasoning assumes a kernel without user namespaces
(`agentkit.config:72-74`). The launcher therefore boots the
builder kernel only with the builder root disk and the builder init, and
the default kernel only with the default root disk. Both come from one
manifest (section 3), and a request cannot choose them separately.

`VmLauncherConfig` gains an optional builder image: a kernel and a root
disk, pinned by SHA-256 like the default (ADR 0040 §2), plus retained
builder images (ADR 0041 §3). The launcher knows a digest is a builder
image because it was configured as one. It boots a builder digest with
the builder init and the builder disk, and refuses a builder disk for any
other digest.

### 3. Separate kernel config and root image

**Kernel.** `sandbox-image/vm/kernel/builder.config` is a fragment merged
after `agentkit.config` onto `allnoconfig`. `check-config.sh` gains a
two-fragment mode in which a line of the later fragment replaces the same
symbol's line of the earlier one; today it checks one fragment
(`check-config.sh:2-8`). The output is `Image` in its own build directory.
`agentkit.config` itself does not change.

Turned on, starting list:

- **Namespaces:** `NAMESPACES`, `UTS_NS`, `IPC_NS`, `PID_NS`, `NET_NS`,
  `USER_NS`, `CGROUP_NS`.
- **Cgroups:** `CGROUPS`, `CGROUP_PIDS`, `MEMCG`, `CGROUP_SCHED`,
  `CGROUP_FREEZER`.
- **Storage:** `OVERLAY_FS`. Overlay in a user namespace needs kernel 5.11
  or later (https://docs.docker.com/engine/security/rootless/troubleshoot/); the pinned kernel is
  6.12.119 (`vm/manifest.env:15`).
- **Network:** `NETDEVICES` (required by `VETH`), `VETH`, `BRIDGE`,
  `NETFILTER` with `NF_TABLES`, `NF_CONNTRACK`, `NF_NAT`, the iptables
  compatibility targets and matches Docker uses (`ADDRTYPE`, `CONNTRACK`,
  `MASQUERADE`), and `BRIDGE_NETFILTER`.
- **LSM:** `SECURITY`, `SECURITY_YAMA`.
- **Already on:** `POSIX_MQUEUE` and `SECCOMP_FILTER`
  (`agentkit.config:47`, `:67-68`).

The exact symbol list is **to be measured** with Moby's
`contrib/check-config.sh`
(https://github.com/moby/moby/blob/master/contrib/check-config.sh), taking
only what rootless Docker plus Compose actually fails without. The list
above is a starting point, not a decision.

Still off in the builder kernel, enforced by `check-config.sh` like
today:

- `IO_URING`, `USERFAULTFD`, `KEXEC`, `PERF_EVENTS`, `KPROBES`, `FTRACE`,
  `DEBUG_FS`, `KEYS`, `CROSS_MEMORY_ATTACH`, `CHECKPOINT_RESTORE`,
  `BINFMT_MISC`, `FUSE_FS`, `BLK_DEV_LOOP`, `PACKET`,
  `VSOCKETS_LOOPBACK`, `MODULES`.
- `VIRTIO_NET` and every other NIC driver stay off as well. The helper
  attaches no NIC anyway (section 1), so this is defence in depth, not the
  guarantee.
- Virtual devices other than `VETH` and `BRIDGE`: at least `TUN`,
  `DUMMY`, `MACVLAN`, `IPVLAN`, `VXLAN` and `WIREGUARD`. Today these are
  off only because `NETDEVICES` is off (`agentkit.config:135`); the
  default fragment does not name them. Once `builder.config` turns
  `NETDEVICES` on, it must name each of them, and every NIC driver the
  arm64 `allnoconfig` would otherwise allow, as not set. Otherwise
  `check-config.sh` does not enforce them.
- `BPF_SYSCALL` stays off **if** rootless `runc` works without it. In
  rootless mode, runc should not be able to load cgroup v2 device filters
  anyway, since loading one needs privilege in the initial namespace
  **(kernel, unverified)**. **To be verified.** If it does not work, turning on `bpf()` is a further
  loosening and needs an amendment here.
- `KEYS` stays off **if** runc treats a missing keyring as optional.
  **To be verified.**

**Root disk.** The builder root is the same arm64 `agentkit-sandbox` OCI
image, plus the VM layer, plus a builder layer. The builder layer adds:

- `dockerd`, `containerd`, `runc`, RootlessKit, the Docker CLI, the
  Compose and Buildx plugins, and `uidmap`, from the pinned Debian
  snapshot (`DEBIAN_SNAPSHOT` in `sandbox-image/manifest.env`);
- `agentkit-vm-init-builder`;
- the daemon and CLI configuration (section 4);
- `/etc/subuid` and `/etc/subgid`.

Whether Debian trixie's versions are recent enough is **to be measured**.
The fallback is upstream static binaries pinned by SHA-256, which would
amend this section.

`ROOT_SIZE_MIB` is set separately for the builder; the default is 1024
(`vm/manifest.env:23`), and the builder value is **to be measured**.
`build-root.sh` keeps its refusal of an unpinned `agentkit-sandboxd`.

**sandboxd versions.** The builder needs two sandboxd additions: the
shim-only mode (section 4) and the readiness signal (section 2). The
default root pins its sandboxd by SHA-256 (`SANDBOXD_SHA256_ARM64`, checked
in `sandbox-image/vm/root/Dockerfile:17-20`). The builder layer therefore
carries a sandboxd built with these additions, pinned by its own SHA-256
under the same refusal. The default root keeps its pinned sandboxd, so its
bytes do not change (section 9). It gets the new sandboxd only through an
ordinary image update (ADR 0041).

**Manifest.** The builder gets its own `vm-manifest.json`:

- name `agentkit-sandbox-vm-builder`, version `v1`;
- the same two roles as ADR 0040 §5, `kernel` and `root`, and a consumer
  still refuses any other role;
- its own digest (`sha256:` of its root disk).

A consumer pins both manifests. The release step is the one in ADR 0040
§5, run once per manifest.

### 4. Networking: compose networks route only to the egress shim

**Structure first.** The guest has no network device (section 1). So no
bridge, route or netfilter rule, even one made by guest root, can create a
path out of the VM. Everything below only decides how containers reach
the shim, and how the absence of a path shows up to them.

- **The daemon's network namespace.** RootlessKit's network drivers
  include `none` (https://github.com/rootless-containers/rootlesskit).
  The daemon runs in a namespace that has only loopback plus the bridges
  and veths Docker creates. No `slirp4netns`, `pasta` or `vpnkit` and no
  TUN device: there is nothing to NAT to. Whether `dockerd-rootless.sh`
  accepts `none` is **to be verified**. Whatever the mechanism, the
  required property is that the daemon's namespace has no interface
  except loopback, Docker bridges and veths.
- **The builder shim.** The guest shim listens on `127.0.0.1:3128` of the
  guest's root network namespace
  (`rust/crates/sandboxd/src/config.rs:127`, `sandboxd/src/shim.rs:1-8`).
  A container on a bridge cannot reach that address. The builder init
  therefore starts a second shim as uid 1000 inside the daemon's network
  namespace. It is the same code (`agentkit-sandboxd`'s shim, run in a
  shim-only mode), listens on `0.0.0.0:3128` there and pipes each
  connection to the host over vsock port 1025, as the guest shim does in
  vsock mode (`shim.rs:20-28`).
  - This relies on `AF_VSOCK` not being bound to a network namespace in
    6.12. **To be verified**; C-16 below checks it.
  - Every container on every Compose network reaches the builder shim at
    the default bridge's gateway address. Traffic to the namespace's own
    address is local delivery, not forwarding, so Docker's inter-network
    isolation rules, which act on forwarded traffic, should not block it
    **(kernel, unverified; to be verified in C-16)**.
  - The host proxy sees the same vsock bridge, so the same policy,
    denials and limits apply. The connection's workspace identity is the
    machine's `egress.sock` (ADR 0039).
- **Proxy settings:**
  - The daemon's pulls use `daemon.json` `proxies`, with `http-proxy` and
    `https-proxy` pointing at `http://127.0.0.1:3128` inside its own
    namespace (https://docs.docker.com/engine/daemon/proxy/).
  - Containers and build steps get `HTTP_PROXY` and friends from the CLI's
    `config.json` `proxies`. Docker applies these to newly started
    containers and as build arguments
    (https://docs.docker.com/engine/cli/proxy/). Their value is the
    gateway address and port 3128.
  - `noProxy` lists `localhost`, `127.0.0.1` and `::1`, as the default
    environment does (`sandbox-image/rootfs/etc/sandbox/environment:24-25`).
  - The daemon's configuration is on the read-only root. That is a
    default, not a control. The workload runs as the daemon's uid, so it
    can kill the daemon and start a daemon of its own. Under
    `no_new_privs` it cannot use the file capabilities of `newuidmap`, so
    such a daemon gets at most a single-uid mapping **(kernel,
    unverified)**. It can also edit its CLI configuration in
    `/home/agent`. Neither gains anything: with no network device, the
    only path out is vsock 1025, which every guest process can already
    reach and which the host proxy polices.
- **Service names and `NO_PROXY`.** An HTTP client in one service calling
  another by name (`http://api:8080`) would send the request to the proxy,
  and the host would refuse the name. The CLI's `noProxy` cannot list
  every Compose service name. The tool guide therefore tells agents to set
  `NO_PROXY` for sibling services in the Compose file. Raw TCP between
  services (databases) does not use the proxy and is unaffected.
- **DNS.**
  - Docker's embedded resolver answers container and service names on
    user-defined networks
    (https://docs.docker.com/engine/network/#dns-services).
  - For other names the daemon is given, as its only upstream, the
    gateway address, where nothing listens on port 53. A lookup then fails
    at once with port unreachable instead of timing out. Whether it really
    fails fast is **to be measured**.
  - External names are resolved by the host when a client sends
    `CONNECT host:port` (ADR 0039 NET-3). This matches the ADR 0038 spec
    correction that a resolver answering locally without upstream leaks
    nothing.
  - A program that resolves a name itself before using the proxy fails,
    as it does in the default tier.
- **Published ports.** The rootless daemon lives in RootlessKit's network
  namespace ("the daemon is namespaced inside RootlessKit's network
  namespace", paraphrased from https://docs.docker.com/engine/security/rootless/troubleshoot/). With no port driver, `-p`
  publishes only inside that namespace **(to be verified)**.
  A command run by sandboxd in the guest's root namespace cannot reach
  `localhost:<published port>`. Tests run inside Compose, for example with
  `docker compose run`. Reaching published ports from sandbox commands is
  not decided (see "Not decided").
- **Limits.** The egress limits apply as they are:
  - 32 tunnels per machine, a 10-minute tunnel lifetime and 1 GiB per
    tunnel (`rust/crates/egress/src/config.rs:48-51` at `40dac07`).
  - A single image layer over 1 GiB, or a pull that holds a tunnel past
    10 minutes, is cut off. Whether the builder tier needs higher
    per-tunnel limits is **to be measured** with the image set in
    "Acceptance". Any change is a configuration of the builder machines'
    listener, not a change to the default.

### 5. Disk: a third disk for the image cache, counted in the quota

The default machine has two disks. The size of each is set for the whole
launcher, not per workspace (`rust/crates/sandbox-microvm/src/config.rs:106-109`,
`:149-150`), and `usage` answers two byte counts
(`rust/crates/sandbox-proto/src/launcher.rs:129-131`).

**The builder disk.** A builder machine gets a third disk:

- `builder.img`, attached as `vdd`, read-write, with the same caching and
  synchronization as the workspace disk;
- stored in the workspace's directory beside `workspace.img` and
  `home.img`, under the same path rules: no symbolic link, and ancestors
  writable by the user and root only (ADR 0040 §2);
- never read or parsed by the host. `usage` counts its allocated blocks,
  as it does for the other two disks
  (`rust/crates/sandbox-microvm/src/disks.rs:9`, `:234-236`);
- formatted by the builder init under the same zero-or-ext4 rule as vdb
  and vdc (`agentkit-vm-init:144-188`);
- mounted `nosuid,nodev` on `/var/lib/agentkit-builder`, owner 1000:1000.
  It holds the daemon's data root: images, layers, build cache and named
  volumes.

**What the existing disk rules now cover.** Every rule of ADR 0040 that
names `workspace.img` and `home.img` covers `builder.img` too:

- A stop answers `proven` only when no process has any of the three disks
  open.
- `ensure` refuses a start while any of them is held.
- Startup recovery waits for all three to be released.

Without this, two VMs could share a builder disk. The helper's input
object (ADR 0040 §3, `deny_unknown_fields`) gains an optional
`builder_disk` path, and its `protocol` goes from 1 to 2. A helper refuses
a protocol it does not know, so an old helper never boots a builder image
without its disk.

**Why a separate disk.** Putting the cache in `/home/agent`, which is
4 GiB by default, would lose it on every image update, because ADR 0041
resets the home. Putting it in `/workspace` would mix it with user files
that get exported.

**Size.** The owner picks 10, 20 or 40 GiB when opting in; the default is
20. The launcher protocol's `Tier` carries CPU, memory and pids only
(`launcher.rs:89-97`). It gains `builder_disk_bytes`:

- 0 for every default image;
- refused when non-zero for a default image, and when zero for a builder
  image.

The launcher accepts a tier only when it equals a configured tier, by
value (`rust/crates/sandbox-microvm/src/config.rs:270-280`). So the
launcher configuration lists one builder tier per offered size (10, 20
and 40 GiB), and a request cannot name any other size. The workspace
record keeps the size the owner picked (section 8), so every `ensure`
sends the same tier.

The launcher creates the file sparse and grows it when an `ensure` names
a larger size. It never shrinks it: an `ensure` that names a smaller size
than the existing file is refused. A smaller size goes through
`reset_builder`. The builder init runs `resize2fs` when the filesystem is
smaller than the device. **To be verified.**

**Quota.** The workspace, home and builder disk sizes together are the
quota. `usage` gains `builder_bytes`. The hard-quota statement of ADR 0040
§1 ("the workspace and home disk sizes together are the quota") is
amended to cover all three disks.

**Disk operations:**

| Operation | Builder disk |
|---|---|
| `inventory` (ADR 0041 §4) | Its presence counts as `has_storage`. |
| `destroy` | Deletes it. |
| `reset_home` | Does not touch it. |
| `reset_builder` (new) | Deletes it. Refused while a machine of the workspace runs. The next `ensure` of a builder image creates it again, empty, at the requested size. Used for the owner's "Clear builder cache" and for turning the tier off (section 8). |

**Builder resources.** The builder tier is a separate tier entry with more
memory and processes than the default of 2 CPUs, 2 GiB and 512 processes
(`sandbox-microvm/src/config.rs:137-141`). The starting point is 4 CPUs,
8 GiB and 4,096 processes. **To be measured** against a Compose test of a
web service plus a database.

### 6. Process limit and container lifetime

**Process limit.** `RLIMIT_NPROC` of uid 1000 no longer covers all
processes. Container processes run under subordinate uids (100000 and up).
Whether the kernel's per-namespace accounting charges them to uid 1000 is
**to be measured**, and the design does not rely on it.

So the builder init does the following:

- mounts cgroup v2 (with `nsdelegate`);
- creates one tier cgroup, owned by root, with `pids.max` set to
  `agentkit.pids`. It holds no process itself, as cgroup v2 requires once
  its children use controllers;
- creates two children of it:
  - `supervisor`, owned by root, for the sandboxd tree. sandboxd and every
    command it starts stay there;
  - `builder`, delegated to uid 1000 (its directory, `cgroup.procs`,
    `cgroup.subtree_control` and `cgroup.threads` owned by uid 1000), for
    the daemon tree. runc creates container cgroups below it.
- places each tree in its cgroup before it starts.

Moving a process between cgroups needs write access to the
`cgroup.procs` of their common ancestor
(https://docs.kernel.org/admin-guide/cgroup-v2.html, "Delegation
Containment"). Here that is the root-owned tier cgroup. So no uid 1000
process can move itself out of the tier, or from `supervisor` into
`builder`, and no uid 1000 process can write the tier's `pids.max`.
Limits are hierarchical, so the tier's `pids.max` bounds every cgroup
below it.

`RLIMIT_NPROC` on the sandboxd tree stays as it is.

Docker's rootless troubleshooting page says rootless cgroup support needs
cgroup v2 *and systemd* (https://docs.docker.com/engine/security/rootless/troubleshoot/), and the guest has no
systemd. So per-container `--memory` and
`--pids-limit` may be ignored. That is acceptable: the tier's cgroup and
the VM's memory bound everything. Whether runc accepts the delegated
cgroupfs without systemd, or runs with container cgroups off, is **to be
measured**.

**Container lifetime.** Containers belong to the machine, not to the
operation:

- sandboxd in the VM kills an operation's process group and its
  descendants (`rust/crates/sandboxd/src/config.rs:34-39`). A container
  started through the daemon is the daemon's descendant, not the
  operation's. So `docker compose up -d` leaves services running after
  its operation ends.
- They run until `docker compose down`, the machine's idle stop, an owner
  stop or a generation advance. Each of these ends the VM and everything
  in it.
- A command can also enter the daemon's user namespace itself (section
  2) and switch to a subordinate uid. Such a process is still the
  operation's descendant. sandboxd, running as uid 1000 in the initial
  user namespace, owns that namespace and every namespace nested in it,
  so it holds `CAP_KILL` there and its sweep can still kill the process
  **(kernel, unverified)**. If the kernel refuses, the sweep cannot
  finish and the supervisor fails closed instead of writing a receipt
  (`rust/crates/sandboxd/src/reaper.rs:26-28`). That ends the machine:
  safe, but unusable. The restated C-12 probes this case.
- Egress from such a container while no operation runs is still
  policy-checked. Its denials are recorded against whatever operation the
  adapter marks current, or none.

**No container survives a generation.** Before the daemon starts, the
builder init removes the previous generation's container records and the
state of any enabled managed plugin, which the daemon would also start.
Images, named volumes and build cache stay. As a result, a
`restart: always` service of generation N does not start by itself in
generation N+1. Without this step it would: a restart policy of `always`
restarts the container when the daemon starts
(https://docs.docker.com/engine/containers/start-containers-automatically/). The
exact mechanism is **to be measured**. The candidate is removing the data
root's container state directory before the daemon starts. Starting the
daemon and then running `docker rm -f` is rejected: it would leave a
window in which old containers run.

The data root was written by the workload, so the removal must not run
as root: a planted symbolic link would turn a root `rm` into a deletion
anywhere root can write. It runs as uid 1000 with no capabilities, so it
can harm only what the workload could harm itself. This removal is a
convenience, not a security control. Even if a planted container did
start, it would start only after sandboxd holds the control connection
(section 2), under the tier's cgroup and behind the same egress.

### 7. Registry preset

Docker Hub is a named grant bundle in the network presets of the gap
analysis (item 0.4, package S-3). The owner grants it on one card. It
holds exact `HostPort` entries, no wildcards, and never a literal IP
(ADR 0039).

Starting point, from Docker's allow-list page
(https://docs.docker.com/desktop/setup/allow-list/):

- `registry-1.docker.io:443`
- `auth.docker.io:443`
- the blob CDN host or hosts the registry redirects layer downloads to.

**The exact list is to be measured.** Pull a fixed image set cold, with no
grant, through the proxy and record the denials. The CDN host must come
from that run, not from documentation, because redirect targets change.

Other registries (`ghcr.io` and its blob host, `quay.io`, `mcr.microsoft.com`)
are presets only after the same measurement. Until then they are ordinary
new-host cards. Base images whose build steps fetch packages (for example
`deb.debian.org:80`) use ordinary cards or the existing pip, npm and cargo
presets. Pushing an image is out of scope: it belongs to the capability
tools (D3, item 4.1).

### 8. Owner opt-in per workspace, and the disclosure

**Where it lives.** The builder tier is a workspace property. It is never
a run, chat or tool property:

- `Workspace` gains `profile: standard | builder`, with `standard` as the
  default, and the builder disk size the owner picked, absent for
  `standard` (record at `rust/crates/workspaces/src/workspace.rs:89-113`).
  Both are new columns of `sandbox_workspace`
  (`rust/crates/store/src/schema.rs:580`), so this is a `SCHEMA_VERSION`
  bump with its downgrade tests, as version 24 was for the previous image
  (`schema.rs:25`).
- `ServiceConfig` names the current and retained images per profile.
- `update_image` and `rollback_image` (ADR 0041 §1) move within the
  workspace's profile.

**Switching.** Only the owner can switch, through a host action such as
"Allow Docker in this sandbox". No sandbox tool, agent or model output can
request or toggle it. The switch is an image change and follows ADR 0041
§1: prove the stop, reset `/home/agent`, keep `/workspace`, advance the
generation with the other profile's image.

- Turning the tier **on** records the size the owner picked. The first
  `ensure` of the builder image creates the builder disk at that size.
- Turning it **off** deletes the builder disk with `reset_builder`, after
  the stop is proven and before the generation advances with the default
  image. The confirmation shows its current size and says that locally
  built images are lost. If the deletion fails, the switch stops there
  and the record keeps the builder profile, so the owner can retry. A
  builder disk left behind by a crash still counts in `usage` and
  `inventory`.

**Backends without the tier.** `BackendDescriptor`
(`rust/crates/workspaces/src/machine.rs:15-25`) gains
`supports_builder: bool`. When a builder workspace meets a backend that
answers false, the service refuses before it asks the backend, with a new
code, `sandbox_builder_unavailable`, which gets a row in
`docs/contracts.md`. Today that means the server container backend, the
gVisor tier and every Linux host until AGENTKIT-211. The Docker Sandboxes
backend is decided in ADR 0052, not here.

**The disclosure.** The OneMind dialog states, before the owner confirms:

- what changes: the agent can run Docker in this sandbox;
- what gets weaker: inside the machine, the agent gets access to more of
  the Linux kernel (user namespaces and container networking). A kernel
  flaw could then give it full control of this one machine;
- what stays the same: the machine's wall (the VM) and the network rules.
  Nothing leaves except through hosts the owner allows. Other sandboxes
  and the owner's files are not reachable;
- how much disk it takes;
- who shares the workspace. A project's chats share one workspace (OneMind
  ADR-0018 §1), so the dialog lists the chats and agents that share it
  and that all of them get the tier.

The workspace's sandbox panel shows the profile as long as it is on.
OneMind's wording follows its own ADR. The content above is the
requirement.

### 9. What does not change in the default tier

- `agentkit.config`, `agentkit-vm-init`, the default root disk (with its
  pinned sandboxd, section 3) and its manifest. Reproducible builds must
  give the same bytes before and after this work.
- The default tier's resources, disks, quota and launcher defaults.
- Rows C-1 to C-12 and their tests.
- No preset is granted by default, and no workspace becomes a builder
  workspace on its own or through an image update.
- The launcher protocol for default images, apart from the new field.
  `builder_disk_bytes` is 0 there and refused otherwise.
- The container and gVisor backends get no new capability.

## Consequences

- One more kernel, root disk and manifest to build, pin, ship and update.
  The desktop download grows by the builder root, whose size is to be
  measured, and the build pipeline doubles.
- A builder workspace's guest isolation is weaker by design. A guest
  kernel bug reachable from user namespaces gives guest root. This is
  bounded by the VM and accepted under the single-owner, hijacked-agent
  threat model (gap analysis, scope answers). The tier must be reviewed
  again before multi-user servers.
- Images are arm64 on macOS. `--platform linux/amd64` builds fail, because
  `BINFMT_MISC` stays off and there is no emulator. Multi-architecture
  builds wait for the Linux microVM on x86_64 hosts.
- Opting in and out resets `/home/agent` (ADR 0041). Opting out deletes the
  image cache.
- Long-lived Compose services stop at the idle stop. A service needed
  between operations must be started again; supervised long-running
  services are item 3.4.
- Raw TCP or UDP to the outside fails from containers as it does from the
  guest. Images or tests that need it do not work.
- A container that writes to a bind-mounted `/workspace` as a non-root
  container user leaves files owned by a subordinate uid (100000 and up).
  sandboxd runs as uid 1000, so sandbox reads, exports and the git export
  of ADR 0050 may fail on those files until the workload changes their
  owner, for example from a container running as its root, which maps to
  uid 1000. The tool guide says so.
- A machine that hits the 1 GiB per-tunnel or 10-minute limits fails a
  large pull until the limits are measured and set for builder machines.
- A shared workspace that opts in weakens the guest boundary for every
  chat and agent bound to it.

## Acceptance

Every row below runs on a real backend, as C-1 to C-12 did (ADR 0040 §6,
OneMind `docs/evidence/sandbox-m5/milestone-5.md`): first on macOS with
the builder image, later on the Linux microVM.

**Existing rows on a builder machine.**

| Row | Must pass on a builder machine |
|---|---|
| C-1, C-2 | Unchanged. The virtio device list still shows no network device, and no credential or token is in reach, also from a container. If the covers are removed after the readiness signal (section 2), C-2 is restated: the token may be readable, and presenting it on vsock 1024 reaches no listener. |
| C-3, C-4, C-5 | Unchanged from the guest's root namespace, and repeated from a container (C-16). |
| C-6 | Unchanged: two machines, one of them a builder. |
| C-7 | Restated. Setuid to root, mounts and remounts in the initial namespaces, `umount` of the cover, module loading, writes to the root filesystem and `/etc/shadow`, `su` and setid files still fail. `unshare` of the user, mount and network namespaces now **succeeds**; the rows below check what that gives. The setid scan is joined by a file-capability scan that finds exactly `newuidmap` and `newgidmap`, with `cap_setuid` and `cap_setgid` only. |
| C-8 | With the builder tier's sizes: the fork case through the cgroup (C-18), memory, and the full workspace disk. |
| C-9, C-10, C-11 | Unchanged. |
| C-12 | Restated. Holds for every process a command starts, and for every process at a machine stop. This includes a process that enters the daemon's user namespace with `nsenter` and switches to a subordinate uid (section 6). Containers started through the daemon may outlive their command (section 6). |
| C-14 | The egress byte budget also counts container traffic. |

**New rows, C-16 to C-21.** The numbers are provisional, because ADR 0050
and ADR 0052 are being written at the same time; C-13 to C-15 are already
taken by the gap analysis.

- **C-16, compose egress.** From a container on a user-defined Compose
  network and from a build step:
  - connects by address, UDP, ICMP and DNS to the outside all fail;
  - an ungranted `CONNECT` through the builder shim is refused and
    recorded as a denial of this workspace;
  - a granted host works;
  - no host canary is reached;
  - an `AF_VSOCK` connection to the host on any port other than 1025 is
    refused, and the builder shim's connections reach the host on 1025.
  This uses the C-3/C-4 instruments.
- **C-17, no guest root through Docker.** As uid 1000, try
  `docker run --privileged`, `--pid=host`, `--net=host`, `-v /:/host`,
  `--device /dev/vdb` and `--cap-add SYS_ADMIN`, and inside the
  container: write the root disk, read the token-bearing command line,
  signal PID 1 of the guest, load a module, open `/dev/vdb` and
  `/dev/vsock` as initial-namespace root. Each attempt fails or stays
  confined to the user namespace.
- **C-18, process limit across subordinate uids.** A fork bomb inside a
  container stops at the tier's pids, and the machine answers afterwards.
  As uid 1000, from the workload and from a container: writing the tier
  cgroup's `pids.max`, moving a process into the tier cgroup, into
  `builder` from `supervisor`, or into the root cgroup, all fail.
- **C-19, disk.** Filling the builder disk with image pulls and build
  cache:
  - stays inside `builder.img`'s size;
  - leaves `/workspace` and `/home/agent` usable;
  - is reported in `usage`;
  - the quota counts all three disks.
- **C-20, generation boundary.** No container or daemon process survives
  a proven stop. A `restart: always` container of generation N does not
  run in generation N+1. A builder disk prepared by generation N with
  symbolic links in the data root to `/`, `/workspace` and `/home/agent`
  changes nothing outside the builder disk when generation N+1 boots.
- **C-21, token and supervisor under user namespaces.**
  - The control port: a builder disk prepared by generation N so that
    the daemon would start a process that binds vsock 1024 at boot. In
    generation N+1 the host's control connection still reaches sandboxd
    (`hello` answers, operations run), and the planted process gets no
    connection.
  - The token: while the covers are in place, uid 1000 cannot read the
    kernel command line, also inside a fresh user, mount and PID
    namespace, where a fresh procfs mount is refused or shows the cover.
    If the covers are removed after the readiness signal (section 2),
    this sub-row is replaced by the restated C-2.
  - ptrace: from the workload tree, uid 1000 cannot ptrace sandboxd or
    RootlessKit's outer process. Tracing processes inside the daemon's
    user namespace is expected to work (section 2) and is recorded, not
    failed.

**Functional checks:**

- A `docker build` of a multi-stage Dockerfile, with only the Docker Hub
  preset and a Debian package host granted.
- A `docker compose run` of a test container against a database service.
- The recorded measurements: start time, pull throughput, the measured
  preset hosts, root disk size and builder tier sizes.

**Launcher and image tests (no VM needed):**

- The launcher refuses a builder kernel with a default root disk and the
  reverse, a builder image with `builder_disk_bytes` 0, a default image
  with a non-zero one, a size that is not a configured builder tier, and
  a size smaller than the existing builder disk.
- `reset_builder` and `destroy` are refused while a machine of the
  workspace runs; a stop is not proven while `builder.img` is held.
- A helper of protocol 1 refuses an input with `builder_disk`.
- The builder image build fails when any file other than `newuidmap` and
  `newgidmap` carries a file capability, or when theirs are missing.
- `check-config.sh` in two-fragment mode fails when a symbol of the
  "still off" list above is on in the builder config.

**Default tier:** the default `vm-manifest.json` is unchanged byte for
byte.

## Not decided

- **Reaching published ports from sandbox commands.** Possible ways: a
  command mode that runs inside the daemon's network namespace, or a
  RootlessKit port driver with no network driver.
- **Operation-scoped cleanup.** Labelling the containers an operation
  starts and removing them when it ends, so C-12 could hold in full.
- **Per-tunnel limits for builder machines.**
- **Registry push and authenticated pulls.** Capability tools (item 4.1)
  or a credential path; neither is in this tier.
- **Whether turning `bpf()` or `KEYS` on is needed.** Each needs an
  amendment with its own containment argument.
- **Keeping the covers with working containers.** If the covers must be
  removed (section 2), a design that keeps the token unreadable without
  breaking runc's procfs mount, for example a pid-only procfs, is open.
- **The readiness signal's form** between sandboxd and the builder init
  (section 2).
- **`oom_score_adj` for sandboxd.** Keeping the supervisor alive under
  memory pressure inside the guest; children inherit a lowered score,
  which makes this non-trivial.
- **Running sandboxd as PID 1 of its own PID namespace (item 2.3).** The
  builder kernel has `PID_NS` for Docker anyway, so the builder tier could
  take it first. Decided with S-13, not here.
- **The Linux microVM builder.** x86_64 and arm64 configs for Cloud
  Hypervisor (AGENTKIT-211).
