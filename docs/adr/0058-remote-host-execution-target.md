# ADR 0058: Remote hosts as an execution target over SSH

Status: Proposed (2026-12-19). Requested by OneMind for agents that run
commands on machines the owner connects from the desktop app or from
`onemind-server` (OneMind ADR 0031). Owner answers of 2026-12-19: both
hosts in the first release, a generated key per connection, default
permission mode Ask.

Once accepted, this ADR adds one context (`agentkit-hosts`, layer 3), two
adapter crates (`agentkit-ssh`, `agentkit-toolpacks-remote`, layer 4), one
`CONTEXT_DEPS` entry and a row to the ADR 0052 tables. It changes no
existing port.

## Context

A run's commands and files have two homes today (ADR 0052, table row 10):

- **Host folder.** `toolpacks-coding` works on the local filesystem with
  `std::fs`, spawns local processes, coordinates through the in-process or
  lock-dir coordinator, and contains commands with Seatbelt or
  Landlock + seccomp (`sandbox.rs`, `sandbox_linux.rs`).
- **Sandbox workspace.** `toolpacks-sandbox` goes through `WorkspaceService`
  (lease, operation journal, fence) to a `SandboxBackend`
  (`workspaces/src/backend.rs`): a container or microVM that AgentKit owns.

Neither fits a machine the owner already runs and reaches over SSH:

- `SandboxBackend` assumes AgentKit owns the machine. `stop_machine` must
  prove that no process of a generation runs (INV-5, INV-6). The backend
  enforces an egress policy (NET-5, NET-6). `reset_home` and
  `destroy_storage` wipe volumes. A personal server satisfies none of these,
  and an adapter that faked them would weaken guarantees that callers rely on.
- `toolpacks-coding` has no filesystem or process port. Every path is local.
  Adding a remote mode to it would put a network transport under a 1,000-line
  file budget that is already tight, and would mix two containment models in
  one pack.
- The local shell cannot reach SSH by accident. `exec_tools.rs` removes
  `SSH_AUTH_SOCK` and `GPG_AGENT_INFO`. The Linux profile grants no access to
  the home folder or to `AF_UNIX` sockets. That should stay true: remote
  access must be a granted, attributed capability, not something a command
  stumbles into.

## Decision

### 1. Placement against the ADR 0052 triad

| Concept | Remote host |
|---|---|
| Allocation | Owned by the consumer: a connection (host identity, account) plus a root folder on that host, pinned at admission |
| Writer coordination | **Cooperative.** Scope: one `HostService` per process, keyed by host identity and canonical remote root. Other users and processes on the host are not coordinated |
| Execution containment | **None.** The remote account is the only boundary. The root is a working directory, not a jail |

The service reports the containment claim in `HostDescriptor { containment:
Containment::None }`. No API may present a remote host as a sandbox.

### 2. New context `agentkit-hosts` (layer 3)

`CONTEXT_DEPS["agentkit-hosts"] = []`: the context needs only the kernel
(the `Runtime` clock). It owns:

- **`HostTransport` port.**
  - `describe`, `probe(target)` (the presented key, before pinning),
    `connect(target, pin, credential)`, `disconnect`
  - `dispatch(op)`, `observe(op, after_seq)`, `cancel(op)`
  - `read_file`, `list`, `find`, `search`, `stat`
  - `write_file(path, bytes, expected_sha256)`, written to a temp file and renamed
  - Every request is bounded the way the `workspaces` requests are. Output
    per `observe` is bounded whatever the command printed.
  - `dispatch` is idempotent on operation id and argument hash: same id and
    same hash returns the existing state; a different hash is
    `OperationConflict`. This is the INV-2 shape.
- **`HostService`.**
  - Writes the operation row before dispatch.
  - After a disconnect, the operation becomes `Uncertain`. Only the
    operation's own evidence on the host (decision 3) may settle it. A lost
    link is never treated as a stop.
  - Serves cooperative writer coordination (decision 1). The journal
    insert refuses a `Changing` operation while another `Changing`
    operation of the same host is open on an overlapping root
    (`RootBusy`); an `Uncertain` operation keeps its root.
  - Settles a refusal before anything was sent as `Finished` with outcome
    `NotStarted(reason)`.
  - `recover()` after a restart turns every `Dispatching` or `Running` row
    into `Uncertain`; `abandon()` is the owner's way to settle an
    uncertain row without evidence (outcome `Abandoned`). It refuses every
    other phase, `Dispatching` included, because that row may belong to a
    dispatch still in flight.
  - A replay of an operation whose row is `Uncertain` is refused with
    `Uncertain`; a replay of one that did not start is refused with
    `NotStarted`. Neither sends anything.
  - A failure while fetching the credential or opening the session settles
    the row as not started, whatever the error: nothing of the call was
    sent. A run or write whose future is dropped before it settles its row
    leaves the row `Uncertain`, never `Dispatching`.
  - An update that comes from earlier evidence never overrides a row that
    was settled meanwhile.
  - Commands, outputs and cancels reach only operations of the binding's
    own host and root.
  - Sessions are reused per connection, closed and reopened after
    `SESSION_IDLE_MAX_MS` of disuse, and a first use that races another
    keeps the session stored first.
  - Operation and host ids are single safe path segments (ASCII letters,
    digits, `.`, `_`, `-`, starting with a letter or digit), because the
    adapter names a host folder after the operation id.
