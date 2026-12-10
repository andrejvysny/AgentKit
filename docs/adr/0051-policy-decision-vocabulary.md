# ADR 0051: Policy decision vocabulary and capability ceiling

Status: accepted (2026-12-10, owner). Decision 6 is settled: typed denial
(B) is the default for unattended approvals. Work package AK-P.1 of the
AgentKit Target Architecture, revision 3 (consolidation C2, principle
AK-PR4, decision log AK-D3). Builds on ADR 0016 (durable sessions), ADR
0019 (human approval, plan mode and receipts), ADR 0026 (execution owners),
ADR 0027 (governance as execution context) and ADR 0044 (shell command
analysis). Documentation only: no code changes with this ADR.

## Context

AgentKit decides "may this effect happen" in about fifteen places. Each
place has its own types and its own reading of "refused", "ask" and "no
opinion". The inventory below was taken on the base of this work package
(`claude/epic-knuth-kwgabf`, 40dac07) by searching `rust/crates` for the
type names the target document lists.

### Inventory

"Evaluator" names the C2 evaluator the type becomes (filesystem, command,
network, tool, delegation role) or says why it stays outside the
vocabulary. "Out" means the type is not an authority decision and keeps its
own shape.

| # | Type | Where | What it decides today | Shape today | Becomes |
|---|---|---|---|---|---|
| 1 | `ToolGuard`, `ToolGuardVerdict`, `ApprovalAsk` | `governance/src/guard.rs` | Port every tool guard implements: `is_visible` and `can_execute` per call | `Allowed` / `Refused(String)` / `AwaitingHuman(ApprovalAsk)` | The `Decision` type itself (decision 1); the trait becomes the evaluator port |
| 2 | Guard chain loop | `governance/src/staging.rs` (registry staging), `governance/src/staging/execution_recheck.rs` | Staging combines the chain: first `Refused` ends the call, every `AwaitingHuman` is collected into one card, a guard error or timeout is a refusal. The pre-dispatch recheck runs the chain again and refuses any ask that the answered card did not already contain | Two inline loops with different rules for an ask | The one combining rule (decision 2) |
| 3 | `permission::decide`, `PermissionDecision`, `role_ceiling_allows`, `ToolClass`, `CodingMode` | `core/src/permission.rs` | The mode × tool-class matrix and the role ceiling, shared by the coding guard and the JS guard | `Allowed` / `PlanApprovalRequired` / `ApprovalRequired` / `BlockedFinal(PlanMode \| ReadOnly)` | Tool evaluator; `CodingMode` is one consumer mode mapped into the ceiling (decision 3) |
| 4 | `CodingPermissionGuard` (wrapped by `CodingLaneGuard` in `runtime/src/lanes/coding.rs`) | `toolpacks-coding/src/guard.rs` | `coding` namespace: role ceiling, then mode matrix, then the ADR 0044 shell analyzer | `ToolGuardVerdict` with reason prefixes `approval_required:`, `plan_approval_required:` | Filesystem and command evaluators |
| 5 | `HighRiskCommandGuard` | `toolpacks-coding/src/command_policy.rs` | High-risk shell commands need a fresh approval in every mode, `full_auto` included | `AwaitingHuman` whose reason does not start with `approval_required:`, so no standing grant can cover it | Command evaluator; "fresh" becomes a typed obligation flag |
| 6 | `StandingApprovalPolicy` (coding implementation in `command_policy.rs`) | `governance/src/approval.rs` | Which approvals may be remembered, under which digest | `Option<(digest, label)>`; coverability is decided by `reason.starts_with("approval_required:")` | Obligation resolver: reads the typed obligation instead of the reason prefix |
| 7 | `JsToolGuard`, configured by `ExternalToolsPolicy` | `runtime/src/authority.rs`, `runtime/src/builder.rs` | JS-contributed tools judged by the same matrix as #3 | `ToolGuardVerdict` | Tool evaluator (same as #3, different metadata adapter) |
| 8 | `PlanApprovalPolicy`, `PlanAuthorization`; `BindingPlanPolicy` | `sessions/src/session/mod.rs`; `runtime/src/authority.rs` | Which mode an approved plan grants, with a veto | `String` mode / `Allowed` / `Denied(Option<String>)` | Obligation resolver for plan obligations; the granted mode is capped by the ceiling |
| 9 | `ToolWritePolicy`, `SessionWritePolicy`, `WritePolicyMode` (used by `PolicyGuard` in `governance/src/proposal_tool.rs`) | `governance/src/policy.rs` | Whether a staged write proposal auto-applies or waits for confirmation | `bool` | Tool evaluator for proposal writes: `Allow` or `RequireApproval` |
| 10 | `ProposalApplyGuard` | `governance/src/proposals.rs` | Authority and revision recheck before a proposal applies | `GovernanceResult<()>` plus an optional `DispatchFence` | Authority half returns `Decision`; the revision and fence checks stay enforcement |
| 11 | `SandboxPermissionGuard`, `SandboxMode` | `toolpacks-sandbox/src/guard.rs`, `toolpacks-sandbox/src/mode.rs` | `sandbox` namespace mode table; approvals for exports and for new network hosts | `ToolGuardVerdict` | Filesystem, command and network evaluators; `SandboxMode` is a second consumer mode mapped into the ceiling |
| 12 | `WebGuard`, `NetPolicy`, `NetDecision` | `toolpacks-web/src/guard.rs` | Per web tool: allow, ask or deny; unknown `net.*` capability takes the stricter of search and fetch | `Allow` / `Ask` / `Deny` with `stricter` | Network evaluator. Already the C2 shape and the C2 order |
| 13 | `SubagentRoleGuard` (wrapped by `SubagentLaneGuard` in `runtime/src/lanes/subagent.rs`), spawn-time intersection | `agents/src/subagents/guard.rs`, `agents/src/subagents/authority.rs`, `agents/src/subagents/snapshot.rs` | Child role ceilings, parent ∩ role tool sets, exclusive workspace leases | `ToolGuardVerdict`; intersection is computed per guard from the spawn snapshot | Delegation role evaluator; intersection moves into the ceiling (decision 4) |
| 14 | `MemoryLaneGuard`, `IntrospectionLaneGuard` | `runtime/src/lanes/memory.rs`, `runtime/src/lanes/introspection/mod.rs` | `memory_forget` always asks; another project's session is refused, another session of the same project asks | `ToolGuardVerdict` | Tool evaluators (small, migrate with #4) |
| 15 | `PermissionPromptPolicy` | `native/src/ports.rs` | How a vendor runtime treats its own permission prompts: none (deny), preapproved broker tools, or broker-hosted prompts | Launch-time enum | Owner capability declaration input (decision 5) |
| 16 | Broker `PermissionDecision`; `interaction::Decision` | `native-broker/src/permission.rs`; `native/src/interaction.rs` | The answer returned to the vendor's prompt tool; the human's answer to a pending interaction | `Allow { answers }` / `Deny { message }`; `Allow` / `Deny` / `Respond` | Stay: these are answers to an obligation, not policy decisions. The broker asks governance for a `Decision` before it answers |
| 17 | `CapabilityState` | `native/src/capability.rs` | Whether a vendor feature is qualified, capable or unsupported on a backend version | `Supported` / `Capable` / `Unsupported` | Basis of the owner's enforceable-capability declaration (decision 5) |

