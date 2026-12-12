# ADR 0052: Isolation as allocation, coordination and containment

Status: accepted (2026-12-10, owner). Work package AK-W.1
of the AgentKit Target Architecture, revision 3 (consolidation C3, decision
log AK-D4). Builds on ADR 0020 (durable execution ownership), ADR 0037
(delegation contract), ADR 0038 (agent sandbox workspaces), ADR 0039 and
ADR 0040 (Track B backends) and ADR 0051 (policy decision vocabulary).
Supersedes sandbox spec decision D-17 ("Code later moves onto the port").
Resolves sandbox spec question Q9 (subagents). Documentation only: no code
changes with this ADR.

## Context

Three mechanisms in the tree each answer "who may write here", with
different guarantees, and one more answers "what can a process touch".
Features added them one at a time, so the words overlap: "workspace",
"lease", "fence" and "quarantine" mean different things in different
crates.

### Inventory

| # | Mechanism | Location | What it decides | Guarantee today |
|---|---|---|---|---|
| 1 | `WorkspaceCoordinator` trait, `InProcessCoordinator` | `toolpacks-coding/src/coordination.rs` (3,908 lines) | Per tool call: a FILE lease (shared workspace lease + exclusive lock on one canonical file) for `edit_file` / `write_file`, a WORKSPACE lease (exclusive) for a write-capable shell command. FIFO with writer preference. Refusal after the wait cap is `workspace_busy` | Cooperative. A lease has no expiry and no token; it is held until released. Only AgentKit tools take it; an external editor is caught by content checks, not by the lock |
| 2 | Lock-dir coordinator | `toolpacks-coding/src/coordination_lockdir.rs` (3,593 lines) | The same leases across processes, as files under `<dir>/<sha256(root)>/` created by `hard_link` | Cooperative. A lock is reclaimed as stale when `kill(pid, 0)` answers ESRCH or the start time (`ps -o lstart=`) changed. Same host and same pid namespace only |
| 3 | Quarantine and execution intents | `coordination.rs` (`quarantine_workspace`, `record_execution_intent`, `reconcile_execution_intents`), ADR 0020 | A root whose command left live processes, or whose crashed run left an intent, admits no modifying work until cleanup is proven or recovery is recorded | Durable block, evidence is the host process table. ADR 0038 decision 8 says this is the same concept as the workspaces `fence` |
| 4 | `MutationQueue` | `toolpacks-coding/src/mutation_queue.rs` | Mutations of the same realpath run one at a time inside one process | In-process ordering only |
| 5 | Workspace lease | `workspaces/src/lease.rs`, `WorkspaceRepository::{acquire,renew,release,break}_lease`, `workspaces/src/service/lease.rs` | One writer per sandbox workspace across runs and agents (INV-4). Wait 20 s, then `sandbox_busy` naming the holder. TTL 60 s, renewed by the holder | Fenced. Every state-changing write presents a `LeaseToken`; the repository checks token, fencing number and `expires_at > now` in the same transaction, else `LeaseLost` and no change. Fencing numbers increase across acquire, release and break |
| 6 | Operation journal and fence | `workspaces/src/operation*`, `WorkspaceState::Fenced`, `advance_and_unfence` | The operation row is written before dispatch (F-1); an unproven stop fences the workspace until an explicit recover (INV-6) | Fenced for repository state. Not fenced at the backend: a dispatch that reaches the backend after a stalled worker's lease ran out is not refused (ADR 0038 decision 10, "New here" (c): "needs a fence epoch the backend checks (not decided)") |
| 7 | `WorkspaceLeaseRegistry` | `agents/src/subagents/guard.rs`, used by `SubagentService::acquire_lease` and `SubagentRoleGuard::lease_verdict` | An exclusive (writing) child holds the root for its whole life; a foreign mutating call is refused `workspace_locked_by_subagent`, a second writer spawn `workspace_busy`, a writing child without the lease `workspace_lease_lost` | In-memory, per service instance, keyed by canonical root. Never preempts a live child. Fences per run: a run binds to the lease generation it first acted under (ADR 0037 "Fencing") |
| 8 | Seatbelt profile | `toolpacks-coding/src/sandbox.rs`, used by `exec_tools.rs` | What a shell command on a host folder may read, write and reach | macOS only (`sandbox_available`); elsewhere a command is refused `shell_isolation_unavailable` unless the caller sets `sandbox: "off"`. Escape tests in `toolpacks-coding/tests/sandbox_escape.rs` and `sandbox_confinement.rs` |
| 9 | `SandboxBackend` port and backends | `workspaces/src/backend.rs`; `sandbox-container`, `sandbox-microvm`, `sandboxd`, `egress`, `sandbox-launcher` | What a command in a sandbox workspace may touch: the guest, its volume, granted network | Containment by container or microVM. Conformance in `testkit/src/conformance/sandbox_backend/` (commands, files, machines, network, operations) |
| 10 | Allocation | session descriptor `workspace.root` (sessions; inherited by delegation in `SubagentService`), `WorkspaceService` create-or-get by `WorkspaceKey`, `SandboxBindingResolver` (`toolpacks-sandbox/src/ports.rs`) | Where a run's files live: a host folder the consumer granted, or a sandbox volume the host pinned at admission | Host folders are owned by the consumer. Sandbox workspaces have a lifecycle (create, attach, export, delete) in `agentkit-workspaces`. Git worktree children for Code (OneMind U14) are planned, not built |