- **`HostCredentialSource` port.** The consumer gives key material only at
  `connect`. It never appears in a tool result, event, log or `Debug`
  output, and it is zeroised after use.
- **`HostIdentityPin`.** The consumer passes the pinned host key with every
  `connect`. A mismatch is `HostError::IdentityChanged` and nothing is sent.
  Pinning on first use is the consumer's flow. The port only enforces the pin.
- **`HostError` enum.** Connection: `Unreachable`, `IdentityChanged`,
  `AuthFailed`, `Disconnected`, `NotConnected`. Operations:
  `OperationConflict`, `Uncertain`, `NotStarted`, `OperationNotFound`,
  `Busy`. Paths and files: `OutsideRoot`, `PathNotFound`, `WrongKind`,
  `WriteConflict`. Bounds and input: `Unsupported`, `LimitExceeded`,
  `InvalidInput`. Journal: `Repository`. `HostError::code()` gives each a
  stable failure code. The journal port has its own `RepositoryError`.
  A `String` is context only (CLAUDE.md error rule).
- **In-memory twin in `testkit`** and one conformance suite that runs on the
  twin and on the SSH adapter.

### 3. Adapter `agentkit-ssh` (layer 4)

- Pure-Rust client (`russh`): an `exec` channel for commands and the SFTP
  subsystem for files. Agent forwarding, X11, port forwarding, `SendEnv` and
  PTY allocation are off and cannot be turned on through the port.
- **No binary is installed on the host.** Each operation runs a fixed POSIX
  `sh` wrapper that the adapter ships as a constant. The wrapper:
  - starts the command with `setsid` in its own process group, under `/bin/sh -c`;
  - writes `pgid`, `stdout`, `stderr` and `exit` under
    `$HOME/.onemind/ops/<operationId>/` (mode 0700).

  `observe` reads these files, so a reconnect can see the real outcome of a
  command that started before the link dropped. `cancel` sends `TERM`, then
  `KILL` after a grace period, to the process group. A command that escapes
  its process group (for example with `nohup` and `setsid`) is not covered.
  The tool description says so.
- The adapter removes finished operation folders after a retention period and
  never touches anything else under `$HOME`.
- `find` and `search` run `rg` when the host has it, then `grep -r`, and use
  SFTP walking only as the last fallback. Results come back below the root.
- **Supported hosts:** Linux and macOS with a POSIX `sh`. Windows and `cmd`
  hosts are `Unsupported` in this release.
- **Key types:** ed25519 to generate and use. RSA is accepted only for host
  keys. Password and keyboard-interactive login are not offered.
- **`ProxyJump` is out of scope** for this ADR (decision 9).

### 4. Toolpack `agentkit-toolpacks-remote` (layer 4)

- **Namespace `remote`.** Tools: `remote_run`, `remote_read`, `remote_list`,
  `remote_find`, `remote_search`, `remote_write`, `remote_edit`.
- **No tool takes a host or connection argument.** The binding (connection
  id and root) comes from a `RemoteHostBindingResolver` host port, pinned at
  admission, the same way `SandboxBindingResolver` works (SBX-11). A body
  refuses `remote_not_attached` when the binding has gone or changed.
- **Permissions follow the coding matrix (`CodingMode`), not `SandboxMode`.**
  `SandboxMode` lets commands run without asking because the guest is the
  boundary. A remote host has no such boundary.

  | Mode | Reads | Commands | Writes |
  |---|---|---|---|
  | `ReadOnly`, `Plan` | run | refused final | refused final |
  | `Ask` (default) | run | ask, except commands the ADR 0044 analysis classifies read-only. Any doubt asks. | ask |
  | `AutoEdit` | run | ask | run |
  | `FullAuto` | run | run | run |

  The ADR 0044 analysis is valid because the wrapper always runs
  `/bin/sh -c`, whatever the account's login shell.