Outside the vocabulary (listed so later work packages do not pull them in):

- `DispatchGuard` (`core/src/dispatch.rs`) and its implementations
  `TaskDispatchGuard` (`engine/src/dispatch.rs`) and `ProviderRequestGuard`
  (`chat/src/chat/hooks.rs`): lease fencing and liveness preflight. They
  answer "is this attempt still the owner", not "is this effect allowed".
- `AdmissionGate` (`engine/src/runner.rs`), `AdmissionVerdict` /
  `AdmissionDecision` (`native/src/admission.rs`, ADR 0043) and
  `SubagentTokenGate` (`agents/src/subagents/budget.rs`): scheduling,
  quota and budget. They defer or fail work for capacity reasons, never for
  authority.
- `NetworkDecision` and `RequestDecision` (`workspaces/src/service/types.rs`,
  `workspaces/src/network.rs`): the owner's answer to a pending network
  request, and the grant it writes. They are obligation answers, like #16.
- Enforcement mechanisms: the SSRF guard (`toolpacks-web/src/fetch/ssrf.rs`
  over `kernel::is_blocked`), the egress proxy (`egress`, ADR 0039), the
  Seatbelt profile (`toolpacks-coding/src/sandbox.rs`) and the container
  backends. AK-PR4 keeps them as they are.