### What is wrong with it

1. **Three writer-coordination mechanisms over one resource.** A writing
   child spawned on a host folder takes the agents registry (row 7) for
   its whole life, and each of its tool calls then takes the coding
   coordinator (row 1 or 2) as well. The two do not know about each
   other. The registry is in memory and per service instance, so a second
   process sharing the folder sees only the lock directory; the lock
   directory knows nothing about a child's lifetime exclusivity.
2. **"Fence" means two guarantees.** The workspaces lease rejects a write
   by a holder whose lease was taken over. The coding coordinator cannot:
   its writes go to the host filesystem, which checks no token. Callers
   cannot tell which guarantee they get, and no test states the
   difference.
3. **Containment is bundled with the wrong concept.** The coding pack
   treats "Seatbelt on" as part of the workspace, and the sandbox spec
   treated "the sandbox" as allocation, coordination and containment at
   once. Decision D-17 then planned to move Code onto the sandbox port,
   which would make every host-folder run pay for a guest it does not need,
   or would make the sandbox port carry a host-folder mode it was not
   built for.
4. **Delegation re-decides coordination.** ADR 0037 gave delegation its
   own lease, liveness rule and fencing. That is a fourth implementation
   of rules the owners of the resource already have.
5. **Q9 is answered only in the consumer.** OneMind's Milestone 2 record
   (`docs/evidence/sandbox-m2/wp-2.8-acceptance.md`) states that a chat
   subagent inherits the parent turn's disclosure gate but gets no sandbox
   tools, and leaves "subagents get the parent's sandbox" to later work.
   AgentKit has no stated rule, so nothing stops a later change from
   giving a child its own attachment or a weaker gate.

## Decision

### 1. Three concepts with separate ports

| Concept | Question | Owner of the resource | Implementations | Guarantee to test |
|---|---|---|---|---|
| **Workspace allocation** | Where does this run's file state live? | The consumer for host folders and worktrees; `agentkit-workspaces` for sandbox volumes | Host folder grant (session descriptor), git worktree (planned, a consumer allocation choice), sandbox volume (`WorkspaceService`) | Lifecycle: create, attach, export, delete. Sandbox: existing `WorkspaceRepository` conformance |
| **Writer coordination** | Who may write to this named resource now? | Whoever allocated it | Coding coordinator (in-process and lock-dir; cooperative), workspaces lease and journal (fenced) | Pause-resume fencing test (section 4) |
| **Execution containment** | What can a spawned process touch? | The backend that spawns it | Seatbelt (host folder, macOS), container, microVM | Escape tests per backend (existing: `sandbox_escape.rs`, `sandbox_confinement.rs`, `conformance/sandbox_backend`) |