- **Durable execution.** Every mutating call goes through governance
  `DurableExecution` (ADR 0020): admitted before dispatch, result persisted
  before delivery. The governance execution id is the transport operation id,
  so a replay cannot run a command twice. If the outcome stays uncertain, the
  call is refused with `remote_operation_uncertain`. It is never re-run
  silently.
- **File-tool paths.** Paths are resolved against the root and checked again
  with a remote `realpath`. Paths outside the root are refused (`OutsideRoot`)
  for the file tools. Commands are not confined to the root (decision 1).
  `remote_run`'s description says so to the model, and the consumer's UI
  says it to the owner.
- **Untrusted output.** Command output and file contents are untrusted input.
  They go through the existing output store and masking (ADR 0034), the same
  as web content.

### 5. Execution owners

The first release covers the model loop only (`core`, `chat`). Vendor
runtimes (`native`, `claude`) get no remote tools. A later ADR may expose
them through an MCP bridge under the same governance.

### 6. Composition and wire

- `agentkit-runtime` composes the SSH adapter and is the only crate that
  names it. `napi` and `http` expose connect, test and pin operations for the
  consumer.
- The failure codes `HostError::code()` returns (for example
  `host_unreachable`, `host_identity_changed`, `host_auth_failed`,
  `remote_operation_uncertain`, `remote_outside_root`), plus the toolpack's
  `remote_not_attached`, go in the failure catalog.
- New DTOs follow the three-edit rule (DTO, `schema_bundle.json`, TypeBox
  mirror) and `contracts:check`. Any new `run.warning` code gets a row in
  `docs/contracts.md`.
- The operation journal is a new table: a `SCHEMA_VERSION` bump in
  `store/src/schema.rs`, with the downgrade tests updated.

### 7. Not decided here

- **Decision 8:** a helper binary on the host that speaks the
  `sandbox-proto` guest protocol, in case SFTP-based search proves too slow.
  Measure first.
- **Decision 9:** `ProxyJump`, `~/.ssh/config` import, FIDO keys and running
  the system `ssh` binary as a fallback transport.

## Consequences

### Positive

- One implementation serves the OneMind desktop and `onemind-server`.
- The guarantees are explicit (cooperative coordination, no containment). A
  host cannot be mistaken for a sandbox, and the conformance suite fails a
  claim the adapter cannot keep.
- No change to `SandboxBackend`, `WorkspaceService` or `toolpacks-coding`.

### Negative / costs

- A new cryptographic network dependency (`russh` and its crypto backend)
  goes through `cargo deny` and supply-chain review.
- Command containment is only as strong as the remote account. That risk is
  moved to the consumer's onboarding, which must recommend a dedicated
  low-privilege user.
- The operation folder leaves files on the host. Its retention and location
  must be documented to the owner.

### Work packages (one PR each)

| WP | Scope | Verify |
|---|---|---|
| AK-R.1 | `agentkit-hosts` context: port, service, journal, errors, testkit twin, conformance suite. `LAYERS`, `CONTEXT_DEPS`, `docs/architecture.md`, API baseline | `cargo test --locked -p agentkit-hosts -p agentkit-testkit`, `bun run check:arch` |
| AK-R.2 | Store: journal table, `SCHEMA_VERSION` bump, downgrade tests | `cargo test --locked -p agentkit-store` |
| AK-R.3 | `agentkit-ssh` adapter. Conformance against a containerised `sshd`: disconnect mid-command, reconnect and observe, cancel kills the group, host key change, output bounds, conflicting replay | `cargo test --locked -p agentkit-ssh` (the `sshd` tests are marked and need Docker) |
| AK-R.4 | `agentkit-toolpacks-remote`: tools, mode matrix, ADR 0044 classification, durable execution, masking | `cargo test --locked -p agentkit-toolpacks-remote` |
| AK-R.5 | Runtime composition, napi and http surface, failure codes, contracts and TypeBox, API reports | `node scripts/gates.mjs` |

## Alternatives considered

- **Implement `SandboxBackend` over SSH.** Rejected: it cannot prove a stop,
  enforce egress, or own volumes, so it would weaken INV-5, INV-6 and NET-*
  for every caller.
- **Add a filesystem and process port to `toolpacks-coding`.** Rejected: it
  mixes two containment models in one pack and moves a network transport into
  its hot path.
- **Run the system `ssh` binary first.** Deferred (decision 9). It reuses the
  owner's config and hardware keys, but it behaves differently per OS, gives
  less control over pinning and channels, and suits a server less well.
- **Install an agent on the host that dials out over iroh** (like the OneMind
  inference workers). Rejected for this ADR: it needs an install on every
  machine and is a different product.