### What is wrong with it

1. **The combining rule exists but is not a type.** `staging.rs` already
   does "refusal wins, approvals accumulate, otherwise allowed", and the
   `ToolGuardVerdict` doc comment states it. `execution_recheck.rs` has its
   own loop, which also lets a refusal win but treats an ask as satisfied
   only if the answered card held an identical one.
   `NetDecision::stricter` has a third copy with its own severity
   order. Nothing tests that the copies agree.
2. **Obligations are strings.** Whether an approval may be remembered
   depends on the reason text starting with `approval_required:`
   (`command_policy.rs`, `StandingApprovalPolicy` implementation). A plan
   approval is recognised by tool name. High-risk "fresh approval" is
   encoded by *not* using a prefix. A refusal's discriminant is a `String`,
   which the crate rules forbid for public error types.
3. **Ceilings are re-derived per guard.** The coding role ceiling lives in
   `core::permission`, the subagent role ceiling and parent intersection in
   `agents`, the sandbox mode table in `toolpacks-sandbox`, the web policy
   in `toolpacks-web`. A consumer that wants "this run may read but not
   write or reach the network" sets three or four unrelated knobs and has no
   single answer to "what may this run do".
4. **Vendor owners have no eligibility check.** A native owner launches
   with `PermissionPromptPolicy::None` or a broker policy chosen per
   profile, but nothing compares what the consumer wanted to forbid with
   what the vendor runtime can actually be stopped from doing.
5. **Unattended approvals have two outcomes.** On the model loop an
   approval parks the task (`TaskStatus::WaitingApproval`, durable,
   non-terminal, no execution slot). On a native plain-Chat owner,
   `PermissionPromptPolicy::None` denies whatever would prompt. Neither is
   chosen by the run's policy.

## Decision

### 1. One decision type

Governance (layer 3) defines:

```rust
pub enum Decision {
    Allow,
    Deny(Denial),
    RequireApproval(Obligation),
}

pub struct Denial {
    pub reason: DenyReason,      // enum: the discriminant
    pub message: String,         // model-facing text, byte-stable per surface
}

pub struct Obligation {
    pub kind: ObligationKind,    // PerCall | Plan | NetworkGrant | Export | Uncertainty
    pub coverable: bool,         // may a standing grant satisfy it (false = fresh)
    pub ask: ApprovalAsk,        // reason, preview, requested mode, generation
}
```

`DenyReason` is an enum (role ceiling, plan mode, read-only, outside the
ceiling, outside resource scope, network not granted, guard fault,
unattended, …). The message stays a `String` and carries the exact words
the surfaces emit today, so model-visible text and receipts do not change.
`ToolGuardVerdict` becomes this type; `Refused` maps to `Deny`,
`AwaitingHuman` to `RequireApproval`. There is no `Abstain`: an evaluator
outside its domain returns `Allow`, which is the identity of the combining
rule, and the ceiling evaluator (decision 3) always gives an opinion, so
"everyone abstained" never means "unconstrained".

The answer types stay separate: broker `PermissionDecision`,
`interaction::Decision` and the workspace `RequestDecision` record what a
human said about an obligation. They are not policy decisions.

### 2. One combining rule

`combine(decisions)`:

1. Any `Deny` wins. The first denial in evaluator order is reported; a
   denial is final and no approval can reopen it.