The concepts combine freely where the code allows it: a host folder with
Seatbelt, a host folder with no containment (`sandbox: "off"`, explicit), a
sandbox volume in a container or a microVM. No type spans two concepts.
There is no universal "workspace lease": a lease is always the coordination
mechanism of one allocation owner.

Vocabulary, fixed for docs and new code:

- **lease**: a writer slot granted by a coordination mechanism.
- **fenced**: a mechanism that rejects a write presented by a holder whose
  lease has been superseded. Only a mechanism that checks a token in the
  same step as the write may claim it.
- **cooperative**: a mechanism that serializes holders that ask, but cannot
  reject a write by a holder that no longer holds the lease.
- **fence** (workspaces) and **quarantine** (coding) stay as they are: a
  resource blocked until cleanup is proven. They are part of writer
  coordination, not containment.

D-17 is withdrawn. Code does not move onto the sandbox port. A Code run on a
host folder keeps the coding coordinator; a worktree child is an allocation
choice that the same coordinator serializes, keyed by the worktree's
canonical root.

### 2. Each coordination mechanism declares its guarantee

Every writer-coordination implementation declares one of two claims:

- `Fenced`: after a takeover, a write by the previous holder is refused and
  changes nothing.
- `Cooperative`: holders that ask are serialized and a live holder is never
  preempted; a write by a holder whose lease was reclaimed is not refused.

Today's claims:

| Mechanism | Claim | Scope of the claim |
|---|---|---|
| `InProcessCoordinator` | Cooperative | One process. A held lease never expires, so a live holder is never preempted |
| Lock-dir coordinator | Cooperative | One host, one pid namespace. A lock is reclaimed only when its holder looks dead; a holder in another pid namespace can look dead while alive |
| Workspaces lease | Fenced | Every state-changing repository write. Not the guest effect of a dispatch already sent after the lease ran out (inventory row 6) |
| Agents `WorkspaceLeaseRegistry` | Removed by AK-W.3 | Not claimed; see section 3 |

The claim is exact, not a lower bound: the conformance test (section 4)
fails both a "fenced" mechanism that lets a stale write through and a
"cooperative" one that starts refusing it, so a stronger mechanism must
change its claim to be counted.

### 3. Delegation consumes the owner's coordination

Delegation's rule from ADR 0037 stays: at most one writing child per
resource, the parent and siblings do not write while it is live, a live
child is never preempted, and a writing child without the lease writes
nothing. What changes is who enforces it.

- The rule is enforced through the coordination mechanism of the
  resource's allocation owner. Delegation never acquires a second lease
  over the same resource and keeps no lease table of its own. The
  `WorkspaceLeaseRegistry` and its generation table are removed in AK-W.3.
- A writer port, declared in `agentkit-governance` (which `agents`,
  `toolpacks-coding` and `toolpacks-sandbox` already depend on), carries
  what delegation needs: claim the writer slot of a resource for a holder
  identity, release it, ask who holds it, and read the mechanism's claim.
  Its vocabulary (resource key, holder identity, refusal reason) uses plain
  types so that no context gains a dependency. The coding pack implements
  the port over its coordinator; the sandbox pack implements it over the
  `WorkspaceService` lease. `runtime` hands delegation the port of the
  owner the run's allocation belongs to. No layer rule and no
  `CONTEXT_DEPS` entry changes.
- A child's own tool calls run under its claim: the owner treats calls by
  the claim's holder as nested in the claim and admits them without a
  second acquisition. Calls by any other holder on that resource wait or
  are refused as they are today.
- Wire behaviour does not change. A second writer spawn still answers
  `workspace_busy`; a foreign mutating call still answers
  `workspace_locked_by_subagent`; a writing child without the slot still
  answers `workspace_lease_lost`. The text stays byte-stable.
