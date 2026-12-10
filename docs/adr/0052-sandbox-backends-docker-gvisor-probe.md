# ADR 0052: More sandbox backends (gVisor, Docker Sandboxes), backend selection and Proxmox

Status: Proposed (2026-12-10). Implements items 2.1 (gVisor tier), 2.6
(Docker Sandboxes backend), P.1 (Proxmox qualification) and P.2 (startup
backend probe) of the sandbox gap analysis, under owner decision D4
("gVisor interim, then microVM"), the scope answers of 2026-12-10 (threat
model: a hijacked agent with a single owner; platforms: macOS desktop,
self-hosted Linux with KVM, cloud Linux without KVM) and the third-round
answer on Docker ("new backend on Docker Sandboxes; keep our egress as
the only path out; refuse it if a hard invariant cannot hold").

Once accepted, this ADR amends:

- ADR 0038: `BackendDescriptor` gains a boundary field (section 5.4);
- ADR 0039 "Launcher": the launcher protocol gains `describe`, and the
  launcher's `oci_runtime` gains `auto` (sections 3 and 5);
- ADR 0039 "Supervisor" and "Guest protocol": `agentkit-sandboxd` gains
  a stdio control transport and the `hold` and `egress-carrier` modes,
  and `agentkit-sandbox-proto` gains an egress multiplex message set
  (section 4.3);
- ADR 0040 §1: the only change it allows in `agentkit-sandbox-container`
  is a config field for the `describe()` kind and quota. Filling the
  descriptor from the launcher's `describe` widens that (section 5.4);
- ADR 0041: a second image, derived from the default one, for the Docker
  Sandboxes backend (section 4.3).

Apart from that §1 amendment, it does not change ADR 0040, and it does
not change ADR 0051. ADR 0051 adds `supports_builder`
to the same descriptor (ADR 0051 §8). The two fields are independent, and
the Docker Sandboxes and gVisor backends both answer `false` there.

**Citation basis.** Code citations are at commit `40dac07` unless marked
otherwise. The `oci_runtime` field, `HostConfig.Runtime` and the pinned
seccomp profile of the container launcher exist only as uncommitted
changes in the working tree (work package S-1). They are cited as
**(uncommitted, S-1)**, and their line numbers may move. At `40dac07`
the template sends `SecurityOpt: ["no-new-privileges"]` and no runtime
(`git show 40dac07:rust/crates/sandbox-launcher/src/template.rs`, lines
70-72).

**External sources.** Docker Sandboxes facts come from Docker's pages,
release notes and blog, linked where used and read on 2026-12-10. gVisor
and Proxmox facts come from their documentation and from gVisor's
`runsc/config/flags.go`. Those pages were read through a summarising
fetch, so the wording here is a paraphrase, not a quotation. Text in
quotation marks was returned by that fetch when it was asked to quote.
It was not checked character by character against the page. Anything
marked **unverified** was not confirmed against a primary source. Anything
marked **spike** is an open question that blocks or shapes the work.

**Nothing was run.** This host has no `/dev/kvm`, no `sbx` and no `runsc`
(checked with `ls /dev/kvm` and `which`). No gate, suite or containment
row ran for this ADR.

## Context

Today there are two real backends, and both reach the service through the
same adapter:

- **Linux server.** A hardened container started by
  `agentkit-sandbox-launcher` from a fixed template (ADR 0039 "Launcher").
  The template sets:
  - `NetworkMode: none`;
  - `CapDrop: ALL`;
  - `no-new-privileges`;
  - a read-only root;
  - user `1000:1000`;
  - pids, memory and CPU limits by tier;
  - one read-only bind mount, the machine's socket directory.

  Source: `git show 40dac07:rust/crates/sandbox-launcher/src/template.rs`,
  lines 25, 49 and 69-104. The container shares the host kernel.
- **macOS desktop.** A Virtualization.framework microVM behind
  `VmLauncher`, which answers the same launcher protocol (ADR 0040 §1).

Elsewhere there is no sandbox:

- Linux and Windows desktops are refused: "the desktop sandbox runs on
  macOS only" (OneMind `src-tauri/src/sandbox_host/launcher.rs:112-122`).
- A OneMind server composes a sandbox only with `--sandbox-launcher`,
  `--sandbox-socket-dir` and `--sandbox-image-digest` together
  (`src-tauri/crates/onemind-server/src/config.rs:74-78`).
- The server's start banner names only the launcher socket, not the
  boundary (`src-tauri/crates/onemind-server/src/main.rs:427-433`).

The service sees one descriptor:

- `kind` is a free string;
- `supports_status_after_host_loss` and `enforces_disk_quota` are flags
  (`rust/crates/workspaces/src/machine.rs:12-25`).

The container adapter answers kind `container` or `microvm`
(`rust/crates/sandbox-container/src/port.rs:19-36`). A container running
under gVisor would also report `container`. So nothing tells the owner
which boundary is actually in force.

Three needs drive this ADR:

1. **Cloud Linux without KVM** needs something stronger than a shared
   kernel before a Linux microVM exists (D4). gVisor's default platform,
   systrap, works on machines without virtualization support
   (<https://gvisor.dev/docs/architecture_guide/platforms/>).
2. **The owner asked for Docker's microVMs** when Docker is present. Docker
   Sandboxes (`sbx`) is a microVM product: Docker wrote its own VMM over
   Hypervisor.framework, Windows Hypervisor Platform and KVM, and each
   sandbox runs its own kernel
   (<https://www.docker.com/blog/why-microvms-the-architecture-behind-docker-sandboxes/>).
   It is a vendor-managed agent runtime, though, not an isolation
   primitive. Section 4 shows where it does not fit our invariants.
3. **A host may silently run the weakest boundary.** This covers a Proxmox
   VM without nested virtualization, or a server whose launcher was set up
   without runsc. P.2 asks that the owner can see which boundary is active.

## Decision

### 1. The backend checklist

A backend is admitted only if it meets every **hard** item. It must
record and disclose each **recorded** item it does not meet. The items
restate existing rules and add no new guarantee.

Where each invariant is stated:

- The backend-supplied parts of INV-1 to INV-9 are stated on the port
  (`rust/crates/workspaces/src/backend.rs:1-125`). The conformance suite
  checks them (`rust/crates/testkit/src/conformance/sandbox_backend.rs:1-18`).
- INV-1 and INV-3 to INV-7 are service properties. Only their backend side
  is checked there: idempotent dispatch, stable receipts and stop proofs
  (same file, lines 17-18).
- INV-10 and NET-1 to NET-9 are stated in ADR 0039 ("Egress proxy",
  "Tests"). They are run by the real-backend network suite
  (`docs/evidence/sandbox-m2/wp-2.1-conformance.md`, "Network suite").
- C-1 to C-12 are the containment rows of Milestone 5. They are listed
  with their tests in OneMind `docs/evidence/sandbox-m5/milestone-5.md`,
  section WP-5.1.

**Hard items.** If any one fails, the backend is refused.

| # | Item | Source | Checked by |
|---|---|---|---|
| H-1 | Port conformance: idempotent dispatch, a conflict on a different args hash, stable receipts, bounded output, generation refusals and inventory | `backend.rs:21-125` (INV-2, INV-8, INV-9); ADR 0041 §4 | `agentkit-testkit` backend suite on the real backend |
| H-2 | **Stop proof by verified absence.** `Stopped` only when the runtime itself shows that no process of the generation runs and none can write the storage. "No record" is `Unproven`. A generation never runs twice, and the records survive a restart of the launcher | `backend.rs:78-93` (INV-5, INV-6); ADR 0039 "Launcher" (one container per generation) | conformance suite (stop proofs); C-12 |
| H-3 | **Nothing leaves without a grant.** A connection by address, over UDP, over ICMP or by DNS reaches nothing outside. A granted host works only through `agentkit-egress`, which applies NET-2 to NET-8. A backend may put more filters behind our egress, but nothing may bypass it | INV-10, NET-1 to NET-8 (ADR 0039); C-3, C-4, C-5 | network suite; C-3 to C-5 |
| H-4 | **No host path or host credential in reach.** No bind mount of user files. No host socket other than the machine's own control and egress endpoints, and no relay to any other. No credential or channel token readable by the workload | ADR 0038 decision 10(g); ADR 0039 "Topology" (NET-7); C-1, C-2, C-6 | C-1, C-2, C-6 |
| H-5 | **No root for the workload.** It runs as uid 1000 and cannot gain root or capabilities inside the guest: no sudo, no setuid file, no reachable container-daemon socket | template `User 1000:1000`; image `sandbox-image/Dockerfile:106-116, 132`; ADR 0040 §4; C-7 | C-7 |
| H-6 | **One channel per generation.** One control channel, opened once, which the workload cannot take over: handshake with protocol, generation, image digest and token. The channel's end ends the machine | ADR 0039 "Handshake", "No host-loss survival"; ADR 0040 §3 | C-11; conformance |
| H-7 | **Exactly the pinned image.** The machine boots only the image digest the host pinned. A mismatch refuses the start | ADR 0039 "Launcher" (image by digest); ADR 0041 §3 | launcher tests; `hello` digest check |
| H-8 | **Limits per tier.** The pids, memory and CPU limits hold. Disk is at least soft-checked by the service | ADR 0039 "Launcher"; C-8 | C-8 |
| H-9 | **No process outlives a proven stop**, and the machine never outlives the host-side process that holds it | ADR 0039 "No host-loss survival"; ADR 0040 §3 "Lifetime"; C-12 | C-12 |

**Recorded items.** Where a backend misses one of these, its descriptor
and the owner-facing text say so.

| # | Item | Today's holders |
|---|---|---|
| R-1 | The guest has no network device at all | container (`NetworkMode: none`), macOS VM (ADR 0040 §3) |
| R-2 | AgentKit owns the guest kernel config, the init and the boot command line (ADR 0040 §4 hardening) | macOS VM |
| R-3 | The isolation boundary is a hypervisor, not a shared or user-space kernel | macOS VM |
| R-4 | Every component in the control and data path is AgentKit code or an open-source runtime whose API we pin | container, gVisor, macOS VM (Apple's VM service aside) |
| R-5 | Hard disk quota | macOS VM (`enforces_disk_quota`) |
| R-6 | Status after host loss | none (`supports_status_after_host_loss: false` everywhere) |
| R-7 | No state shared with the owner's other use of the same tool | container, gVisor, macOS VM |
| R-8 | H-4 in its plain form: the guest reaches no host endpoint other than the machine's own | container, gVisor (once C-23 passes), macOS VM |
| R-9 | H-9 in its plain form: the machine never outlives the host-side process that holds it | container, gVisor, macOS VM |

R-8 and R-9 exist only for the restated H-4 and the weakened H-9 of
section 4. They become recorded items only if the owner accepts those
restatements (4.1). Until then, H-4 and H-9 stay hard, and a backend
that misses them is refused.

### 2. How each backend meets the checklist

| | Container (runc) | gVisor (runsc) | macOS VM | Linux microVM (AGENTKIT-211) | Docker Sandboxes |
|---|---|---|---|---|---|
| Hard items | H-1, H-3 and the NET rules qualified in M2 (conformance suite, network suite, manual checks). The C-row suite has run on the macOS VM only | **To qualify** (section 3) | All, qualified in M5 | To be built | **Not met on current evidence** (section 4) |
| R-1 no NIC | yes | yes (`NetworkMode: none`; netstack loopback only) | yes | yes (planned) | **no**: the guest has networking behind Docker's proxy |
| R-2 own kernel and init | no (host kernel) | no (gVisor Sentry) | yes | yes (planned, same config) | **no**: Docker owns kernel, init and VM config |
| R-3 hypervisor | no | no (user-space kernel) | yes | yes | yes (Docker's VMM) |
| R-4 open, pinned path | yes | yes | yes | yes | **no**: proprietary CLI and daemon carry the control stream |
| R-5 hard disk quota | no | no | yes | yes (planned) | no (no per-sandbox disk limit documented) |
| R-7 no shared state | yes | yes | yes | yes | **no** on a desktop that shares the owner's `sbx` state |
| R-8 plain H-4 | yes | to qualify (C-23) | yes | yes (planned) | **no**: Docker's proxy and resolver are reachable (4.1) |
| R-9 plain H-9 | yes | yes | yes | yes (planned) | **no**: the sandbox outlives a launcher crash until the next start (4.3) |

The containment suite lives in
`sandbox-microvm/tests/real_vm_containment/` and needs the
`AGENTKIT_MICROVM_*` variables (OneMind
`docs/evidence/sandbox-m5/milestone-5.md`, WP-5.1). So C-1 to C-12 have
not run against the container launcher. A work item of this ADR ports
that suite to a harness that runs over any launcher socket. The gVisor,
Docker Sandboxes and Proxmox acceptance below depend on it, and so does
a first C-row run on the plain container.

The Linux microVM is AGENTKIT-211, on Cloud Hypervisor. It reuses the
macOS guest kernel config, the init and the vsock transport. It is listed
here only so the probe has a place for it. Its own ADR decides it.

### 3. gVisor tier on the container backend

**Shape.** gVisor is not a new backend. It is the container backend with
`HostConfig.Runtime: "runsc"` on a host where runsc is registered with the
container runtime. The template, the volumes, the socket directory, the
generation rules and the adapter stay as they are. The field and its
closed set (`runc`, `crun`, `runsc`) are in the working tree:

- `rust/crates/sandbox-launcher/src/config.rs:45-70, 155-160`;
- `template.rs:108-110`.

Both are **(uncommitted, S-1)**.

**Required runsc registration.** The deployment registers a runtime named
`runsc`. gVisor's own instructions use `runsc install`, which writes the
entry into Docker's `daemon.json`, followed by a restart of the daemon
(<https://gvisor.dev/docs/user_guide/quick_start/docker/>). The runtime
arguments it registers must include:

- **`--host-uds=open`.** `flags.go` describes `host-uds` as controlling
  access to host Unix-domain sockets, with values
  `none|open|create|all`, and a default of `none`
  (<https://github.com/google/gvisor/blob/master/runsc/config/flags.go>).
  The supervisor dials `/run/agentkit/control.sock`, and its shim uses
  `/run/agentkit/egress.sock`, both through the read-only bind mount
  (ADR 0039 "Topology"). With `none`, the expected result is that neither
  connects, so the machine never handshakes. `open` lets the sandbox
  connect to existing sockets only. That bind mount is the only one, so
  the sockets in reach are exactly the machine's two. This is
  **unverified** until the compatibility run.
- **`--oci-seccomp`, passed explicitly.** The pinned profile's comment
  says gVisor enforces it only with this flag
  (`sandbox-launcher/src/seccomp.rs:36-38`, **(uncommitted, S-1)**). The
  `flags.go` summary gave its default as `true`. The two disagree, so the
  registration passes the flag either way, and the spike settles which is
  right. gVisor's own host-syscall filter applies whatever the flag says.
- **The platform is left at its default, systrap**, which needs no
  virtualization (`flags.go`; platforms page). On a host with KVM, the
  Linux microVM is the better answer (section 5), so the KVM platform is
  not planned.

**Network.** With `NetworkMode: none`, gVisor keeps only its own loopback
inside the Sentry, which does not use the host
(<https://gvisor.dev/docs/user_guide/networking/>). So R-1 holds and the
egress path is the container's. H-3 still has to be re-run, because the
shim's connection now crosses gVisor's file proxy to a host socket. That
is the gofer, or the Sentry itself where gVisor's directfs mode is on;
which mode current runsc uses by default is **unverified**.

**What the launcher checks, host-side.** Guest reports are untrusted (ADR
0039 "Backend adapter"), so these checks are on the host:

1. At start, with `oci_runtime` set to `runsc` (or `auto`, below): the
   Engine API `GET /info` lists a runtime named `runsc`. That `/info`
   lists registered runtimes at all is **unverified** here, and so is
   whether it exposes their arguments, so that `--host-uds=open` could be
   checked there. Where the arguments are not visible, the first
   handshake is the check: a machine that never connects is
   `runtime_failed`. That check catches `none`, but not a looser value.
   Where the arguments are visible, the launcher refuses `--host-uds`
   values `create` and `all`. Where they are not, C-23 is the only
   guard. G-1 settles both points.
2. At every `ensure`, between create and start: the created container's
   inspect shows `HostConfig.Runtime == "runsc"`. If it does not, the
   container is removed before it ever starts and the answer is
   `runtime_failed`. Nothing runs under the wrong runtime, and the
   runtime cannot silently fall back to runc. That inspect reports the field on
   Docker and on Podman's compatible API is **unverified** and is part
   of G-1.

**`oci_runtime: "auto"` (new value).** The launcher picks `runsc` when
check 1 passes, and otherwise sends no runtime field. Both choices use the
same named volumes, so switching does not strand storage. To prevent a
silent downgrade, the launcher records in its state directory that it
has run runsc. After that, an `auto` start without runsc **refuses to
start** with a message naming the runtime. The owner then either fixes
the host or sets `oci_runtime: "runc"` explicitly. An explicit `"runsc"`
without runsc also refuses to start.

**Spike G-1: compatibility run, the first task under D4.** These are all
**unverified** under runsc:

- the supervisor as PID 1 and its `kill(-1)` sweep
  (`rust/crates/sandboxd/src/reaper.rs:12-15`);
- volume copy-up of the image's empty `1000:1000` directories;
- the read-only socket bind with `--host-uds=open`;
- the read-only root and the `noexec` tmpfs mounts;
- `PidsLimit`, `Memory` and `MemorySwap` through runsc's cgroup handling;
- `prctl` non-dumpable;
- the pinned seccomp profile, delivered inline.

Acceptance is the M2 conformance and network suites, unchanged, plus
C-1 to C-12 on Docker with runsc (see "Acceptance"). Rootless Podman with
runsc is not qualified at first.

**What gets weaker or stronger.** Against runc, the workload's system
calls go to the Sentry, a user-space kernel, instead of the host kernel.
That is a smaller host attack surface for the escape threat. It is still
not a hypervisor (R-3). The Sentry and the gofer are now part of the
boundary that must hold.

### 4. Docker Sandboxes backend

#### 4.1 Verdict on current evidence

The owner's rule applies: **refuse the backend if a hard invariant cannot
hold.** On what Docker documents today, the probe refuses it. Building
the adapter (work package S-11) depends on the spikes in 4.8. The design
below is the one that would meet the hard items if the spikes come out
right. Each condition names the spike it depends on.

The items that fail or are unknown today:

- **H-2, stop proof.** Docker documents no teardown guarantee. The create
  page describes a stop as one that "stops the sandbox in place so it can
  be started again later" (the `--on-timeout stop` option,
  <https://docs.docker.com/reference/cli/sbx/create/>). What a stopped
  sandbox keeps, and what `sbx rm` removes, is not documented in the
  pages read (**unverified**). Version 0.55.2
  fixed a regression in which a daemon restart could remove existing
  sandboxes (<https://github.com/docker/sbx-releases/releases>). The port
  allows `Stopped` only on verified absence (`backend.rs:78-87`).
  Without it, every stop answers `Unproven` and fences the workspace, so
  the backend is unusable until spike SX-1 shows an authoritative absence
  check.
- **H-3, egress.** All outbound TCP goes through a host proxy that Docker
  owns, and DNS through the sandbox's own resolver
  (<https://docs.docker.com/ai/sandboxes/architecture/>). What the
  `deny-all` preset blocks is not spelled out
  (<https://docs.docker.com/ai/governance/local/network-rules/>). Third
  parties report earlier DNS and ICMP bypasses (CVE-2026-12039,
  CVE-2026-12539, **unverified** on Docker's own pages). H-3 therefore
  rests on spike SX-2.
- **H-4, host reach.** These are host endpoints reachable from the guest:
  - Docker's host-side network proxy. "All outbound TCP traffic passes
    through a proxy on your host", as a forward or a transparent proxy,
    and DNS uses "the sandbox's internal resolver"
    (<https://docs.docker.com/ai/sandboxes/security/isolation/>). This
    endpoint is reachable **by design**: it is how Docker denies. It
    parses guest-controlled bytes, so it is part of the trusted base even
    when it forwards nothing;
  - a documented, policy-controlled path to "a service running on the
    host", described on a page that the isolation page links to
    ("Accessing host services from a sandbox"; not read here);
  - SSH agent forwarding through an in-sandbox relay. The source below
    describes it as on by default and global. The create page does not
    mention it;
  - a host-side MCP gateway;
  - a guest-to-host Unix socket relay. It was the subject of
    CVE-2026-79994, fixed in 0.42.0.

  Source for the last three:
  <https://docs.docker.com/security/security-announcements/>. Whether
  each can be turned off for one sandbox, or shown unreachable, is spike
  SX-3. H-4 can therefore never hold in its plain form here: the guest
  always reaches Docker's proxy and resolver. **Under section 1 that is
  a refusal.** This ADR proposes a restated H-4 for this backend: the
  proxy and resolver are reachable but forward nothing (SX-2), and no
  other host endpoint is reachable (SX-3). The plain form then becomes
  recorded item R-8. Only the owner can accept that restatement, because
  it relaxes a hard item (see "Not decided"). Until the owner does, the
  probe refuses this backend whatever the spikes show.
- **H-5, no root.** Docker states that "the agent runs as a non-root user
  with sudo privileges inside the VM" and that "the hypervisor boundary is
  the isolation control, not in-VM privilege separation". Each VM also
  runs its own Docker Engine, and the agent "runs inside the VM, alongside
  that engine"
  (<https://docs.docker.com/ai/sandboxes/security/isolation/>). The
  create page calls `--template` a "container image"
  (<https://docs.docker.com/reference/cli/sbx/create/>), so whether a
  custom template's process runs as a container inside the VM, and with
  what privileges, is not stated (**unverified**). Our image
  has no sudo and no setuid files (`sandbox-image/Dockerfile:106-116`).
  Whether uid 1000 can reach the private engine's socket or anything else
  Docker injects is spike SX-4.
- **H-7, pinned image.** Whether `--template` takes and verifies
  `image@sha256:…` is unknown (spike SX-5).

#### 4.2 Detection: not "Docker is installed"

Detection does not look for Docker. `sbx` is a separate, proprietary
binary that needs neither Docker Desktop nor Docker Engine. On Linux it
is the `docker-sbx` package
(<https://docs.docker.com/ai/sandboxes/install/>). Detection passes only
when every step below does. Each step that fails names itself in the
probe's report.

1. **The binary.** `sbx` is at the configured absolute path. There is no
   `PATH` lookup.
2. **The version.** The installed version is at least **0.56.0** and at
   most the highest version on which the whole Docker Sandboxes
   acceptance set (see "Acceptance") last passed. The exact
   command that prints it (`sbx version` is assumed) is **unverified**
   and part of SX-6.
   - CVE-2026-136998, which let a modified kit send a stored credential to
     another host, is fixed in 0.55.0
     (<https://docs.docker.com/security/security-announcements/>).
   - The daemon-restart regression that removed sandboxes is fixed in
     0.55.2.
   - 0.56.0 answers an unbound credential placeholder with 403
     (<https://github.com/docker/sbx-releases/releases>).

   A version outside the qualified range is **refused**. The hard items
   are proven per version, and the releases are pre-1.0 and have broken
   behaviour before. Widening the range means rerunning that acceptance
   set on the new version and recording the result.
3. **The host.** Docker supports macOS, Windows and Linux hosts. The probe
   accepts only the hosts the spikes run on and the platform list covers:
   - macOS 14 or later on Apple silicon;
   - Ubuntu 24.04 or later on amd64 or arm64, with `/dev/kvm` openable
     and the user in the `kvm` group. Docker's install page excludes Ubuntu
     derivatives, but the release assets also carry a Rocky Linux 8 rpm
     (<https://github.com/docker/sbx-releases>). Until Docker says which
     source is right, the probe accepts Ubuntu only.

   Windows hosts are refused: Windows is outside the three-month platform
   list, and no spike runs there.
4. **Not root.** `sbx` must not run as root. `sbx diagnose` warns about
   it, and a sandbox with a workspace cannot start as root
   (<https://github.com/docker/sbx-releases/releases>, v0.56.0).
5. **Signed in.** `sbx login` (Docker OAuth) or a personal access token is
   required (<https://docs.docker.com/ai/sandboxes/faq/>). How to read the
   sign-in state without side effects is part of spike SX-6.
6. **The global settings the hard items depend on** (section 4.4).
7. **Every call** passes `--no-input`, so a prompt fails instead of
   waiting, and parses `--json` output only
   (<https://docs.docker.com/reference/cli/sbx/>). Every call also:
   - spawns `sbx` with a cleared environment and a fixed set of
     variables (`HOME` of the launcher's user, a fixed system `PATH`),
     so nothing the server inherited reaches it;
   - reads at most a fixed number of bytes of output and fails the call
     beyond it;
   - parses strictly. A field the check depends on that is absent, or
     has an unexpected type, fails the check. It never reads as "empty".
     A pre-1.0 schema change must refuse, not pass vacuously (for
     example a renamed `mounts` field read as "no mounts").

**Re-checked, not checked once.** Steps 2, 5 and 6 run at launcher start
and again at every `ensure`, before the control exec starts. Owner
actions can change the global state between two starts (section 4.4).
A change found at `ensure` refuses that `ensure`. A change during a
running generation is not seen until the next `ensure`. That window is
recorded, and on servers the dedicated OS user (4.4) closes it, because
nobody else writes that user's settings.

The supported interface is the CLI. The local daemon's API is
undocumented. The release notes mention its HTTP answers, but nothing
says third parties may use it
(<https://github.com/docker/sbx-releases/releases>). The adapter uses the
CLI only. The REST API and SDK are cloud-only and paid
(<https://docs.docker.com/ai/sandboxes-api/>), so they are out of scope.

#### 4.3 Shape: a launcher, like `VmLauncher`

The new crate `agentkit-sandbox-sbx` (layer 4) provides `SbxLauncher`. It
is a service that answers the existing launcher protocol
(`agentkit-sandbox-proto::launcher`) on a unix socket, exactly as
`VmLauncher` does (ADR 0040 §1). `ContainerBackend` is reused unchanged,
except for its descriptor (section 5.4). This means the guest channel,
egress proxy, generation rules, handshake and token checks are the
server's code. `SbxLauncher` holds one **helper** per running machine:
an in-process task that owns the machine's `sbx exec` children.

**Image.** The default image already has what Docker requires of a
workload image:

- `/bin/sh` and `/bin/bash`;
- a non-root `agent` user with uid 1000 and home `/home/agent`
  (<https://docs.docker.com/ai/sandboxes/customize/author/base-images/>).

Ours writes `agent:x:1000:1000:agent:/home/agent:/bin/bash` and runs as
`USER 1000:1000` (`sandbox-image/Dockerfile:109, 132`). Its entrypoint,
however, is `agentkit-sandboxd` (`Dockerfile:136`), which exits without
its configuration. Docker's headless start runs the image's Entrypoint
and Cmd (<https://docs.docker.com/ai/sandboxes/usage/>).

So a derived image, `agentkit-sandbox-sbx`, changes only the entrypoint,
to `agentkit-sandboxd hold`. In this new mode the process waits and does
nothing else. The derived image is built reproducibly from the pinned
base. Its own digest goes in the image lock, and it follows ADR 0041's
image rules as a second image. It is loaded with `sbx template load <tar>`
(no registry) and used with `--pull never`. Whether the runtime keeps
and verifies its digest is spike SX-5.

**Create.** The sandbox is created with:

- no workspace PATH, so it is mountless (supported since 0.42.0);
- `--skills off`;
- `--cpus` and `-m` from the tier;
- `--name aks-<machine_dir_name>`, so the name is derived and never
  taken from a caller (ADR 0039 "Topology"). `--name` takes "2–63 ASCII
  letters, numbers, hyphens or periods". `machine_dir_name` is `m` plus
  23 hex digits of a SHA-256 over the workspace id and the generation
  (`rust/crates/sandbox-proto/src/validate.rs:56-64`), so the name has 28
  characters whatever the id. A name like `aks-<ws>-g<gen>` would not
  fit, because a workspace id may have 64 bytes
  (`rust/crates/sandbox-launcher/src/naming.rs:22-24`).
- the TTL option (`--on-timeout`) is set so that Docker never stops the
  sandbox on its own, if the CLI allows that (SX-6). A stop that Docker
  starts anyway ends the execs, and the helper treats it as the end of
  the machine.

Source: <https://docs.docker.com/reference/cli/sbx/create/>. Whether
`create` needs an agent argument for a custom template, as the default
name `<agent>-<workdir>` suggests, is **unverified** (SX-6).

**Names map back only through records.** The name is a hash, so a listed
`aks-` sandbox cannot be read back as a workspace and generation. The
launcher writes `(ws, generation) -> name` to its state directory
**before** it runs `sbx create`. Every sandbox the launcher made is
therefore attributable. `stop(G)`, recovery and inventory work from those
records, computing each name with `machine_dir_name`. An `aks-` sandbox
that maps to no record is either not ours or ours with lost records,
for example after the state directory was lost. In the second case it
may still mount a workspace's volumes, which would give two writers. So
the launcher never touches it, reports it as an orphan (ADR 0041 §4), and
**refuses to serve** while one exists, until the owner removes it.
Whether inspect shows a sandbox's mounted volumes, so the refusal could
be narrowed to the affected workspace, is part of SX-6.

Volumes get fixed-length names the same way (`aks-ws-<hash>`, `aks-home-<hash>`), because the
volume name limit is unknown (SX-6).

Docker's minimum memory is 512 MiB. The default tier has 2 GiB
(`rust/crates/workspaces/src/limits.rs:25-28`), but the container
launcher accepts tiers down to 64 MiB
(`rust/crates/sandbox-launcher/src/config.rs:336-340`). `SbxLauncher`
therefore refuses at startup a configured tier below 512 MiB. After create,
and before the control exec starts, `sbx inspect --json` must show all of
the following, or the launcher removes the sandbox and answers
`runtime_failed`:

- no mounts;
- no secrets;
- no published ports;
- the network policy expected in 4.4.

(<https://docs.docker.com/reference/cli/sbx/inspect/>.)

**Control channel (H-6).** The helper runs:

```
sbx exec -i -u 1000 --no-progress <name> /usr/local/bin/agentkit-sandboxd control-stdio
```

`control-stdio` is a new transport, selected by argv like `hold`, so the
exec needs no environment variable. The helper connects to the
machine's `control.sock` and splices the two streams. This is the
pattern of the macOS helper, which splices vsock 1024 to the same socket
(ADR 0040 §3).

- `exec` is foreground only. It returns the command's exit code, 125 when
  `sbx` fails, and 127 when the command is missing
  (<https://docs.docker.com/reference/cli/sbx/exec/>). The helper holds
  the child for the machine's lifetime.
- The generation, image digest and channel token travel as **the first
  line on stdin**, never in `exec`'s argv or `-e`. Host `ps` shows argv,
  so neither may carry the token. The supervisor makes itself
  non-dumpable first, as ADR 0039 "Handshake" requires, then reads that
  line, then speaks frames.
  That line still passes through Docker's CLI and daemon, which are in
  the trusted base (4.5). Whether either logs exec stdin is part of SX-7.
- `sbx exec` options are `-i` and `-u` only (both documented on the exec
  page above), plus `--no-progress` so no progress text enters stdout.
  Never `-t`: a TTY would rewrite bytes. Never `-e` or `--env-file`.
  Stdout carries frames only. Stderr is read on its own, bounded, and is
  never parsed as frames.
- One exec per generation, never re-run. If the exec ends, the helper
  stops the machine. This is ADR 0039's no-host-loss-survival rule.
- The `sbx exec` children must not outlive `SbxLauncher`. On Linux each
  is spawned with a parent-death signal, which goes in `agentkit-sys`
  like any new platform code. On macOS, the closed stdin pipe is all
  there is. Whether killing the `sbx` CLI, or closing its stdin, ends the
  command in the guest is part of SX-7.
- In this mode the supervisor is not PID 1, so it runs in its
  `Supervisor` process mode. That mode kills an operation's process group
  and every descendant found in `/proc`, as a child subreaper
  (`rust/crates/sandboxd/src/reaper.rs:16-21`). Docker's own processes in
  the guest are therefore not touched.
- **Weaker than the container here.** The supervisor runs as uid 1000,
  like the workload, and is not PID 1. Non-dumpable stops the workload
  from tracing it or reading its memory and file descriptors
  (`rust/crates/sandboxd/src/lib.rs:59-67`). It does not stop a signal:
  the workload can `SIGKILL` or `SIGSTOP` its own supervisor and the
  carrier below. A kill ends the channel, and the helper stops the
  machine. A stop leaves the channel open but silent. This ADR adds no
  detection for that case. The workload keeps running until the host
  stops the machine, but it has lost its channel's service, and, if it
  stopped the carrier, its egress too. Either way the harm stays inside
  the workload's own machine. This is the same class as the VM's shared
  PID namespace (ADR 0040 §4) and is recorded, not fixed here.

**Egress (H-3) without Docker's network.** A second exec,
`agentkit-sandboxd egress-carrier`, listens on `127.0.0.1:3128` inside
the guest, the shim's address. It carries each accepted connection as
one stream over its stdio, using a new multiplex message set in
`agentkit-sandbox-proto`: open, data, half-close and close, with bounded
frames.

The helper turns each stream into a new connection to the machine's
`egress.sock`. The socket a connection arrives on remains the workspace's
identity (ADR 0039 "Egress proxy"). The limits copy the vsock bridge:

- at most 64 streams at once;
- 10 minutes idle closes a stream;
- a half close is passed on.

(ADR 0040 §3.)

The carrier's stdout is guest-controlled input to a new host-side
decoder, so:

- **The helper enforces every limit itself**: stream count, frame size,
  stream ids it has not seen opened, and idle time. It never relies on
  the carrier's own bookkeeping.
- **A malformed or over-limit frame ends the carrier, and the helper
  stops the machine.** The carrier is part of the generation like the
  control exec, and its end also stops the machine.
- **The carrier is hardened like the supervisor.** It runs with
  `-u 1000`, and makes itself non-dumpable before it binds. `ensure`
  starts it after the control exec and does not answer until it is
  serving, so it is in place before the first dispatch. The helper only
  splices the control stream; the adapter does the handshake (ADR 0039
  "Handshake").
- **The workload's proxy settings come from the image's environment
  file.** The supervisor starts commands with a cleared environment
  (`rust/crates/sandboxd/src/exec.rs:177`). Whether Docker also writes
  proxy variables or a CA certificate into the guest, and whether
  either reaches our commands, is part of SX-4.

With this design our egress never depends on Docker's
network path. Docker's policy stays at `deny-all`, with **no** allow rule
at all. A program that ignores the proxy settings gets no connection, as
on the container (spec R-11). Like the container, which has no network
device, such an attempt leaves no denial in `drain_denials`. Denials at
Docker's own proxy are not visible to us. NET-5 covers only the
connections that reach our egress, which is unchanged from today.

**Storage and generations (H-2).** This design depends on spike SX-1:

- The workspace's two trees live in two `sbx volume`s,
  `aks-ws-<hash>` and `aks-home-<hash>`, mounted at `/workspace` and
  `/home/agent`. That `sbx volume` exists, and what it does, is
  **unverified**: none of the pages read here documents it.
- There is one sandbox per generation, never restarted. `created_through`
  and `stopped_through` per workspace are persisted under an exclusive
  lock, with the container launcher's rules (ADR 0039 "Launcher").
- `stop(G)` runs `sbx stop`, then `sbx rm`, for every `aks-` sandbox of
  the workspace at or below G. It answers `stopped` only when all of these
  hold:
  - both exec children are reaped;
  - `sbx ls --json` lists none of those sandboxes;
  - a host-side check that does not rest on Docker's records finds no
    VMM process of those sandboxes. Absence from `ls --json` alone is
    "no record" in Docker's daemon, which is exactly what the 0.55.2
    regression broke, so it is not a proof (`backend.rs:78-87`). Whether
    a VMM process can be tied to a sandbox name on the host, on Linux
    and on macOS, is part of SX-1. Without such a check every stop is
    `Unproven`.

  Anything less is `Unproven`.
- `reset_home` and `destroy` recreate or remove the volumes, and are
  refused while a sandbox of the workspace exists.

If SX-1 shows that volumes cannot outlive `sbx rm`, or cannot be mounted
without a host path, the design changes. Storage would then sit in one
sandbox per workspace, restarted per generation, with absence proven by
state alone. That is a weaker proof. It needs an amendment and its own
owner review, and is not decided here.

**Limits (H-8).**

- CPU and memory come from `--cpus` and `-m`.
- No per-sandbox PID or disk limit is documented
  (<https://docs.docker.com/reference/cli/sbx/create/>). The supervisor
  lowers `RLIMIT_NPROC` to the tier's pids for its workload before the
  first command. An unprivileged process may lower its own limit. The
  count is per uid, so any Docker process running as uid 1000 counts
  against it (spike SX-4).
- Disk is the service's soft check (`enforces_disk_quota: false`). Usage
  comes from the guest's `usage`, and from the volume size where SX-1
  finds one.

**Lifetime and recovery (H-9).** The `hold` entrypoint keeps a sandbox
alive whether or not `SbxLauncher` is. If the launcher dies, the execs
end, and with them the supervisor and every workload process it started.
The sandbox itself stays up with only `hold` and Docker's own processes.
So H-9 cannot rest on the helper alone. Two rules close the gap:

- **Recovery at start**, as `VmLauncher` and the container launcher do
  (ADR 0040 §1, ADR 0039 "Launcher"). Before it serves, `SbxLauncher`
  lists every `aks-` sandbox its records attribute, and runs `stop` and
  `rm` on each, proving
  absence as in a normal stop. It then records those generations as
  stopped. If a leftover's absence cannot be proven, the launcher does
  not start (fail closed).
- **No workload starts without the channel.** `hold` starts nothing. A
  workload process starts only as a descendant of the control
  supervisor, which ends them all when its channel ends, as long as the
  supervisor runs. A workload that stopped its supervisor first (see
  "Weaker than the container here") can outlive a launcher crash. It
  then has no channel and no egress, because the carrier's stdio closed
  with the launcher. It runs until the recovery rule above removes the
  sandbox.

This is weaker than H-9 as worded: the sandbox, and in the case above a
workload, can outlive the host process that holds it. It lasts until the
launcher's next start. **Under section 1 that is a refusal**, like the
restated H-4 in 4.1. The weakened H-9 (the plain form becomes recorded
item R-9) needs the owner's acceptance. One step would close most of the
gap: `hold` exits when the generation's supervisor ends, if SX-7 shows
that the sandbox stops when its entrypoint exits. Until SX-7 settles
that, H-9 rests on the two rules above. If the owner accepts that, the
descriptor (R-9) and the owner-facing text record the gap.

**Inventory.** `sbx ls --json`, keeping names with the `aks-` prefix, plus
`sbx volume` names with the same prefix, each mapped to a workspace
through the launcher's records. An unattributable name is an orphan
(ADR 0041 §4).

#### 4.4 Host-global state: what the adapter never changes

Docker keeps the policy preset, proxy settings, secrets and other
settings per user and for all of that user's sandboxes. `sbx policy init`
works only before a preset is set
(<https://docs.docker.com/ai/governance/local/network-rules/>).

The adapter **never** runs any of these:

- `sbx policy init`;
- `sbx settings set …`;
- `sbx secret …`;
- `sbx login` or `sbx logout`;
- `prune` or `reset`.

It changes only sandboxes and volumes whose names start with `aks-`. It
reads global state through `--json` and refuses with a message that names
the setting when a hard item depends on it:

- **Policy.** H-3 needs every `aks-` sandbox to allow nothing. Rules can
  be scoped to one sandbox with `--sandbox <name>`. Whether a per-sandbox
  deny can override a global `balanced` or `allow-all` preset is spike
  SX-2. If it cannot, `deny-all` is required globally.
- **SSH agent forwarding.** H-4 needs it off for `aks-` sandboxes. If it
  can only be turned off globally (`ssh.agentForwardingEnabled`, spike
  SX-3), it must be off.
- **Secrets and the credential proxy.** No secret may be bound to an
  `aks-` sandbox. The inspect page lists secrets per sandbox; whether a
  global secret also applies to every sandbox, and shows there, is
  **unverified** (SX-3).

**Recommended setup: a dedicated OS user.** Global state is per user, so
the server runs `SbxLauncher` as its own OS user. That user has its own
`sbx` sign-in (a personal access token), `deny-all`, forwarding off and
no secrets. This mirrors how the container launcher, not the server,
holds the runtime socket (ADR 0039 "Permissions"). R-7 then holds. On a
desktop, `SbxLauncher` shares the owner's own `sbx` state: R-7 fails, and
the checks above refuse whenever the owner's own setup conflicts.

#### 4.5 How Docker Sandboxes would meet the checklist

| Item | How | Depends on |
|---|---|---|
| H-1 | The conformance suite against `ContainerBackend` over `SbxLauncher` | — |
| H-2 | One sandbox per generation, `stop` then `rm`, absence from `ls --json` **and** a host-side VMM process check, reaped execs | SX-1 |
| H-3 | Egress only over the carrier exec to our `egress.sock`; Docker policy denies everything else | SX-2 |
| H-4 (restated, 4.1) | Mountless, `--skills off`, no secrets; forwarding, MCP gateway, host-services path and relays off or unreachable; Docker's proxy and resolver reachable but forwarding nothing; C-2 and C-6 rerun inside the guest | SX-2, SX-3 |
| H-5 | Image without sudo or setuid; no reachable engine socket or root helper | SX-4 |
| H-6 | One stdin-token exec per generation; non-dumpable supervisor; frames only on stdout | SX-6, SX-7 |
| H-7 | Derived image loaded by tar; the digest of the **running** sandbox's image verified host-side through the runtime. A record of the tar the launcher loaded is not enough: the template name is per-user state that another `template load` can replace | SX-5 |
| H-8 | `--cpus`, `-m`, `RLIMIT_NPROC`; soft disk check | SX-4 |
| H-9 (weakened, 4.3) | The helper owns both execs, and their end stops the sandbox. Startup recovery removes leftover attributable `aks-` sandboxes. `hold` starts no workload. C-12 | SX-1, SX-7 |
| Not met | R-1 (the guest has a NIC), R-2 (Docker's kernel and init), R-4 (proprietary CLI and daemon carry our control stream), R-5, R-7 on desktops, R-8 and R-9 (only if the owner accepts the restated H-4 and H-9) | owner |

**Trusted computing base.** Docker's CLI, its daemon (also named
`sandboxd`, not ours), its VMM, its guest kernel and the in-guest
container runtime all sit inside the boundary that has to hold. Docker's
2026 advisories hit exactly the surfaces this backend relies on:

- a virtio-fs symlink escape on macOS (CVE-2026-77179);
- the socket relay (CVE-2026-79994);
- credential binding reuse (CVE-2026-136998).

Source: <https://docs.docker.com/security/security-announcements/>.
Third parties also report DNS and ICMP bypasses that Docker's pages
read here do not list (**unverified**).

#### 4.6 Opt-in, never automatic

The probe never chooses Docker Sandboxes on its own. Using it needs all
of the following:

- an owner action: a launcher configuration flag on a server, or a
  Settings toggle on the desktop;
- a Docker account;
- acceptance of a proprietary, pre-1.0 component in the trusted base.

The toggle's text names all three.

**This is a second departure that the owner needs to confirm.** The
request was support for Docker's microVMs "when Docker is installed".
The third-round answer asks only that the probe refuse the backend when
a hard invariant cannot hold. It does not ask for an opt-in. The opt-in
is proposed for three reasons: H-4 and H-9 hold here only in the
weakened form above, the backend adds a proprietary component to the
trusted base, and it needs a Docker account. If the owner prefers
automatic use, the probe would still refuse on any failed check, and the
desktop's first pick (5.2) would place Docker Sandboxes by the order in
5.3.

#### 4.7 What this backend is not

It is not an implementation of ADR 0040's microVM contract. It has no
vsock, no owned init and no command line, and the guest has a network
device. It is also **not** a way to run the Claude Code CLI inside the
guest. D1 and the third-round answer keep the CLI on the host, with every
tool running in the machine and the subscription login never entering
the guest (ADR 0050). Docker's `claude-code` template, which runs
`claude --dangerously-skip-permissions` with credentials proxied into the
sandbox (<https://docs.docker.com/ai/sandboxes/agents/claude-code/>), is
therefore not used.

#### 4.8 Spikes (gate S-11)

Each spike is run on Ubuntu 24.04 with KVM and on macOS, with `sbx` at
least 0.56.0. Each produces an evidence note. All of SX-1 to SX-7 must
come out in favour before any adapter code lands. H-6 and H-9 rest on
SX-7, and the CLI assumptions on SX-6, so a gate on SX-1 to SX-5 alone
would let code land on untested ground.

| # | Question | Accept if |
|---|---|---|
| SX-1 | Does `sbx volume` exist? Can a volume be created, mounted at a guest path with no host path, survive `sbx rm`, and report its size? Is `rm` plus absence from `ls --json` authoritative, including after a daemon crash or restart? Can a VMM process on the host be tied to one sandbox name, on Linux and on macOS? | Volumes work as described. After `rm`, a host-side check that does not use Docker's records finds no VMM process of that sandbox |
| SX-2 | What `deny-all` blocks: TCP by address, UDP, ICMP, DNS through Docker's resolver, the forward and the transparent proxy paths, the "accessing host services" path, the MCP gateway, and other sandboxes. Does a per-sandbox deny override a global preset? | The C-3 and C-4 instruments reach nothing, DNS resolves no outside name, and no host service is reachable |
| SX-3 | Can SSH agent forwarding, the MCP gateway, the host-services path and the Unix socket relay be turned off per sandbox, or shown unreachable? | From uid 1000, no host endpoint is reachable other than Docker's proxy and resolver, which forward nothing (SX-2) |
| SX-4 | What runs in the guest next to the workload: the user of each process (any other uid-1000 process counts against `RLIMIT_NPROC` and can signal ours), the engine socket's owner and mode, setuid files, capabilities. Does a custom template run as a container in the VM, and is that container privileged? Does Docker write proxy variables or a CA certificate into the guest? | uid 1000 cannot gain root (C-7 passes), and nothing Docker injects changes where our commands send traffic |
| SX-5 | Does `--template` accept `image@sha256:…`, and does `template load` keep the digest? Can the digest of a running sandbox's image be read host-side? | The running sandbox's image is verifiable host-side |
| SX-6 | The CLI details this design assumes: reading the sign-in state without side effects; the command that prints the version; whether `create` needs an agent argument for a custom template; whether the TTL can be turned off; the volume name limits; whether inspect shows a sandbox's mounted volumes; behaviour under `--no-input` when the token has expired | All available non-interactively, each failure clear |
| SX-7 | Is `exec -i` stdio binary-safe with `--no-progress` and no TTY? What are its throughput and backpressure? What happens to an exec when the daemon restarts, or when the `sbx` CLI process is killed or its stdin closes? Does Docker log exec stdin? Does the sandbox stop when its entrypoint exits? | The frames survive. A daemon restart or a killed CLI ends the guest command instead of leaving it half-open. Stdin is not logged |

### 5. Backend probe and selection

#### 5.1 Who probes

The process that holds the privilege probes:

- the container launcher alone holds the runtime socket (ADR 0039);
- `SbxLauncher` alone holds the `sbx` sign-in;
- the desktop holds `VmLauncher` in-process.

The launcher protocol gains a bare request, `describe`, answered by:

```
Reply::Described {
    boundary,          // closed enum, section 5.4
    runtime,           // "runc" | "crun" | "runsc" | "vz" | "sbx" | "cloud-hypervisor"
    runtime_version,   // bounded string, e.g. the sbx or runsc version
    image_digest,      // the image this launcher starts for new workspaces
    unmet,             // recorded items not met (R-1..R-9), closed enum list
}
```

The value is computed by host-side checks (sections 3 and 4.2), never
from what a guest reports. The server validates the reply before it
uses it:

- the enums are closed, and an unknown value reads as `SharedKernel`;
- the strings are bounded;
- `image_digest` must be one the server is configured to accept: its
  `--sandbox-image-digest`, a retained digest (ADR 0041 §3), or, for
  `SbxLauncher`, the derived image's lock entry for that pin. Anything
  else keeps the capability off and names both digests.

A launcher that predates `describe` answers `invalid_request`, because
the container launcher answers any body it cannot parse as a request
that way (`rust/crates/sandbox-launcher/src/server.rs:121-133`). The adapter then assumes `shared-kernel` with
"boundary unverified", so the descriptor never overstates the boundary.

#### 5.2 Automatic choice only within one storage family

**This departs from P.2 as the plan words it.** The plan says the server
"composes the strongest backend available" (microVM, then gVisor, then
container). This ADR makes the choice automatic only where it cannot
strand storage, and explicit elsewhere, with the probe reporting what
it found. **The owner needs to confirm this departure.**

Storage belongs to a backend family:

- Docker named volumes for runc and runsc;
- disk images for the macOS VM and the future Linux microVM;
- `sbx` volumes for Docker Sandboxes.

Launcher generation records are kept per launcher (ADR 0039, ADR 0040 §1).
A probe that changed family between two starts would therefore make
every existing workspace look empty. Its files would sit in the old
family, reported as orphans at best (ADR 0041 §4).

So:

- **Within a family, the choice is automatic.** The container launcher's
  `oci_runtime: "auto"` picks runsc over runc. It never downgrades
  silently (section 3).
- **Across families, the choice is explicit.** On a server, the operator
  picks which launcher to run. `--sandbox-launcher` stays one socket and
  the three flags stay as they are. On the desktop, the owner picks in
  Settings.
- **The first pick on a fresh install strands nothing.** With no family
  recorded and no workspace yet, an automatic pick by the order in 5.3
  would be safe. The desktop takes its first pick this way. Docker
  Sandboxes stays excluded unless opted in, so on macOS today that means
  the VM. A server has only the one launcher it was given, so there is
  nothing to choose.
- **The family in use is recorded.** The server and the desktop record
  it in their data directory at first use. When `describe` reports a
  different family at a later start, the sandbox capability stays off.
  The banner, or Settings, then names both families and the number of
  workspaces with storage in the old one. The owner confirms once, on
  the server with `--sandbox-accept-backend-change` and on the desktop
  in Settings. Nothing is moved or deleted. Migrating storage between
  families is not decided.
- **A stronger boundary that is unused is reported.** The probe tells the
  operator when one exists on the host and is not in use, for example
  `/dev/kvm` present while a container launcher runs. That is P.2's real
  aim: a host that silently runs the weakest boundary becomes visible.
  The server can see `/dev/kvm` itself. Runtimes behind the launcher come
  from `describe`.

#### 5.3 Order

Backends that fail a hard item are outside the order. Among the rest,
the order is:

1. **Own microVM**: macOS VM today, the Linux microVM later.
   - Meets every hard item.
   - Misses only R-6.
   - Every component is ours, or a platform hypervisor we pin.
2. **Docker Sandboxes, only with the owner's opt-in.**
   - It has a hypervisor boundary (R-3).
   - It misses R-1, R-2, R-4, R-5, R-8 and R-9, and R-7 on desktops.
   - It is in the order at all only if the owner accepts the restated
     H-4 and H-9 (4.1, 4.3).
3. **gVisor.**
   - It meets R-1 and R-4.
   - Its boundary is a user-space kernel, not a hypervisor.
4. **Container (runc or crun).**
   - It meets R-1 and R-4.
   - It shares the host kernel.

**Why Docker Sandboxes ranks above gVisor.** Under the chosen threat
model, a hijacked agent, a backend that passes every hard item leaves one
main risk: escape through the kernel the workload talks to. A hypervisor
with a kernel per sandbox exposes less of the host to that escape than
gVisor's Sentry and gofer, which still make filtered host system calls.

**The other view, and why it does not win.** gVisor is open source. Our
launcher sets every field, and our code carries every byte. Docker
Sandboxes puts a closed, fast-changing vendor stack into the control
path, and that stack's recent CVEs hit the very surfaces we would rely
on. A reviewer who weighs control-plane assurance over kernel attack
surface would put gVisor first.

The decision keeps the hypervisor first, but only behind opt-in (4.6).
An owner who prefers the other view leaves the toggle off. On Linux, both
are only interim: wherever Docker Sandboxes can run, KVM exists, and the
Linux microVM (AGENTKIT-211) then outranks both.

**The floor.** A new OneMind server flag sets a minimum:
`--sandbox-min-boundary shared-kernel|user-space-kernel|vendor-microvm|microvm`.
The default is `shared-kernel`, which is today's behaviour. If `describe`
reports a weaker boundary, the sandbox capability stays off and the
banner says why. The sandbox is never composed with a weaker boundary
than the one asked for.

#### 5.4 Descriptor and visibility

`BackendDescriptor` (`rust/crates/workspaces/src/machine.rs:12-25`) gains
two fields:

- `boundary: SandboxBoundary`, a closed enum with the values
  `SharedKernel`, `UserSpaceKernel`, `VendorMicroVm` and `MicroVm`;
- `unmet: Vec<RecordedItem>`, a closed enum of R-1 to R-9.

`kind` stays as the family name: `container`, `microvm` or the new
`docker-sandboxes`. The container adapter fills both fields from
`describe`. Its fixed `container`/`microvm` choice
(`sandbox-container/src/port.rs:25-36`) remains the fallback for a
launcher without `describe`. `WorkspaceService` gains a read accessor for
the descriptor.

At `40dac07` the descriptor is not on any AgentKit wire. If it is exposed
through `agentkit-http` or the contracts later, the three-edit rule
applies.

OneMind shows the boundary in three places:

- the server banner line `sandbox   launcher <path>, boundary <class>
  (<runtime> <version>)`, plus any "stronger boundary available" line;
- Settings → Storage → Sandboxes (OneMind ADR-0018 §7);
- the sandbox panel.

The owner-facing text, as a requirement (OneMind's ADR sets the wording):

- **MicroVm:** "Each sandbox is its own virtual machine."
- **VendorMicroVm:** "Each sandbox is a virtual machine managed by Docker
  Sandboxes. Docker's software enforces part of the isolation and network
  rules; AgentKit still decides every connection that leaves." The
  text also names R-8 and R-9 in plain words: the sandbox can reach
  Docker's network service on this computer, and it can keep running
  for a while after OneMind stops.
- **UserSpaceKernel:** "Sandboxes run under gVisor, which intercepts
  system calls in user space. Weaker than a virtual machine."
- **SharedKernel:** "Sandboxes are containers that share this computer's
  kernel. Weakest of the supported boundaries."

### 6. Proxmox deployment shapes

Proxmox needs no isolation code of its own. Each shape maps onto a
backend above.

| OneMind runs in | Backend | Builder tier (ADR 0051) | Host setup |
|---|---|---|---|
| **PVE VM with nested virtualization** (recommended once AGENTKIT-211 exists) | Linux microVM. Until it exists: gVisor, or Docker Sandboxes on Ubuntu 24.04 with opt-in | Only with the Linux microVM | On the PVE host, Intel: `options kvm-intel nested=Y`; AMD: `options kvm-amd nested=1`; then reload the module. Guest CPU type `host` (`qm set <vmid> --cpu host`); `vmx` or `svm` must show in the guest's `/proc/cpuinfo` (<https://pve.proxmox.com/wiki/Nested_Virtualization>) |
| **PVE VM without nested virtualization** | gVisor (systrap needs no virtualization), else container | No | Docker with runsc registered (section 3) |
| **PVE LXC container** | **Not supported** | No | — |

Notes:

- **Nested virtualization blocks live migration.** Proxmox states that
  VMs with the nesting flag active cannot be live-migrated (Proxmox wiki,
  above). The deploy page must say so.
- **Production use is not yet backed by evidence.** The same wiki page
  presents nesting as poor without hardware extensions and recommends it
  for testing only. Start time and I/O must be measured (P.1) before the
  nested shape is recommended for production.
- **Why LXC is not supported.** The gap analysis states that nested
  containers in LXC need `nesting=1` and extra privileges, which weaken
  the host boundary. That was not checked against Proxmox's documentation
  here (**unverified**). Milestone 0
  measured LXC as lacking Landlock and tun and failing a runc sysctl
  (ADR 0038 line 572, row A-13). That measurement was for OpenShell, not
  our stack, so the row is a reason not to start there, not a
  measurement of ours.
- **Docker Sandboxes in a PVE VM needs nested virtualization too.** A
  local sandbox inside a VM needs it
  (<https://docs.docker.com/ai/sandboxes/install/>). On a host where it
  works, the Linux microVM will be the better choice.
- **A Proxmox API launcher (P.3) stays an option, not planned.** It would
  create one PVE VM per machine, with a PVE API token far more powerful
  than a runtime socket, and would boot in seconds. It is worth an ADR
  only if nested virtualization proves unavailable or too slow.

P.1 adds a Proxmox page to OneMind `deploy/README.md`, next to "Supported
hosts", with the settings above.

### 7. Crate, wire and gate changes

- **New crate `agentkit-sandbox-sbx`** (layer 4).
  - It needs a `LAYERS` entry, workspace package fields, lints and a
    public-API baseline.
  - Only the consumer composes it, as with `sandbox-microvm`, whose
    `LAYERS` entry is at `rust/scripts/check-arch.mjs:46`.
  - It spawns `sbx` with `std::process::Command`, with a cleared
    environment. Any new `unsafe` goes in `agentkit-sys`, which gains
    the Linux parent-death signal for the `sbx exec` children (4.3).
  - It is built only after spikes SX-1 to SX-7 pass.
- **`agentkit-sandbox-proto`** gains:
  - `Request::Describe` and `Reply::Described`;
  - the egress multiplex message set;
  - `PROTOCOL_VERSION` handling as for earlier additions.
- **`agentkit-sandboxd`** gains three modes: the stdio control transport,
  `hold` and `egress-carrier`.
- **`agentkit-sandbox-launcher`** gains:
  - `oci_runtime: "auto"`;
  - the `/info` check and the per-container `HostConfig.Runtime` check;
  - `describe`.
- **`agentkit-workspaces`** gains the descriptor fields and the accessor.
- **`agentkit-sandbox-container`** fills the descriptor from `describe`.
- **The image build** gains the derived `agentkit-sandbox-sbx` image and
  its lock entry.
- **OneMind** gains:
  - `--sandbox-min-boundary` and `--sandbox-accept-backend-change`;
  - the banner line;
  - the recorded family;
  - the Settings text and the desktop opt-in;
  - OneMind's own route and `bun run gen` for the boundary field.

## Alternatives considered

- **Docker Sandboxes as the agent's whole environment**, using Docker's
  Claude Code template. Rejected by D1 and the third-round answer: the
  CLI stays on the host, and its login never enters the guest.
- **Egress through Docker's network.** This would add an allow rule from
  `deny-all` to our egress on host loopback or `host.docker.internal`.
  Rejected for three reasons:
  - our egress has no TCP listener by design (ADR 0039 "Egress proxy");
  - Docker's upstream proxy forwards only HTTP and HTTPS and is
    experimental
    (<https://docs.docker.com/ai/sandboxes/configuration/upstream-proxy/>);
  - Docker's proxy would sit in front of ours, so ours would no longer be
    the only decision point.
- **Using `sbx`'s undocumented daemon API.** Rejected. It is unsupported,
  and a pre-1.0 product breaks undocumented interfaces first.
- **Automatic choice across families.** Rejected because it strands
  storage (5.2).
- **Ranking gVisor above Docker Sandboxes.** A defensible reading, set out
  in 5.3. It is reachable by leaving the opt-in off.

## Consequences

- Cloud Linux hosts without KVM get a user-space-kernel boundary with no
  change to the adapter or the service, once G-1 passes.
- The owner sees which boundary is in force, on the server and on the
  desktop. A weaker boundary than asked for turns the sandbox off instead
  of running silently.
- Docker Sandboxes support costs more than a backend of our own:
  - a second image;
  - three new supervisor modes;
  - a stream multiplexer;
  - a dedicated OS user on servers;
  - a qualified version range that has to follow a weekly, pre-1.0
    release train.

  Until SX-1 to SX-7 pass, the work is spikes only.
- Linux and Windows desktops could get their first sandbox through Docker
  Sandboxes. They remain outside the three-month platform list, so
  enabling them is not decided here.
- More runtime components join the trusted base where those backends are
  chosen: the gVisor Sentry and gofer, and the whole Docker Sandboxes
  stack.

## Acceptance

Every row runs on a real backend, as C-1 to C-12 did. The row numbers
from C-22 are **provisional**. C-13 to C-15 are taken by the gap
analysis (ADR 0050 uses C-15), and C-16 to C-21 by ADR 0051. ADRs 0050
and 0051 are being written at the same time.

**gVisor (G-1):**

- The M2 conformance suite (`real_backend`) and the network suite
  (`real_network`) pass unchanged on Docker with runsc registered as in
  section 3.
- C-1 to C-12 pass on the same host.
- **C-22, runtime pinning:**
  - with `oci_runtime: "runsc"`, every container's inspect shows
    `runsc`;
  - removing the runtime from the daemon makes the launcher refuse to
    start;
  - with `auto` after runsc was used, the launcher refuses to start
    instead of falling back;
  - a container whose inspect does not show `runsc` is removed before
    it starts (launcher test against a fake engine).
- **C-23, host sockets:** under runsc, the workload can connect to the
  machine's two sockets and to no other host socket (NET-7 rerun).

**Probe and descriptor:**

- **C-24, no silent change:**
  - a launcher without `describe` is reported as `shared-kernel`;
  - a family change between two starts keeps the sandbox off until it is
    acknowledged;
  - `--sandbox-min-boundary microvm` with a container launcher keeps the
    sandbox off;
  - the banner names the boundary in each case;
  - a `Described` reply with an unknown boundary, an oversized string or
    an `image_digest` other than the server's pin keeps the sandbox off.
- Unit tests:
  - `describe` round-trips in `sandbox-proto`;
  - the container adapter fills the descriptor from `describe` and falls
    back for an older launcher.

**Docker Sandboxes (only after SX-1 to SX-7):**

- The conformance and network suites against `ContainerBackend` over
  `SbxLauncher`, on Ubuntu 24.04 with KVM.
- C-1 to C-12, with C-1 restated: the guest has a network device. The
  row checks instead that the only host endpoints the guest reaches are
  Docker's proxy and resolver, and that they forward nothing (H-4 as
  restated in 4.1).
- **C-25, Docker's network:** from uid 1000 and from any root a spike
  finds, TCP by address, UDP, ICMP, DNS, the transparent proxy path, the
  host-services path and the MCP gateway reach nothing.
- **C-26, global state:** the adapter refuses when the global preset, SSH
  forwarding or a bound secret would break H-3 or H-4, and it changes no
  global setting (checked by diffing `sbx` settings and policy JSON
  before and after a suite). A setting changed between two `ensure`
  calls is caught at the second `ensure`.
- **C-27, version range:** `sbx` below 0.56.0 is refused, and so is a
  version above the highest qualified one.
- **C-28, stop proof:**
  - after `stop`, the host-side check finds no VMM process of that
    sandbox;
  - after a forced daemon restart, the launcher answers `Unproven`
    rather than `Stopped` until that host-side check shows absence.
- **C-29, carrier input:** a fuzzed and a property-tested multiplex
  decoder in the helper. A malformed frame, an unknown stream id, a
  65th stream or an oversized frame ends the carrier and stops the
  machine. Every stream reaches only the machine's `egress.sock`.
- **C-30, supervisor signalled:** the workload sends `SIGKILL` to the
  supervisor, and in a second run to the carrier: each time the helper
  stops the machine, and no connection leaves. It sends `SIGSTOP` to the
  carrier: no connection leaves, and an explicit `stop` still proves
  absence.
- **C-31, token secrecy:** the channel token appears in no host `ps`
  output, no `sbx` argv or environment, and no log the spikes found.
- **C-32, recovery:** after `SbxLauncher` is killed with a workload
  running, the next start removes the attributable `aks-` sandbox
  before serving. An `aks-` sandbox with no record is reported and left
  alone.

**Proxmox (P.1):** the M2 and C-row suites pass in a PVE VM with nesting
(once AGENTKIT-211 exists) and without it (gVisor). Start time and I/O
are recorded.

## Not decided

- **Migrating a workspace's storage between backend families.**
- **Running gVisor under rootless Podman.**
- **The Linux microVM itself (AGENTKIT-211)** and its place in the
  desktop probe.
- **Enabling Docker Sandboxes on Linux and Windows desktops.** They are
  outside the three-month platform list.
- **Docker Sandboxes with one sandbox per workspace** (the fallback if
  SX-1 fails). It needs an amendment.
- **How often to requalify `sbx`.** Versions outside the qualified range
  are refused, and releases come roughly weekly.
- **The departure from P.2 in 5.2** (explicit choice across families),
  pending the owner's confirmation.
- **Docker Sandboxes behind an opt-in (4.6)** rather than used whenever
  it is installed and passes the probe, pending the owner's
  confirmation.
- **Whether the dedicated OS user (4.4) is required on servers** rather
  than recommended. Without it, R-7 fails on a server too, and the
  window in 4.2 ("Re-checked, not checked once") stays open.
- **The restated H-4 and the weakened H-9 for Docker Sandboxes** (4.1,
  4.3, recorded items R-8 and R-9). Both relax a hard item, so only the
  owner can accept them. Until then the probe refuses this backend.
- **Whether `hold` should exit when the supervisor ends** (4.3,
  "Lifetime and recovery"), which depends on SX-7.
- **A Proxmox API launcher (P.3).**
- **Whether `--oci-seccomp` defaults to true in current runsc.** The
  registration passes it either way.
- **gVisor's KVM platform.** Not planned. A host with KVM gets the
  microVM.

## Implementation notes (2026-12-10, `describe`)

Where the first implementation of sections 5.1, 5.4 and 7 differs from the
text above. The decision text is unchanged.

- **`boundary_verified`.** `BackendDescriptor` gains a third field beside
  `boundary` and `unmet`: false when the boundary was assumed rather than
  checked (no probe yet, a launcher that predates `describe`, or an unmet
  item this server does not know). The assumed boundary is always
  `SharedKernel`.
- **Unknown values.** Section 5.1 reads an unknown boundary as
  `SharedKernel`; C-24 keeps the sandbox off. The code follows C-24, the
  stricter rule: an unknown boundary, an oversized string, too many unmet
  items or an image digest the server does not accept make
  `ContainerBackend::probe()` fail with `sandbox_unavailable`. An unknown
  unmet item reads as `SharedKernel`, unverified.
- **A failed probe drops the earlier answer.** After any probe error,
  `describe` reports the fallback (`SharedKernel`, unverified) rather than
  a boundary an earlier probe recorded.
- **Runtime fields.** `runtime` and `runtime_version` are not descriptor
  fields; `probe()` returns them beside the descriptor for the banner.
- **Launchers.** The container and microVM launchers answer `Describe` with
  `invalid_request` for now (the "predates `describe`" path). Nothing calls
  `probe()` yet, so every backend reports `SharedKernel`, unverified, until
  the host-side checks and the caller land.