2. Otherwise, any `RequireApproval` wins. All obligations are kept, in
   evaluator order, and shown on one card; one answer satisfies all of
   them (today's `staging.rs` behaviour). The merged obligation is coverable
   only if every part is coverable.
3. Otherwise `Allow`.

An evaluator error or timeout is `Deny(GuardFault)` (fail closed, as today).
The rule is the same at visibility, at staging, at the execution recheck
and in the broker. At the recheck, an obligation counts as satisfied only if
the answered card held an identical one (today's behaviour); any other
obligation there becomes a denial, because the answer cannot cover it. `NetDecision::stricter` and the two staging loops are
replaced by it. AK-P.2 adds a property test: `Deny` dominates under any
order and grouping; `combine` is associative, commutative up to obligation
order, and `Allow` is its identity.

### 3. One capability ceiling per run

A `CapabilityCeiling` says, per capability class, the most a run may do:

- classes: filesystem read, filesystem write, command execution, network
  (search, fetch, sandbox egress), delegation (spawn, role set), memory
  mutation, and cross-session introspection;
- per class a level: `Allow`, `Ask` or `Deny` (the same order as
  `Decision`);
- resource scope: workspace roots, network hosts and ports, the delegable
  role set.

The consumer maps its product modes into a ceiling. The mapping table is
the consumer's (AK-PR6); AgentKit ships no product names. `CodingMode` and
`SandboxMode` stay as the inputs today's guards read, but each is bounded
by the ceiling: the ceiling evaluator runs in every chain, and a mode or an
approved plan can narrow below the ceiling but never lift above it. A plan
approval's granted mode (#8) is capped by the ceiling.

AgentKit intersects ceilings, it never widens them:

- **Delegation.** A child's ceiling is the pointwise stricter of the
  parent's ceiling and the role's ceiling; scopes intersect. This replaces
  the per-guard intersection in `agents/src/subagents/authority.rs` and the
  spawn snapshot read in `SubagentRoleGuard`. A config edit can still
  narrow a live child and never widen it.
- **Resource scope.** A run's ceiling is intersected with the scope of the
  resource it acts on (workspace roots, granted hosts).

The ceiling is resolved once at admission and frozen with its provenance
(which input set each value) in the run's resolved record (AK-PR5). Nothing
re-resolves it mid-run. A human approval satisfies an obligation inside the
ceiling; it never changes the ceiling.

### 4. Evaluators, not guards

Each existing guard becomes a small evaluator that returns a `Decision` for
its domain: filesystem, command, network, tool, delegation role. The
inventory's last column gives each type's target. Enforcement stays where
it is (AK-PR4): the SSRF guard, the egress proxy, Seatbelt and the
container backends keep their mechanisms. Each declares which capability
classes it enforces, so the policy conformance suite can check that a
ceiling `Deny` has an enforcement point behind it.

### 5. Owner capability declaration and eligibility

Each execution owner (ADR 0026) declares which capability classes it can
enforce for a given profile:

- The model loop (`core`, `chat`) enforces every class: every tool call
  passes the governance chain at dispatch.
- A vendor runtime (`native`, `native-exec`, `native-broker`, `claude`)
  enforces only what reaches AgentKit: broker-governed calls, plus what the
  launch profile pins (`--tools ""`, `--setting-sources ""`,
  `--strict-mcp-config`, the `PermissionPromptPolicy`). The declaration is
  per backend version and builds on `CapabilityState`: a class counts as
  enforceable only when it is `Supported` or `Capable` there.

At admission, an owner that cannot enforce a class the ceiling restricts
(`Deny` or `Ask`) is **ineligible** for that run. Admission refuses with a
typed error; it does not silently relax the ceiling and does not fall back
to another owner unless the consumer asked for one. The capability class
vocabulary lives in `kernel` (layer 1), so `native` (layer 2) can declare
against it without depending on governance; `runtime` (layer 5) runs the
check, because only it sees both the ceiling and the owner. `native`
depends on no AgentKit crate today, so AK-P.4 adds the inward edge
`native` → `kernel`. That edge is allowed by `LAYERS` and ADR 0025 ("depends
on nothing above it"), so this needs no layer rule change.

### 6. Unattended approvals (owner decision)

A run may require an approval when nobody is present (background work,
scheduled runs, delegated children whose parent is unattended). The
outcome must be defined by the ceiling, not by the owner that happens to
run the turn. Two options:

- **A. Durable pending decision.** The obligation is stored as a pending
  request; the task parks (`WaitingApproval` on the model loop, a pending
  interaction on a native owner) and resumes when someone answers. Nothing
  is lost, and a consumer with an inbox can surface it. Costs: a run can
  wait indefinitely; parked children keep their lanes; a native owner must
  be able to park, which plain Chat today cannot (it denies).
- **B. Typed denial.** The evaluator chain's `RequireApproval` becomes
  `Deny(Unattended)` with a stable code. The run continues or ends on a
  refusal the model sees, deterministically. Costs: work that a human would
  have approved is not done; the consumer must re-run it attended.

The ceiling carries the choice explicitly (`on_unattended_approval`), so
both stay available per run. **Recommendation: B as the default** when the
consumer does not set it. It fails closed, it matches what native plain
Chat already does (`PermissionPromptPolicy::None`), and it cannot leave a
silent backlog of parked runs. A consumer that has an approval surface sets
A for the runs that surface covers.

**Decision (owner, 2026-12-10): B is the default.** This settles the
target document's unresolved question "Which unattended-approval default".
The denial carries its own stable code (named with AK-P.3), so a
consumer can tell it from a policy refusal and offer an attended re-run.
A consumer opts into A per run through `on_unattended_approval`; AgentKit
never selects A on its own.

## Migration order

Each step follows DLV-5: it routes at least one existing caller through the
new mechanism, removes the type it replaces and lists the callers that
remain.

| WP | Change | Inventory rows | Done when |
|---|---|---|---|
| AK-P.2 | `Decision`, `Denial`, `Obligation`, `combine` in governance; `ToolGuardVerdict` becomes `Decision`; both staging loops call `combine` | 1, 2 | Property test: deny dominates under any order |
| AK-P.3 | `CapabilityCeiling` and its intersection; delegation intersects ceilings; `SubagentRoleGuard` becomes the delegation evaluator | 13 | Existing delegation tests pass unchanged |
| AK-P.4 | Capability class vocabulary in kernel; owners declare enforceable classes; admission refuses an ineligible owner | 15, 17 | Test: the Claude owner is refused for a ceiling it cannot enforce |
| AK-P.5 | One guard per PR: web, sandbox, coding permission (with JS guard and the matrix), high-risk command (typed `coverable`, `StandingApprovalPolicy` reads it), plan approval; then memory, introspection, write policy, proposal apply | 3–12, 14 | Each returns `Decision`; behaviour fixtures unchanged |

The unattended outcome (decision 6) lands with AK-P.3, where the ceiling
type is introduced, with typed denial (B) as the default.

## Consequences

- One answer to "what may this run do": the frozen ceiling. One answer to
  "why was this call refused or asked": the combined `Decision`, with a
  typed reason.
- Standing approval coverage, fresh approvals and plan approvals stop
  depending on reason prefixes and tool names.
- The wire does not change. Model-visible refusal text, approval card
  content and receipt shapes stay byte-stable; the fixture corpus and the
  existing guard tests are the check. If a later step needs a new
  `run.warning` code or error code (for example for `Deny(Unattended)` or
  an ineligible owner), it is added in that step with its row in
  `docs/contracts.md`.
- Consumers gain one obligation: map their modes into a ceiling. Until they
  do, AK-P.3 derives a ceiling from the current inputs (`CodingMode`,
  `SandboxMode`, `NetPolicy`, subagent roles) so behaviour does not change.
- Native owners may be refused at admission for runs they used to accept.
  That is the intent: before, such runs ran with less enforcement than the
  consumer asked for.
- `docs/architecture.md` changes when AK-P.2 adds the types to governance,
  not with this ADR: nothing moves here.