- Liveness stays delegation's input to the owner, not a new mechanism: the
  owner keeps a claim while the child's task is non-terminal (ADR 0037
  "Writer lease liveness"), and the reaper releases it through the port.
- A fenced owner fences the child's writes with its own token. A
  cooperative owner gives delegation the cooperative guarantee, as it does
  for any other caller; delegation does not add run-generation fencing on
  top. Run binding (ADR 0037 "Fencing") becomes the owner's nesting rule:
  a call from a run that acted under an earlier claim is a foreign holder.

How the coding coordinator holds a lifetime claim next to its per-call
leases is AK-W.3's design. It is constrained by the above: one acquisition
path, nested calls by the holder, `workspace_busy` unchanged.

### 4. The pause-resume fencing conformance test (AK-W.2)

One suite in `agentkit-testkit` (`conformance::writer_fencing`), run
against every writer-coordination mechanism through a small harness the
backend's tests implement:

| Harness operation | Meaning | Workspaces lease | Coding coordinator |
|---|---|---|---|
| `claim()` | The declared guarantee | `Fenced` | `Cooperative` |
| `admit(resource, holder)` | Acquire the writer slot, bounded wait | `acquire_lease` | `acquire_workspace` with `max_wait_ms` |
| `pause(lease)` | The holder stops making progress: no renew, no release | Stop renewing | Keep the `WorkspaceLease`, do nothing |
| `lapse(lease)` | Make the paused holder's lease lose by the mechanism's own rule, without the holder's help | Advance the injected clock past `expires_at` | Lock-dir: rewrite the holder's lock record with a dead pid (the stale rule); in-process: not applicable, the case is skipped with a stated reason |
| `write(lease, marker)` | The protected effect, presented with the holder's lease | A fenced repository write (`mark_ready` or an operation write) | Write `marker` to a file under the root, as a coding write does after its lock was taken |
| `observe(resource)` | Which markers landed | Read the workspace record / operation rows | Read the file |
| `release(lease)` | Give the slot back | `release_lease` | `WorkspaceLease::release` |

Cases, each on a fresh resource:

1. **A live holder is not preempted.** Admit A; pause A; admit B. B is
   refused within its wait bound with the mechanism's busy reason
   (`sandbox_busy` or `workspace_busy`) naming A. Required for both claims.
2. **Pause A, admit B, resume A and write.** Admit A; A writes `a1`
   (succeeds); pause A; lapse A; admit B (succeeds); B writes `b1`
   (succeeds); A resumes and writes `a2`.
   - `Fenced`: `a2` is refused with the lease-lost reason
     (`RepositoryError::LeaseLost`) and changes nothing; `observe` shows
     `a1`, `b1` and no `a2`; B then writes `b2` and it succeeds, so A's
     attempt did not disturb B's lease.
   - `Cooperative`: `a2` is not refused by the mechanism and `observe`
     shows it. The suite asserts this so that the claim stays honest, and
     prints the documented limit. Content checks of the coding tools
     (version ledger) may still catch the conflict; they are not part of
     the claim and the harness writes around them.
3. **A superseded holder's release is a no-op.** After case 2, A releases;
   B still holds the slot and a third holder C is refused while B is live.
   Required for both claims.
4. **A superseded token never becomes current again.** After B releases, A
   writes `a3`. `Fenced`: refused (fencing numbers only grow).
   `Cooperative`: not applicable.

The in-process coordinator runs cases 1 and 3; its leases never lapse, so
cases 2 and 4 do not apply to it and the suite says so instead of passing
them silently. The lock-dir coordinator runs 1, 2 (cooperative branch) and
3. The workspaces lease runs all four against the in-memory twin and the
SQLite store. The existing repository tests `lease_answers_held_until_expiry`
and `fencing_increases_across_acquire_release_and_break` stay; the suite
adds the takeover-and-resume sequence they do not cover.

If a mechanism fails a case required for its claim, AK-W.2 reports the
failure and fixes the mechanism or stops. It does not weaken the case or
change the claim to pass.

### 5. Q9: a subagent inherits its parent's attachment and gate

Sandbox spec Q9 asked what sandbox a subagent gets. The spec page is not in
either repository; the question is recorded in the target document (AK-W.1,
"subagent inherits attachment and gate") and in OneMind's Milestone 2
record cited above. Resolution:

- **Attachment.** A child run is attached to exactly the sandbox its
  parent run was pinned to at admission: the same workspace key, folder
  and agent identity. It never gets an attachment of its own, never one
  its parent lacks, and never another workspace. The pin is read once at
  the child's spawn from the parent's frozen attachment; a later change to
  the parent's chat or agent does not move the child. Attribution records
  the child's run under the parent's agent.
- **Gate.** A child is under its parent's disclosure gate and network
  grants, read from the same attachment. A child has no gate of its own
  and cannot be laxer than its parent. The gate's product rules stay in
  the consumer (boundary table: "disclosure-gate product rules" are
  OneMind's).
- **Mode and tools.** The child's sandbox mode is the stricter of the
  parent's mode and the child's ceiling (ADR 0051, delegation
  intersection). Whether a child gets sandbox tools at all is decided by
  that ceiling: a read-only role gets read tools only. The consumer's
  current rule (chat subagents admit read tools only) is one such ceiling
  and stays valid.
- **Writers.** A writing child writes through the workspace lease, the
  coordination of the sandbox's owner (section 3). It takes no other lease.
- **Port.** `SandboxBindingResolver` is asked for the child's run. AgentKit
  gives the resolver the child's delegation ancestry (parent and root chat,
  already in the child's `agentkit.subagent` metadata), and the resolver
  answers the root's pinned binding. Today OneMind derives this itself;
  AK-W.3 makes the ancestry part of the context the resolver receives.

## Migration order

| WP | Change | Inventory rows | Done when |
|---|---|---|---|
| AK-W.2 | `conformance::writer_fencing` in testkit; harnesses for the workspaces lease (twin and SQLite), `InProcessCoordinator` and the lock-dir coordinator | 1, 2, 5 | Both backends pass the cases required for the claim they declare |
| AK-W.3 | Writer port in governance; coding and sandbox packs implement it; delegation uses it; `WorkspaceLeaseRegistry` removed; resolver receives delegation ancestry | 7, 10 | One lease acquisition path; `workspace_busy`, `workspace_locked_by_subagent` and `workspace_lease_lost` unchanged; delegation tests pass unchanged |
| AK-W.4, AK-W.5 | Process groups, process tree and the libc calls of lock-dir and Seatbelt into `sys` | 2, 8 | As listed in the target document; no change in guarantee |
| AK-W.6 | Split `toolpacks-coding` coordination, lock-dir and process code | 1–4 | As listed in the target document |

## Consequences

- One answer to "who may write here": the coordination mechanism of the
  resource's owner, with a declared and tested guarantee. Delegation no
  longer has its own.
- The cooperative limit of the coding coordinator is stated, not implied.
  Host folders cannot be fenced against a holder that the lock directory
  declared dead; consumers that run several hosts or pid namespaces over
  one folder must not rely on it. This was already true; ADR 0020 said it
  for external editors.
- The sandbox path keeps a known gap: the guest effect of a dispatch sent
  after a stalled worker's lease ran out. The suite tests the repository
  claim only. Closing the gap needs a fence epoch the backend checks (ADR
  0038 decision 10, "New here" (c)). Owner direction (2026-12-10): close
  it with a monotonic fence epoch that the backend checks on every
  dispatch and refuses when stale (the standard fencing-token pattern).
  The protocol change needs its own work package and ADR; until it lands,
  the gap stays documented here.
- Code stays off the sandbox port (D-17 withdrawn). Worktree children add
  no mechanism.
- A child's sandbox can only be its parent's. A future need for a child
  with its own sandbox needs a new ADR.
- No wire change, no layer rule change, nothing moves with this ADR, so
  `docs/architecture.md` is unchanged. It changes with AK-W.3 when the
  writer port appears in governance.
