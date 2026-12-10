# Claude Code native backend for OneMind features

| Field | Value |
|---|---|
| Status | **Proposed**; owner decisions O-01…O-10 recorded 2026-12-03 (§20). Hardened revision of the 2026-12-03 draft "OneMind × AgentKit — Claude Code Native Backend" (v1.0). |
| Revision | 2.0 (2026-12-03) |
| Decision record | [ADR 0043](../adr/0043-claude-code-native-backend-all-features.md) (proposed). Builds on [ADR 0025](../adr/0025-claude-code-native-backend-contracts.md). |
| Repositories | AgentKit (backend, transport, governance), OneMind (product, UI, feature routing) |
| Work tracking | Plane `AGENTKIT` and `ONEMIND`. Plane was not consulted for this revision (connector not authorized); reconcile with AGENTKIT-107…118 and ONEMIND-336/346 before adoption. |
| Release constraint | Every subscription-backed mode is gated per feature class on `LEGAL-01` (§4.1). This includes the Chat path that already exists. |

Normative terms: **MUST** is required, **SHOULD** is the default unless a documented exception applies, **MAY** is optional. Statements marked **Current** describe code verified on 2026-12-03. Everything else is target behaviour. Rust and TypeScript snippets are conceptual unless they cite a file.

## 0. What changed from the v1.0 draft

| # | v1.0 position | Revision | Evidence |
|---|---|---|---|
| H-01 | Interactive approvals likely need the TypeScript Agent SDK (§6.2, R-02 blocking) | CLI-first. The CLI documents a permission host for print mode (`--permission-prompts host` plus `--permission-prompt-tool mcp__<server>__<tool>`). AgentKit's broker already parks MCP calls for human approval. The SDK worker is a fallback only, behind its own ADR. | `claude --help` 2.1.335; CLI reference; `native-broker/src/lib.rs:1130` |
| H-02 | SDK worker as an internal detail | It contradicts ADR 0025 §1 ("no JS/Python inference runtime exists"). Adopting it needs an ADR that amends 0025. | ADR 0025 |
| H-03 | `LEGAL-01` blocks a future public release | Subscription Chat is already wired with `AuthExpectation::SubscriptionLogin`. The gate covers existing code and is split by feature class. | OneMind `native_chat/service.rs:626,644` |
| H-04 | `claude_api_key` and `cloud_provider` modes as separate connections | The transport strips all `ANTHROPIC_*` and `CLAUDE_CODE_*` variables and the pinned settings file is `{}`, so the CLI has no API-key path. API-billed Claude for Chat and generation already exists through OneMind's Anthropic HTTP provider. Only `Coding` needs a CLI credential path, and its mechanism is an open decision (§4.3, O-10). | `claude/src/transport.rs:48`, `launch.rs` `write_per_run_files`, OneMind `providers/anthropic/` |
| H-05 | Coding loads "trusted project instructions and skills" | Project settings can set `apiKeyHelper`, `env`, `hooks`, permissions and MCP. `apiKeyHelper` outranks subscription OAuth, so a repository can switch billing. The project setting source stays off; policy is injected through the pinned settings file (§8.5). | Settings reference (scope "Any file"); authentication precedence |
| H-06 | Approval request carries vendor identities | The SDK documents no request ID for `canUseTool`. AgentKit mints `approval_id` and correlates it with the stream's `tool_use` id and an argument digest (§8.2). | Agent SDK permissions page |
| H-07 | Coding `cwd` is the granted folder | Correct, but the vendor session store is keyed by `cwd`. OneMind sessions appear in the user's own `claude --resume`, the writer lease cannot exclude the user's terminal `claude`, and moving the folder breaks exact resume (§8.3). | `launch.rs` cwd comment |
| H-08 | Profiles: plain, governed, coding, autonomous, artifact, research | Adds `generation` (one-shot, tool-free, optional JSON schema), the adapter for Writer, Pages, Brainstorming, mail triage and memory capture. Artifact folds into `generation`; research folds into `governed_chat`. | OneMind feature inventory (§12.1) |
| H-09 | No quota model | One subscription limit serves interactive and background work. Adds a per-connection admission scheduler (§15). | — |
| H-10 | "All features" | Some features cannot run on this backend (OneMind Agent's own loop, Advisor, embeddings). The matrix in §12.1 states this. | §12.1 |
| H-11 | `claude auth status` as auth evidence | `--json` exposes `authMethod`, `apiProvider` and `subscriptionType`, but only `--text` is documented. These are version-qualified evidence. The run's own init frame must confirm the auth source (§4.4). | `claude auth status --json` 2.1.335 |
| H-12 | — | OneMind Guide has a `native-claude` route launched through its own helper process. It must be verified against D-01 (§3.3). | OneMind `src-tauri/src/guide/process.rs`, `native_profiles.rs` |
| H-13 | — | `docs/qualification/AGENTKIT-118-evidence.md` §4 says the launch plan pins `--permission-mode default` and `--permission-prompt-tool`. That does not match the current code, which pins `--permission-prompts none` and preapproved `--allowedTools`. No commit records why. This spec follows the code; the evidence file is left unchanged as a dated record. | `launch.rs:70-130`; `git log -S` finds only `b80b9976` |
| H-14 | Coding loads skills | The base argv pins `--disable-slash-commands`, which disables all skills and commands. Spikes Q-06/Q-11: project skills need the `project` source, which runs project hooks, and no source loads CLAUDE.md in print mode; AgentKit delivers CLAUDE.md (§8.5) and v1 has no project skills. | `claude --help` 2.1.335; spikes 2026-12-03 |
| H-15 | Approvals owned by AgentKit governance | The durable human-approval decision is made by OneMind's `BrokerAuthority` implementation (interaction ledger). AgentKit's broker enforces mechanical bounds. The permission prompt tool follows the same split. | AgentKit `native-broker/src/lib.rs:93`; OneMind `native_chat/broker.rs:390` |

## 1. Purpose and honest scope

A OneMind user who already signs in to Claude Code on their Mac SHOULD be able to select **Claude (local Claude Code)** in every OneMind feature where an agent-shaped backend fits. OneMind keeps its own UI, persistence, workflows and authorization controls.

Claude Code is an agent process with its own loop, context management, tools and limits. It is not a raw Messages API, and AgentKit MUST NOT present it as one. Consequences:

- Features that need a model *inside AgentKit's own loop* (OneMind Agent in Code Space, the Advisor consult, AgentKit chat with the full `ToolRegistry`) cannot use the subscription as a plain model. Users get the Claude agent as a separate choice, not "OneMind Agent on Claude".
- Features that only need text or JSON out of a prompt (Writer, Pages, Brainstorming, mail triage, memory capture) can use a one-shot `generation` profile. Each call costs a process start.
- Features that need other modalities (local embeddings, image generation, STT/TTS) are out of scope.

### 1.1 User stories

- **US-01** Select Claude without giving OneMind an API key, where the mode is permitted for that feature class.
- **US-02** Chat with Claude without granting file system or shell access.
- **US-03** Start a Code Space session in an explicit folder, review edits, approve commands under the chosen policy, and continue the same vendor session later.
- **US-04** Use Claude for writing and structured tasks (Writer, Pages, Brainstorming, triage) with the same connection.
- **US-05** Run an autonomous task with visible authority, scope, status and limits.
- **US-06** Stop a run, quit, reopen, and review results without re-execution.
- **US-07** When Claude is unavailable, unauthenticated, rate-limited, unpermitted or unsupported for a feature, see why. OneMind never silently uses another provider or billing route.
- **US-08** Choose an API-billed Claude connection explicitly, with a visible billing identity.
- **US-09** Background features never exhaust the subscription limit needed for interactive work without the user's consent.

### 1.2 Success criteria

One AgentKit `claude-code` backend serves Chat, Code Space and at least one `generation` feature. Existing Chat behaviour is unchanged, except that public builds may gate it under `LEGAL-01a` (O-05). A packaged macOS Code Space session passes end-to-end. Each subscription-backed feature class has a recorded `LEGAL-01` outcome. Mocked tests alone are not release readiness.

## 2. Decisions and boundaries

### 2.1 Accepted direction

- **D-01** AgentKit owns every Claude Code process. OneMind MUST NOT run its own Claude CLI manager, SDK wrapper or Claude agent loop. Existing exceptions are tracked (H-12).
- **D-02** Claude Code owns its agent loop, context, built-in tools and subagents. AgentKit never wraps it in another model/tool loop.
- **D-03** One logical backend `claude-code` with capability-scoped profiles.
- **D-04** Bring-your-own subscription is the product goal, not a claim that Anthropic has authorized it.
- **D-05** The existing Rust CLI driver is the baseline transport.

### 2.2 Decisions (ADR 0043)

| ID | Proposal | Status |
|---|---|---|
| P-01 | Two permission-host tracks in parallel: an Agent SDK worker prototype and the CLI prompt-tool spikes (Q-01…Q-04). The production transport is chosen at M0 exit on the criteria in §6.3 | Decided (O-01) |
| P-02 | New profiles `Coding` and `Generation`; existing `PlainChat` and `OwnedMcpChat` unchanged | Proposed |
| P-03 | The `project` and `local` setting sources are never loaded; hooks, deny rules and permissions arrive only through the pinned `--settings` file. No project hooks or MCP in v1 | Decided (O-03); Q-06: no setting source loads CLAUDE.md in print mode, so AgentKit delivers it (§8.5) |
| P-04 | The auth source is verified twice: at preflight and from the run's init frame | Proposed; Q-05 passed in a clean environment |
| P-05 | API-billed Claude uses OneMind's existing Anthropic HTTP provider for Chat and generation. A CLI credential path exists only for `Coding`, through an explicit connection, never the ambient environment | Decided (O-10): `Coding` is subscription-only in v1; no CLI credential path |
| P-06 | Per-connection admission scheduler with interactive priority and a background budget; background classes off by default, opt-in per feature | Decided (O-04) |

### 2.3 Out of scope

Third-party login flows; reading, copying or proxying OAuth or session tokens; an OpenAI- or Anthropic-compatible API proxy over the CLI; reimplementing the Claude agent loop; remote or multi-tenant Claude hosting; credential pooling; image, audio or embedding generation; unrestricted unattended execution; `--bare` for subscription modes.

## 3. Current baseline (verified 2026-12-03)

### 3.1 AgentKit — current

| Area | Source | Fact |
|---|---|---|
| Profiles | `rust/crates/native/src/target.rs:78` | `NativeProfile { PlainChat, OwnedMcpChat, Generation }`; bare mode unrepresentable. `Generation` added by the first M1 slice (uncommitted at time of writing): argv `--safe-mode`, `--tools ""`, `--disallowedTools mcp__*`, `--no-session-persistence`, `--max-turns 1`, optional `--json-schema`; refuses MCP, resume and fork; `generation` is `Capable` from CLI 2.1.335 (`GENERATION_FLOOR`), never `Supported` without recorded live qualification; `json-schema-output` is `Capable` from 2.1.336 (`JSON_SCHEMA_FLOOR`, spike Q-08); the result text carries the JSON object, pinned by `tests/live_fixture_replay_2_1_336.rs`. The run keeps a pre-assigned `--session-id` for lineage and audit (Q-12); the driver refuses resume and fork |
| Auth expectation | `target.rs:89` | `SubscriptionLogin`, `ApiAuth`, `AsConfigured` |
| Target schema | `target.rs:18` | `EXECUTION_TARGET_SCHEMA_VERSION = 1`, `deny_unknown_fields` |
| Launch argv | `rust/crates/claude/src/launch.rs:70-230` | `-p`, stream-json in/out, `--setting-sources ""`, `--strict-mcp-config`, `--tools ""`, `--permission-prompts none`, pinned `--settings`; plain adds `--safe-mode` and `--disallowedTools mcp__*`; MCP adds `--allowedTools <broker names>`; `--session-id` for fresh, `--resume` for exact, `--resume --fork-session` for fork; `--max-turns` |
| Working directory | `launch.rs` | Stable `<run_root>/cwd` so the vendor's cwd-keyed session store supports exact resume |
| Credential scrub | `claude/src/transport.rs:48` | Strips `ANTHROPIC_*`, `CLAUDE_CODE_*`, AWS, Google and Azure credential variables from every spawn and probe |
| Process group | `transport.rs` | Own process group; interrupted-turn resume variable removed |
| Preflight | `claude/src/backend.rs:55-190` | Executable pinning and replacement check, qualified version floor, admitted-version match, auth expectation match, managed policy conflict refusal |
| Capability refusal | `native/src/capability.rs:219` | `native-coding-tools`, `live-permission-prompt`, `deferred-tools` refused |
| Protocol | `claude/src/protocol.rs` | Parses `system/init`, deltas, tool frames, `rate_limit_event`, terminal `result` with `permission_denials`; does not read the init frame's auth source |
| Broker | `rust/crates/native-broker/src/lib.rs` | Governed MCP server; parks a call for human approval within the authorize budget (360 s) |
| Decision record | `docs/adr/0025-…` | Chat-only native backend; no JS/Python inference runtime |

### 3.2 OneMind — current

| Area | Source | Fact |
|---|---|---|
| Native Chat opt-in | `onemind-backend/src/agentkit_engine.rs:1032-1050` | `onemindClaudeNative` turn metadata skips the HTTP provider snapshot |
| Native Chat gates | `agentkit_engine.rs:1474-1530`, `native_chat/service.rs:51-73` | Wrong channel, lane missing, settings off, model not in `qualified_models()`, ledger qualification |
| Native Chat target | `native_chat/service.rs:219-225, 619-646` | Empty `tool_allowlist` gives `PlainChat`, otherwise `OwnedMcpChat`; `AuthExpectation::SubscriptionLogin` |
| Governed catalog | `native_chat/tools.rs:49` | Only `note_search`, `note_read` |
| Code Claude agent | `services/modules/code/service.rs:286,307,625`; `application.rs:53,296-305` | `CODE_AGENT_RETIRED` on create, seed, patch, start, resume, follow-up, steer |
| Code UI | `src-react/src/features/code/ui/code-api.ts:175-218` | `SELECTABLE_AGENT_TYPES = ["agentkit"]` |
| Generation | `generation.rs:552-624` | Writer, Pages, Brainstorming use tool-free `run_chat` |
| Mail triage | `mail/triage/inference.rs:57-150` | Tool-free `stream_chat`; JSON requested by prompt and parsed from text; host-triggered only |
| Memory capture | `agentkit_engine/memory/capture.rs:175-343` | Background extraction after settled tasks |
| Guide | `services/guide_routes/llm.rs:232-265`; `src-tauri/src/guide/` | API route with PNG input; routes `native-claude`, `native-codex`, `native-mlx` through a helper process |

### 3.3 Drift and open verification

- H-12: confirm whether the Guide helper launches `claude` itself. If it does, it breaks D-01 and MUST move under AgentKit or be removed.
- H-13: the AGENTKIT-118 evidence describes an earlier launch plan. Do not cite it as current.
- Old Claude Code lane documents in OneMind are migration evidence only.

## 4. Policy, authentication and release gates

### 4.1 `LEGAL-01`, split by feature class

Anthropic's documents, read together:

- The legal and compliance page prohibits third-party developers from offering Claude.ai login in their own apps and from routing requests through Free, Pro, Max or Ultra credentials. Sign-in must complete through Anthropic's own flow.
- The same page says this does not stop an end user from signing in to the **unmodified** Claude Code binary with their own subscription. Products that offer Claude Code fall under the Commercial Terms unless agreed otherwise: the binary is unmodified, built-in auth methods are not removed or restricted, usage is not paid for, resold or intermediated, and end users authenticate with their own credentials.
- The Agent SDK overview says that, unless previously approved, third-party developers may not offer claude.ai login *or rate limits* for their products.
- Questions about permitted authentication go to Anthropic sales.

Using a subscription's limits for features that are not coding-agent work (writing, triage, memory) is closer to "offering rate limits for a product" than running Claude Code as a coding agent. The gate is therefore split. This spec does not rule on any class.

| Gate | Feature class | Examples | Status |
|---|---|---|---|
| `LEGAL-01a` | Chat through the unmodified binary | Existing native Chat | **Open, and code already exists** |
| `LEGAL-01b` | Coding agent | Code Space | Open |
| `LEGAL-01c` | Bounded agent tasks | Autonomous tasks, governed tools | Open |
| `LEGAL-01d` | Generation as a general LLM | Writer, Pages, Brainstorming, triage, memory capture | Open, highest risk |

Rules:

- Each subscription-backed feature MUST be checked against its class gate before admission (`NATIVE_SUBSCRIPTION_MODE_NOT_AUTHORIZED`). A UI notice is not enough. Release policy belongs to the product, so OneMind enforces the gate at its feature admission; AgentKit records the feature class in the frozen target for audit but holds no release policy. Where exactly the check lives is O-05.
- A release build MUST NOT enable a class whose gate is open. Development builds MAY enable it for the owner's own machine.
- If `LEGAL-01a` is refused, the existing subscription Chat path is disabled for public builds. User history and the API-key alternative are preserved.
- The CLI flags, a valid sign-in or observed subscription billing are not authorization. No class is routed through another process to avoid its gate.
- Evidence and conditions are recorded in Plane and linked from here.

### 4.2 Authentication modes

| Mode | Product rule |
|---|---|
| `claude_subscription` | Allowed per feature class only after its `LEGAL-01` gate. Credentials stay inside the CLI. |
| `claude_api_key` | Separate connection; billing identity shown; key delivered as in §4.3 |
| `cloud_provider` | Separate connection (Bedrock, Vertex, Foundry) with its own credentials and billing identity |
| `unavailable` | No execution, no fallback |

Credential rules:

- OneMind and AgentKit MUST NOT collect passwords, read or export OAuth tokens or keychain entries, mint logins, or reuse another account.
- They MAY run official status commands (`claude auth status`) with no secret persisted.
- They MUST NOT modify the binary or disable built-in auth methods.
- No credential-based fallback. Switching to an API-billed connection is an explicit user action.
- Secrets never enter transcripts, IPC payloads, logs or analytics.

### 4.3 Credential delivery for non-subscription modes (P-05)

**Current**: every ambient credential variable is stripped and nothing is injected, so only the CLI's stored sign-in works. `write_per_run_files` and the `backend.rs` header state that no credential material is ever written. That invariant stays for every profile except where O-10 explicitly changes it.

Target:

- `Chat` and `Generation` features that want API billing use OneMind's existing Anthropic HTTP provider (`providers/anthropic/`). They do not need the CLI.
- `Coding` is subscription-only in v1 (O-10). If API-billed `Coding` is added later, candidate mechanisms are: (a) a pinned `apiKeyHelper` that calls an AgentKit-owned binary which reads the OS keychain at call time, so nothing is written to disk; (b) post-scrub injection of the key variable into the child environment only. Writing the key to a per-run file is rejected because it breaks the invariant above.
- A `cloud_provider` connection injects only the documented variables for that provider after the scrub, from the connection record.
- Injected keys are part of `config_identity` by *name*, never by value. Keys never go into argv.
- `claude_subscription` injects nothing. The existing scrub stays.

### 4.4 Auth evidence (P-04)

- **Preflight**: `claude auth status --json`. In 2.1.335 it returns `loggedIn`, `authMethod` (e.g. `claude.ai`), `apiProvider` (e.g. `firstParty`), `subscriptionType` and `loginExpiresAt`. Only `--text` is documented. The parser MUST be version-qualified, treat missing fields as `Unknown` and fail closed for a `SubscriptionLogin` expectation.
- **Run**: the `system/init` frame's `apiKeySource` MUST be `none` for `claude_subscription`. Any other value ends the turn before any tool executes (implemented: `NativeEvent::Init.observed_auth`, failure class `auth_mode_mismatch`, process quarantined; an unrecognized `apiKeySource` value counts as a mismatch; a version that omits the field is checked at preflight only). Only the subscription expectation is enforced from init: what a stored API login reports was never observed, so `ApiAuth` targets record the value without refusing. Spike Q-05 (clean environment) showed the field names the serving credential: an invalid env key reported `ANTHROPIC_API_KEY` and the turn failed ("Invalid API key", `subtype: success` with `is_error: true`, exit 1). A first pass that inherited a desktop session's environment suggested otherwise; that result is discarded. The field is only as trustworthy as the environment, so the setting-source lockdown (§8.5) and the environment scrub (which also removes host-session markers such as `CLAUDECODE` and `CLAUDE_AGENT_SDK_*`) remain the primary controls. An invalid `apiKeyHelper` key took 247 s to fail, so preflight must not rely on a run failing fast.
- Sign-in proves neither model entitlement, quota, nor zero extra charge.

### 4.5 `--bare`

`--bare` never reads OAuth or the keychain. It is unusable for subscription modes and stays unrepresentable there. API-key `generation` runs MAY use it later, as a separate qualified profile.

### 4.6 Branding and disclosure

Use neutral wording ("Claude (local Claude Code)"). No Anthropic logos without permission, no claim of sponsorship, unlimited use or zero cost. The UI MUST say that usage is counted and limited by Anthropic, may incur extra charges depending on the plan, and that prompts, code and tool output go to Anthropic.

## 5. Architecture and ownership

```mermaid
flowchart TB
  subgraph OneMind
    CHAT[Chat] & CODE[Code Space] & GEN[Writer / Pages / Brainstorming / Triage / Memory] & AUTO[Autonomous] --> ROUTER[Feature backend router]
  end
  ROUTER --> API[AgentKit native execution contract]
  subgraph AgentKit
    API --> SCHED[Per-connection admission scheduler]
    SCHED --> ADMIT[Capability, policy, LEGAL gate admission]
    ADMIT --> DRV[agentkit-claude CLI driver]
    ADMIT --> GOV[Governance: grants, approvals, receipts]
    DRV --> SUP[Process supervision]
    GOV --> BROKER[native-broker MCP: governed tools + permission prompt tool]
  end
  DRV --> BIN[Unmodified claude binary]
  BIN <--> BROKER
  BIN --> SVC[Anthropic, under the user's connection]
```

- **AgentKit owns**: backend identity and capability discovery; launch, structured I/O, process groups, cancellation, cleanup; admission, frozen targets, revalidation; the broker and its mechanical bounds (the human decision is made by the consumer's `BrokerAuthority`); sessions, attempts, durable terminal state, replayable events; the per-connection scheduler; a versioned Rust API.
- **OneMind owns**: provider selection per feature, connection status and disclosure; workspace grants; product objects (chats, Code sessions, documents, triage records); approval and question UI; diff review; schema validation of feature output; persistence of product projections.
- **Claude Code owns**: its loop, context, compaction, built-in tools, subagents, vendor sessions and authentication.

## 6. Transport

### 6.1 One backend; transport chosen at M0 exit

`backend_id = "claude-code"`. The CLI subprocess driver is the only transport. A running session never changes transport.

### 6.2 Permission host over the CLI (P-01)

| Flag | Role |
|---|---|
| `--permission-prompts host` | Prompts go to the SDK host or the `--permission-prompt-tool` tool instead of being denied |
| `--permission-prompt-tool mcp__agentkit__permission_prompt` | A broker tool answers each prompt. AgentKit's broker enforces bounds; the consumer's `BrokerAuthority` (OneMind's interaction ledger) makes the human decision, as for governed tools today |
| `--permission-mode <mode>` | Chosen from the OneMind intent (§8.1) |

Implementation (2026-12-04, uncommitted; live-checked with the Coding profile): `AttemptBroker::start_with_options` with `BrokerOptions { permission_prompt: true }` adds the `permission_prompt` tool to the broker's catalog and sets `McpEndpointSpec.permission_prompt_tool`. Each call mints an `approval_id` bound to the `tool_use_id`, parks under the approval-wait accounting with `authorize_timeout_ms`, and asks `BrokerAuthority::decide_permission` (default: deny with `permission_host_unavailable`). Replays of a decided `tool_use_id` return the recorded answer; a different request under the same id, a timeout, a revoked attempt or a malformed request is a deny. Prompt calls do not count against the broker call quota. With the host on, an empty governed catalog is admitted. The `Coding` launch profile (§8.1) requires this tool on the broker's own server.

Documented limits: the prompt tool cannot approve an MCP tool marked as requiring user interaction (an `allow` becomes a deny, 2.1.199+). Startup waits up to `MCP_TIMEOUT` for the server.

Spike results for CLI 2.1.336 (2026-12-03) are in [`docs/qualification/ADR-0043-spikes-2026-12-03.md`](../qualification/ADR-0043-spikes-2026-12-03.md). All runs used a clean environment (`env -i` plus the driver's pinned variables). Summary: Q-01–Q-05, Q-07, Q-08, Q-12, Q-13 pass; Q-06 shows no setting source loads CLAUDE.md in print mode, and the `project` source runs project hooks and loads project skills (Q-11); Q-10 shows `acceptEdits` auto-approves filesystem shell commands and `plan` writes a plan file under `~/.claude/plans/`. Spikes are not qualification runs.

Questions (spikes need a signed-in CLI and spend tokens):

| ID | Question | Pass condition |
|---|---|---|
| Q-01 | Request and response format of the prompt tool, including invalid results | Documented or recorded shape; malformed answer is a deny |
| Q-02 | Is `AskUserQuestion` delivered to the prompt tool, and do answers return through `updatedInput` as with `canUseTool`? | Question round-trip in one turn |
| Q-03 | Which identifiers arrive with a prompt (tool use id, tool name, input)? | Enough to bind to a stream `tool_use` id |
| Q-04 | Does stop during a parked prompt cancel cleanly? | No tool runs after stop; process group gone |
| Q-05 | Does `system/init` expose the effective auth source? | Field present and correct for subscription, API key and helper |
| Q-06 | Does CLAUDE.md load with `--setting-sources ""` once `--safe-mode` is dropped? | Instructions observed in the session |
| Q-07 | Are image content blocks accepted on stream-json input? | Guide screenshot round-trip |
| Q-08 | Does `--json-schema` give a validated `structured_output` in `result`? | Schema-valid object or a refusal |
| Q-09 | Process start to first token for `generation` | Measured baseline; budget agreed |
| Q-10 | Exact behaviour of `--permission-mode` values `manual`, `acceptEdits`, `dontAsk`, `plan` in print mode with a prompt tool | Behaviour per mode recorded; §8.1 mapping confirmed or changed |
| Q-12 | Does the CLI accept `--session-id` together with `--no-session-persistence`, and is nothing written under `~/.claude/projects`? | Run succeeds; no session file |
| Q-13 | Does a prompt parked for longer than a minute still execute after `allow`? | Tool runs; turn completes with `MCP_TOOL_TIMEOUT` raised |
| Q-11 | Do skills load in print mode once `--disable-slash-commands` is dropped, and can the skill set be limited? | Loaded skills listed in the init frame |

### 6.3 SDK worker track (decided O-01: built in parallel with the CLI spikes)

The worker is prototyped in M0 alongside the CLI spikes. ADR 0043 amends ADR 0025 §1 to permit it as an AgentKit-owned subprocess; it is not an inference runtime, because Claude Code still runs the loop.

Two extra constraints apply to this track:

- The Agent SDK overview explicitly bars products built on the SDK from offering claude.ai login or rate limits unless approved. The `LEGAL-01` question MUST name the SDK route.
- The SDK bundles its own Claude binary. The worker MUST pass the user's installed, admitted executable (`pathToClaudeCodeExecutable`) and refuse to run the bundled one, so the "unmodified binary the user signed in to" property and executable pinning hold.

Selection at M0 exit, in order: (1) the route Anthropic permits; (2) passes Q-01…Q-04 (approval, question, identifiers, stop); (3) no new runtime if both pass; (4) packaging cost on a Finder-launched signed app. Constraints for the worker: spawned and owned by AgentKit's supervisor; one worker per active session; framed, versioned IPC bound to `session_id`, `turn_id`, `attempt_id`, `process_generation`; public SDK APIs only; SDK and CLI versions pinned and recorded; no access to OneMind's database or credentials. If neither route qualifies, interactive coding stays unavailable. Undocumented control protocols are never used.

### 6.4 Version qualification

AgentKit reports its version, driver version, transport, canonical executable path, CLI version, OS and architecture, and capabilities. A version floor is not qualification: each profile has recorded evidence per qualified CLI version. Unknown newer versions fail closed unless a forward-compatibility policy covers them.

Coding qualification run (2026-12-06): `qualify_the_coding_profile` in `rust/crates/native-broker/tests/live_claude_coding.rs` runs the product checks of the Coding profile in one process against one CLI version: ask mode with the write denied and allowed, shell routed to the host under `auto_edit` and `full_auto`, file tools allowed in the workspace under `full_auto`, and a read outside the workspace reaching the host. It is live and `#[ignore]`d. When every check passes and `AGENTKIT_QUALIFICATION_LEDGER` names a file, it appends a `QualificationRecord` with profile `coding` to that JSON array, after checking the loader admits it (`AGENTKIT_QUALIFICATION_SOURCE` overrides the source text). Consumers load the file with `ClaudeSupportMatrix::load_qualification_file`. An `all` record predates Coding, so a consumer should accept only an exact `coding` record for this profile.

## 7. Profiles

Profiles are new `NativeProfile` variants. This is an additive wire change. `EXECUTION_TARGET_SCHEMA_VERSION` stays 1: it is equality-checked at admission (`native/src/capability.rs:138`), so a bump would refuse every persisted Chat target and break resume. `config_identity` (`launch.rs:324`) hashes the profile and argv, not the schema version, so existing identities do not change. A build older than this change refuses a target with a new variant at deserialization; the store downgrade tests MUST cover that case. `PlainChat` and `OwnedMcpChat` keep their discriminants, wire names, argv and `config_identity`.

| Profile | Built-in tools | MCP | Permission prompts | Session | `cwd` | Setting sources |
|---|---|---|---|---|---|---|
| `PlainChat` (current) | none (`--tools ""`) | none, `mcp__*` denied | none | persistent | `<run_root>/cwd` | none, `--safe-mode` |
| `OwnedMcpChat` (current) | none | exactly the broker; preapproved names | none | persistent | `<run_root>/cwd` | none |
| `Coding` (new) | qualified set (`Read`, `Edit`, `Write`, `Glob`, `Grep`, `Bash`, …) | broker (prompt tool + granted tools) | host through broker | persistent | granted workspace | none; policy through pinned settings; no `--safe-mode` (it drops MCP servers, so the prompt tool is missing; live check 2026-12-04); keeps `--setting-sources ""`; CLAUDE.md delivered by AgentKit (§8.5); `--disable-slash-commands` stays unless built-in skills are wanted (Q-11) |
| `Generation` (new) | none | none | none | `--no-session-persistence` | `<run_root>/cwd` | none, `--safe-mode` |
| Autonomous (later) | per task grant | per task grant | none: anything that would prompt is denied | bounded | grant-scoped | none |

`Generation` details: one vendor turn (`--max-turns 1`), optional `--json-schema` from the feature, `--model` from the feature's setting, no saved vendor session, no resume. A pre-assigned `--session-id` is kept so the executor's lineage record stays on its tested path; the host MUST NOT resume it, and the driver refuses resume and fork for this profile. The feature validates the output again before accepting it.

### 7.1 Admission snapshot

Each run freezes: user and feature, profile, connection and auth mode, `LEGAL-01` gate result, model and effort, executable identity and version, capabilities, workspace grant and revision (coding), tool allow/deny/ask policy and its digest, pinned settings digest, session, turn, attempt, generation, idempotency key, limits. Identity and grants are re-checked before spawn and before each approval decision. Changed authority needs a new admission.

### 7.2 Capability status

The UI reads one status endpoint per connection:

```json
{
  "backendId": "claude-code",
  "installed": true,
  "cliVersion": "2.1.335",
  "qualified": false,
  "authenticated": true,
  "authMode": "claude_subscription",
  "authEvidence": "auth_status_json_v2_1",
  "profiles": {
    "plainChat": {"available": true},
    "coding": {"available": false, "blockers": ["legal_gate_open", "permission_host_unqualified"]},
    "generation": {"available": false, "blockers": ["legal_gate_open"]}
  },
  "quota": {"state": "unknown"},
  "modelEntitlementVerified": false,
  "subscriptionBillingGuaranteed": false
}
```

`authenticated` means a verified CLI sign-in only. No credentials or account identifiers appear in this payload.

## 8. Permissions, settings and workspace

### 8.1 Evaluation order and mode mapping

The documented order is: hooks, deny rules, ask rules, permission mode, allow rules, then the permission host. A hook `allow` does not skip deny or ask rules. Ask rules reach the host even under `bypassPermissions`. Therefore critical restrictions MUST be deny rules (`--disallowedTools` and pinned `permissions.deny`) or a pinned `PreToolUse` hook, never the host alone.

Mapping after spike Q-10 (CLI 2.1.336). `acceptEdits` auto-approves filesystem shell commands such as `ls` and `rm -f` in the workspace, so `auto_edit` pins an ask rule for `Bash`:

| OneMind intent | `--permission-mode` | Pinned rules | Host |
|---|---|---|---|
| `ask` | `manual` (default) | deny list; no allow rules for edit or shell | every edit and command |
| `auto_edit` | `acceptEdits` | deny list; pinned `permissions.ask: ["Bash"]` (verified to route every Bash call to the host) | shell only |
| `full_auto` | `default` with workspace-scoped allow rules (`Read(./**)`, `Edit(./**)`); never `Bash` | deny list; pinned `permissions.ask: ["Bash"]` | every shell command and any file work outside the workspace (live check 2026-12-04). `dontAsk` is not used: it denies `ask` rules without reaching the host |
| `plan` | `plan` | deny list | transition out of plan needs explicit user acknowledgement. No workspace writes observed; the CLI writes a plan file under `~/.claude/plans/` (Q-10), accepted as vendor state like the session store (D-03) |

`bypassPermissions` and `--dangerously-skip-permissions` are never used. The mapping is verified per qualified CLI version.

Implementation (2026-12-04, uncommitted; live-checked, see [`ADR-0043-spikes-2026-12-04-coding.md`](../qualification/ADR-0043-spikes-2026-12-04-coding.md)): `NativeProfile::Coding` with `CodingPolicy { workspace, permission_mode, tools, deny }` in the frozen target. `agentkit-claude` passes `--permission-mode` `default` (ask and full_auto), `acceptEdits` or `plan`, `--permission-prompts host`, the broker's prompt tool, `--tools` = the granted set, and `--allowedTools` = the broker tools (plus the workspace-scoped file rules under `full_auto`). The pinned `settings.json` carries `permissions.deny` (`Bash(rm -rf *)` plus the policy's rules) and, under `auto_edit` and `full_auto`, `permissions.ask: ["Bash"]`. `cwd` is the workspace. `--safe-mode` is never passed: it drops MCP servers, so the prompt tool is missing and the CLI exits 1 (AGENTKIT-191). Under `full_auto` the CLI runs in `default` mode; the file tools are allowed only as `Read(./**)` and `Edit(./**)`, because a bare `Read` rule read a file outside the workspace, and `Bash` is never preapproved: the pinned ask rule sends every shell command to the host (owner decision 2026-12-04). `read_workspace_claude_md` reads CLAUDE.md as bounded untrusted context (D-02). At the executor (`agentkit-native-exec`, 2026-12-06), a Coding task must carry the frozen broker stanza (`tools` may be empty) and a broker factory. The factory receives `AttemptBrokerContext.permission_prompt = true` and must start the broker with the permission host on. A broker that comes back without the prompt tool is refused before the plan with the terminal code `permission_host_unavailable`. A Coding turn that ends uncertain carries `RetrySafety::UnknownOutcome`, so it is parked for a human decision and never replayed blindly. Built-in tool use reaches the event stream as `ToolObservation` only. Not yet done: workspace canonicalization and grant revision (§8.3; only an absolute path is checked), the writer lease, and wiring a CLAUDE.md block into the turn input. Also not done: the consumer side (a `BrokerAuthority::decide_permission` that routes prompts to the host's approval interactions, a factory that honours `permission_prompt`, and a way to submit Coding tasks; AGENTKIT-200–202).

Sandbox-bound Coding ([ADR 0050](../adr/0050-native-coding-turns-in-the-sandbox.md), 2026-12-10): `CodingPolicy.sandbox = Some(CodingSandbox { binding_identity })` binds a turn to a sandbox workspace. The workspace is a guest path under `/workspace/`, `tools` and `deny` must be empty, and the target needs the `sandboxed-coding` flag at `Supported`, which `ClaudeSupportMatrix` reports only from a `sandboxedCoding` qualification record for the exact CLI version on this OS. `agentkit-claude` keeps the base `--tools ""` and `--permission-prompts none`, passes `--allowedTools` = the broker's names and no prompt tool or `--permission-mode`, runs in the private `<run_root>/cwd`, pins settings that deny every name in the tools reference table (`BOUND_DENIED_BUILTINS`), and sets `MCP_TOOL_TIMEOUT` from the frozen broker limits (`build_launch_plan_with_limits`, `NativeBackend::plan_turn_with_limits`). `agentkit-native-exec` starts the broker without a permission host and fails the attempt with `native_tool_surface_mismatch` (failure class `toolSurfaceMismatch`, quarantine interrupt) when an init frame lists any tool the broker does not serve, reports no tool list, or never arrives. Host-mode Coding and Chat launches are unchanged.

### 8.2 Approval binding

AgentKit mints every `approval_id`. A request carries `approval_id`, `session_id`, `turn_id`, `attempt_id`, `process_generation`, the vendor `tool_use` id correlated from the stream (Q-03), `tool_name`, redacted arguments and their digest, `workspace_grant_revision`, scope and deadline.

- Decisions are idempotent and apply only to the same live request and generation. A stale decision fails without running the tool (`NATIVE_APPROVAL_STALE`).
- Revoking a workspace grant denies pending requests.
- A redelivered prompt returns the recorded decision; it never runs twice.
- Waiting beyond the broker's authorize budget is a deny, not a hang. Longer waits require the documented `PreToolUse` `defer` path and a durable request lifecycle (later).
- `AskUserQuestion` is a question, not a permission. It is rendered separately, keeps its options, and its answer returns as the tool's updated input (Q-02).

### 8.3 Workspace

- The granted root is canonicalized and frozen with a revision. Symlink or traversal escapes are refused.
- `cwd` restriction is not an OS sandbox. The UI calls it **trusted local execution** unless an OS sandbox is enforced and verified.
- Exclusive writer lease per canonical root for the life of the process. Claude's built-in tools do not take part in AgentKit's file lock coordinator, so shared in-place writers are refused.
- The lease cannot exclude a `claude` the user runs in their own terminal on the same folder. The UI states this.
- **Vendor session store**: sessions live under `~/.claude/projects/<encoded cwd>`. OneMind Code sessions therefore appear in the user's own `claude --resume` list, and a moved or renamed folder breaks exact resume. Resume MUST check that the folder still matches the grant and refuse with `NATIVE_SESSION_LINEAGE_MISMATCH` otherwise. Decided (O-02): the store is shared, and the UI discloses that OneMind sessions appear in the user's own `claude --resume`.

### 8.4 Concurrency

Parallel coding uses per-session Git worktrees with separate grants (later). Existing user changes are never overwritten because a lease exists.

### 8.5 Settings sources, hooks, MCP and instructions (P-03)

Project `.claude/settings.json` may set `apiKeyHelper`, `env`, `hooks`, `permissions`, `enableAllProjectMcpServers` and `model`. Some take effect only after folder trust; `auto` and `bypassPermissions` modes are ignored from project files. `apiKeyHelper` outranks subscription OAuth.

Policy:

- All profiles keep `--setting-sources ""`. User, project and local settings files are never loaded. Managed settings still apply and are respected.
- All execution policy (deny rules, ask rules, hooks that call an AgentKit-owned binary, environment) is written to the per-run pinned `--settings` file and included in `config_identity`.
- `--strict-mcp-config` stays on for every profile. Project `.mcp.json` servers never start.
- Spikes Q-06 and Q-11: with `--setting-sources ""`, neither CLAUDE.md nor project skills load, and the `project` source runs project hooks. Even the `project` source did not load CLAUDE.md in print mode. Therefore AgentKit reads the workspace CLAUDE.md itself as bounded data. **Decided (D-02)**: it is passed as untrusted context in the user turn (`context_blocks`), never as system text: `--append-system-prompt-file` works but would give repository content system authority. The block is bounded, labelled with its path, and its digest is part of the turn's content record. Project skills are unavailable in v1; `Coding` drops `--disable-slash-commands` only to expose built-in skills, if wanted. CLAUDE.md is task context, never a source of permission.
- No project hooks or MCP in v1 (O-03). A per-workspace opt-in MAY be designed later.

## 9. Session lifecycle

### 9.1 Identities

OneMind product session; AgentKit execution session; Claude vendor session id; AgentKit turn; attempt and process generation; approval id; workspace grant and settings digest. They are never conflated.

### 9.2 State machine

```mermaid
stateDiagram-v2
  [*] --> Created
  Created --> Queued: scheduler
  Queued --> Admitted: preflight + grants + gate
  Created --> Blocked: unsupported / unauthorized
  Admitted --> Starting
  Starting --> Running: init frame + auth source verified
  Starting --> Failed: launch / protocol / auth mismatch
  Running --> WaitingForHuman: approval / question
  WaitingForHuman --> Running: valid answer
  WaitingForHuman --> Running: deadline (deny)
  Running --> Completed: valid result + process receipt
  Running --> Failed: error result / invalid terminal
  Running --> Stopping: stop / quit
  WaitingForHuman --> Stopping: stop / quit
  Stopping --> Cancelled: termination proven
  Stopping --> Interrupted: cleanup uncertain
  Running --> Interrupted: crash / lost process
  Interrupted --> Admitted: explicit safe continuation
  Completed --> Queued: follow-up
  Failed --> Queued: explicit follow-up
  Blocked --> Queued: prerequisites fixed
```

### 9.3 Rules

- **Start**: lineage persisted before spawn (`--session-id` pre-assigned, as today).
- **Follow-up**: exact `--resume <id>`. Never `--continue`.
- **Stop**: interrupt, then terminate the owned process group, await the cleanup receipt, then settle.
- **Quit**: close admission, deny parked approvals, terminate owned processes. Reopening never starts Claude or replays tool calls.
- **Crash**: mark the previous execution uncertain; no new writer until the old owner is proven gone.
- **Resume**: matching vendor session, workspace, grant and settings; explicit user intent. A vendor transcript is not proof that an external effect happened exactly once.
- **Fork**: `--resume --fork-session`; new vendor id observed from init, as today.
- **Model or effort change**: only between turns; requested and observed models are both recorded.

### 9.4 Terminal truth and replay

Completion needs a coherent `result` frame and a compatible process exit. Nonzero exit, missing or malformed result, EOF, an unresolved denial, or an auth mismatch never becomes `completed`. The AgentKit event ledger replays without invoking Claude. OneMind projections are repairable from it. Late or older-attempt events are fenced.

## 10. Normalized events

OneMind consumes AgentKit `NativeEvent`, never vendor NDJSON. Additions for this scope, aligned with the existing contract rather than a third vocabulary: `approval.requested`, `approval.resolved`, `question.requested`, `question.resolved`, `tool.requested`, `tool.completed` with parent/subagent scope, `auth.verified`, `quota.updated`. Rules kept from v1.0: monotonic `seq`; explicit delta, snapshot and final semantics; no fabricated reasoning; unknown non-critical fields ignored with bounded diagnostics; malformed critical frames fail closed; bounded and redacted arguments and results; usage marked observed, estimated or unknown; replay never re-issues an effect.

## 11. API and error codes

Extend `NativeBackend`, `NativeExecutionTarget` and the host session API. Operations: `capabilities(connection)`, `start`, `follow_up`, `subscribe_events(cursor)`, `answer_question`, `resolve_approval`, `stop`, `resume`, `close`.

New stable codes map onto `NativeRefusal` codes rather than a parallel mechanism. Existing codes stay (`not_signed_in`, `auth_expectation_mismatch`, `auth_status_unavailable`, `executable_mismatch`, `executable_version_mismatch`, `unsupported_version`, `managed_policy_conflict`):

`NATIVE_SUBSCRIPTION_MODE_NOT_AUTHORIZED`, `native_auth_mode_mismatch` (failure class `authModeMismatch`), `native_tool_surface_mismatch` (failure class `toolSurfaceMismatch`, sandbox-bound Coding only), `NATIVE_PROFILE_UNSUPPORTED`, `NATIVE_PERMISSION_HOST_UNAVAILABLE`, `NATIVE_WORKSPACE_NOT_GRANTED`, `NATIVE_WORKSPACE_BUSY`, `NATIVE_APPROVAL_STALE`, `NATIVE_SESSION_LINEAGE_MISMATCH`, `NATIVE_PROCESS_TERMINATION_UNCERTAIN`, `NATIVE_RATE_LIMITED`, `NATIVE_QUOTA_RESERVED`, `NATIVE_MODEL_UNAVAILABLE`, `NATIVE_PROTOCOL_VIOLATION`, `NATIVE_TERMINAL_UNCERTAIN`, `NATIVE_SCHEMA_INVALID`.

## 12. OneMind integration

### 12.1 Feature matrix

| Feature | Today | Claude Code route | Gate | Verdict |
|---|---|---|---|---|
| Chat | AgentKit chat or native Chat | `PlainChat`, `OwnedMcpChat` | 01a | Exists |
| Chat tools (web search, artifacts, Claude Design) | Chat `ToolRegistry` | Expose each as a broker tool in `OwnedMcpChat` | 01a | Per tool; catalog today is `note_search`, `note_read` |
| Code Space | AgentKit agent; Claude retired | `Coding` | 01b | M1/M2 |
| OneMind Agent with Claude as its model | Provider snapshot | — | — | **Not possible**; offer the Claude agent instead |
| Writer, Pages | Tool-free `run_chat` | `Generation` | 01d | Feasible; start latency per call |
| Brainstorming jobs | Background `run_chat` | `Generation`, background class | 01d | Feasible, scheduler-limited |
| Mail triage | Tool-free `stream_chat`, JSON from text | `Generation` + `--json-schema` | 01d | Feasible after Q-08 |
| Memory capture | Background extraction after each settled task | `Generation`, background class | 01d | Off by default; high frequency |
| Inference batches | Background tasks | `Generation`, background class | 01d | Off by default |
| Advisor consult | Provider snapshot inside Code turns | — | — | Unsupported |
| Guide | API route with screenshots; separate native routes | `PlainChat` + image input under AgentKit | 01a | After Q-07 and H-12 |
| Memory embeddings | Local ONNX | — | — | Not applicable |
| Calendar, mail meeting suggestions | No model | — | — | Not applicable |

### 12.2 Routing rule

Features choose a backend at their service layer (`generation.rs`, `mail/triage/inference.rs`, `capture.rs`): either a `ChatProvider` from the registry or the AgentKit native lane with `Generation`. No `ChatProvider` implementation wraps the CLI.

### 12.3 Connections UX

Separate entries for **Claude (local Claude Code)**, **Claude API**, and other providers. Status distinguishes: not installed; needs sign-in; signed in but billing and entitlement unverified; version not qualified; feature class not permitted; permission host unavailable; ready; rate-limited; background budget exhausted; host unsupported. Never "subscription usable in OneMind" before the class gate passes.

### 12.4 Chat

`PlainChat` and `OwnedMcpChat` behaviour, refusal codes, durable output and UI are unchanged. Chat never inherits a Code workspace. Unsupported attachments are refused before admission without losing the draft.

### 12.5 Code Space

- `CodeAgentType = "claude" | "agentkit"` is kept. `CODE_AGENT_RETIRED` is replaced only for new admissions that pass the `Coding` capability and gate. Historical Claude tasks stay read-only unless a verified migration is approved.
- OneMind Agent stays the default.
- Reuse the composer, transcript, approval UI, terminal and diff view.
- A session's backend is frozen; it cannot switch to OneMind Agent mid-session.
- No claim of file-level coordination with concurrent OneMind Agents.

### 12.6 Autonomous tasks

Each task declares capabilities, resources, approval policy, runtime and quota budget, and autonomy ceiling before admission. Unattended runs use `--permission-prompts none`, so anything outside the grant is denied rather than parked; a task needing a human parks as `needs_user`. Enabling Full-auto in Code Space grants nothing to background tasks.

### 12.7 Generation features

Output is validated against the feature's schema before acceptance. Results are persisted through OneMind's own services; Claude never writes the product database. Where `Generation` lacks a capability the feature needs, the UI shows `unsupported` and offers another backend.

## 13. Git and file changes

Git state is the source of truth for the working tree. Capture the baseline before the first write-capable turn, keep existing user changes separate, recompute diff at tool boundaries and settlement, never reset, check out, commit, amend or clean automatically, and offer a limited snapshot view for non-Git folders.

## 14. Durable data and migration

OneMind stores product sessions, workspace associations, backend choice, projections and review state. AgentKit stores admissions, attempts, process lineage, events, approvals, receipts and terminal outcomes. The vendor session is not an execution journal.

New or extended records: `NativeConnection` (mode, executable, version evidence, gate status), `NativeSession` (profile, transport, settings digest, workspace binding), `NativeAttempt`, `NativeApproval`, `NativeEvent`, `CodeWorkspaceLease`, `QuotaLedger` (per connection: class, admitted runs, observed rate-limit events). Each new table is a `SCHEMA_VERSION` bump in `rust/crates/store/src/schema.rs` with downgrade tests. Migrations are additive, tested on populated databases, and never rewrite old events into implied executions. Restore and read-only operations never spawn Claude.

## 15. Quota, scheduling and cost (P-06)

- One subscription limit covers every feature using the connection. AgentKit admits runs through a per-connection scheduler with classes `interactive` (Chat, Code, Guide, Writer on demand) and `background` (memory capture, brainstorming jobs, batches, autonomous).
- Interactive work always goes first. Background work has a per-connection budget (runs per window, set by the user) and pauses on any `rate_limit_event` that is not `allowed`, or when the user is actively interacting.
- Background classes on a subscription are **off by default** and enabled per feature.
- Rate-limit data is shown as reported. Unknown limits stay unknown. `total_cost_usd` is not an invoice and is labelled an estimate under subscription mode.
- Exhausted quota never switches to API billing.

Implementation (2026-12-04, uncommitted; AGENTKIT-197):

- The consumer freezes `nativeAdmission: {connection, class}` in the task payload. A task without it runs unscheduled, as before.
- `AdmissionScheduler` (`agentkit-native-exec`) holds the consumer's `AdmissionPolicy` per connection. The default admits no background work.
- Before the plan and spawn, the executor takes a lease from the `NativeAdmissionRepository`. The SQLite ledger is at schema version 25, and the in-memory twin passes the same conformance suite.
- The rule (`agentkit_native::decide`):
  - Interactive is always admitted.
  - Background is checked in this order: enabled, rate-limit pause, live interactive lease on the connection, then budget (runs per window, charged at acquisition).
- A run that is not admitted fails with the non-retryable codes `native_admission_deferred`, `native_admission_refused` or `native_admission_unavailable`, so no engine attempt is spent waiting. The consumer calls `AdmissionScheduler::check` before submitting.
- Budget counts distinct tasks, not attempts. An engine retry of a task that already holds a lease row on the connection is admitted without checks and without a second charge.
- Leases are released at settlement or by the attempt owner's drop. Otherwise they expire at the turn deadline plus 60 s. Approval waits do not count toward the turn deadline, so the executor extends the lease as parked time grows.
- Not done yet: the facade `native_chat` sets no `nativeAdmission`, so the scheduler is inert through it. Interactive runs must carry the scope, or background work is not held back for them. Old lease rows are never pruned.
- Any non-`allowed` `rate_limit_event` pauses background admission until the vendor's reset time, or for `rate_limit_pause_ms` (default 15 min) if the event gives none.
- Nothing queues inside AgentKit. "When the user is actively interacting" is approximated by a live interactive lease.
- Per-turn limits: vendor turns, wall clock, output size, tool calls. Streams use bounded buffers and paging.

## 16. Security

### 16.1 Threats

| Threat | Mitigation |
|---|---|
| Repository settings change billing through `apiKeyHelper` or `env` | Project and local setting sources never loaded; auth source verified at init |
| Repository hooks or MCP run at start | `--setting-sources ""`, `--strict-mcp-config`; opt-in later only |
| Ambient credential variables change the billing route | Existing scrub; explicit connection injection only |
| Prompt injection asks for more authority | Deny rules and pinned hooks independent of model output |
| Executable replaced after preflight | Canonical pinning and recheck (existing) |
| Stale approval runs in a new attempt | Generation, digest and deadline fencing |
| Process outlives Quit | Process groups, receipts, crash reconciliation |
| Concurrent writers | Exclusive lease; worktrees later |
| User's own terminal `claude` edits the same folder | Disclosed; diff recomputed; no exclusivity claim |
| OneMind sessions visible in the user's `claude --resume` | Disclosed; isolation decision O-02 |
| Background features drain the subscription | Scheduler classes and budgets; off by default |
| Secrets or content in diagnostics | Redaction by default; canary tests |
| A second Claude process path outside AgentKit | D-01 audit (H-12) |

### 16.2 Invariants

No private protocol; no token capture or pooling; no tool beyond the admitted profile; no silent downgrade of enforcement; no process without an owner and a reconciliation path; no replayed side effects; no secrets in UI errors; no subscription-backed feature class enabled in a release while its gate is open.

### 16.3 Data handling

Prompts, code, attachments and tool output go to Anthropic under the user's connection. OneMind discloses this and does not promise local inference. Diagnostics exclude prompt and tool bodies by default.

## 17. Packaging and observability

- Target: signed, notarized macOS on Apple Silicon. The user installs and signs in to the official CLI. OneMind does not bundle it.
- Discovery works from a Finder launch (no shell `PATH`).
- Network-hosted OneMind channels keep native execution disabled (existing `claude-native-wrong-channel`).
- Record without secrets: profile, class, gate result, versions, hashed executable and settings identities, refusal codes, IDs, durations, terminal status, usage provenance, cleanup receipts, scheduler decisions.
- Metrics: start success, first-token latency per profile, approval wait, stop latency, orphan processes, projection repairs, unexpected frames, lease contention, auth-source mismatches, background deferrals.

## 18. Milestones

### M0 — Contracts, gates, qualification spikes (P0)

- Send the split `LEGAL-01` question (§4.1) to Anthropic; record answers per class.
- With the owner's go-ahead, run Q-01…Q-09 against a qualified CLI and record version-tied evidence.
- Accept or reject ADR 0043.
- Resolve H-12 (Guide process path).
- Exit: transport decision recorded (CLI or SDK fallback), gates recorded, profiles and wire change specified.

### M1 — AgentKit `Generation` and permission host (P0)

- `Generation` profile, scheduler, auth-source verification.
- Broker permission prompt tool, approval and question events, generation fencing.
- Exit: deterministic and live tests; Chat profiles unchanged byte-for-byte in argv and `config_identity`.

### M2 — AgentKit `Coding` (P0)

- `Coding` profile, pinned settings policy, mode mapping, workspace grant and lease, resume lineage check.
- Exit: real repository read, edit, test, deny, allow, question, stop and resume with no undocumented protocol.

### M3 — OneMind integration (P1)

- Feature router for `Generation` features; Code Space Claude agent; connections UX; scheduler settings; migrations.
- Exit: packaged OneMind runs Chat, Code and one `Generation` feature on the same connection.

### M4 — Reliability, security, release (P0 gate)

- Fault injection, packaged qualification, privacy and branding audit, per-class gate check in release builds.

### M5 — Later

Worktrees, deferred approvals, opt-in project hooks and MCP, OS sandbox, API-key `--bare` generation profile, autonomous profile.

## 19. Acceptance matrix

| ID | Scenario | Expected |
|---|---|---|
| A-01 | Claude missing | Actionable missing-install status; no spawn |
| A-02 | CLI signed out | Sign-in-required status; OneMind reads no token |
| A-03 | Auth mode ambiguous | Blocked with explicit choice; no billing guess |
| A-04 | Unqualified CLI version | Refusal with recorded compatibility evidence |
| A-05 | Class gate open in a release build | Feature not enabled |
| A-06 | `PlainChat` | No file, shell or MCP capability |
| A-07 | `OwnedMcpChat` | Only approved broker tools exposed |
| A-08 | New coding session | Correct folder, model, profile; vendor id persisted |
| A-09 | File edit | Correct file changed; diff shown |
| A-10 | Shell command under `ask` | Approval required |
| A-11 | Deny a destructive command | Command never runs; durable denial receipt |
| A-12 | `auto_edit` | Edits proceed; shell still asks |
| A-13 | `full_auto` | Granted ceiling and deny rules still enforced |
| A-14 | `plan` | No workspace writes before an acknowledged transition |
| A-15 | `AskUserQuestion` through the prompt tool | Options shown; answer returns through updated input and resumes the same turn |
| A-16 | Follow-up | Exact vendor session, never the most recent one |
| A-17 | Stop during a shell tool | Process tree gone and lease released, with receipt |
| A-18 | Quit and reopen | No automatic model or tool execution |
| A-19 | Crash during a write | Uncertain effect reconciled; no blind replay |
| A-20 | Approval answered after restart | Stale generation refused |
| A-21 | Projection write fails | Replay restores the answer without running Claude |
| A-22 | Malformed terminal frame | Never marked completed |
| A-23 | CLI replaced after preflight | Refused until readmitted |
| A-24 | Workspace grant revoked mid-run | Further tools refused; cleanup correct |
| A-25 | Two in-place writers | Lease blocks the second |
| A-26 | Dirty Git tree | Existing changes kept; no reset or commit |
| A-27 | Non-Git workspace | Works without Git assumptions |
| A-28 | Subscription rate limit | Truthful status; no API fallback |
| A-29 | Chat regression | Argv, `config_identity`, behaviour and data unchanged |
| A-30 | OneMind Agent regression | Unaffected |
| A-31 | `Generation` with schema | Validated output; no file grants |
| A-32 | Packaged macOS app | CLI found from a Finder launch |
| A-33 | Logs and traces | Secret and content canaries absent |
| A-34 | Historical retired Claude task | Readable; no resume without migration evidence |
| A-35 | Repository with project `apiKeyHelper` and `env` | Not loaded; init auth source remains subscription |
| A-36 | Init frame reports an auth source that differs from admission | Turn fails before any tool runs |
| A-37 | Release build with an open class gate | Class unavailable; admission refuses |
| A-38 | Background budget exhausted while user chats | Chat admitted; background deferred with reason |
| A-39 | `rate_limit_event` not `allowed` | Background paused; interactive shows status; no API fallback |
| A-40 | `Generation` with schema, invalid model output | `NATIVE_SCHEMA_INVALID`; nothing persisted |
| A-41 | `Generation` run | No vendor session saved; no tools available |
| A-42 | Code workspace moved after session | Resume refused with lineage mismatch |
| A-43 | Existing persisted Chat target after upgrade | Parses and resumes; no schema refusal |
| A-44 | Prompt tool answers with a malformed result | Treated as deny |
| A-45 | API-key `Coding` connection (after O-10) | Key reaches the CLI only through the chosen mechanism; absent from argv, disk, logs and events |
| A-46 | Guide native route | Launched by AgentKit or removed |

Test layers: contract unit tests; scripted vendor fixtures (malformed frames, EOF, retries, deadlines); live CLI tests with a permitted account and a disposable repository (owner go-ahead, token cost); OneMind integration and UI tests; packaged macOS qualification; regression of `PlainChat`, `OwnedMcpChat` and OneMind Agent; security tests (path escapes, malicious project settings, stale approvals, CLI replacement, secret canaries, orphan processes). Performance budgets are set from measured baselines only.

## 20. Risks and open decisions

| ID | Risk | Resolution | Severity |
|---|---|---|---|
| R-01 | Subscription use not permitted for one or more classes | Per-class `LEGAL-01`; API-key alternative | **Blocking per class** |
| R-02 | CLI permission host fails Q-01…Q-04 or long waits (Q-13) | Passed on 2.1.336 (spikes); set `MCP_TOOL_TIMEOUT` above the approval deadline until the default is measured; re-check per qualified version | Low |
| R-03 | No setting source loads CLAUDE.md in print mode; project skills need the `project` source, which runs project hooks (spikes Q-06, Q-11) | AgentKit delivers CLAUDE.md (§8.5, mechanism open); no project skills in v1 | Medium |
| R-04 | Init `apiKeySource` misleads when the host environment leaks into the child (first spike pass) | Clean-env Q-05 passed; a rerun under the driver's own environment (ambient minus scrub, 2026-12-04) also reported `none` for the sign-in and `ANTHROPIC_API_KEY` (failing) for an injected invalid key; init check fails closed (D-01) | Low |
| R-05 | Shared vendor session store | Disclosed (O-02) | Medium |
| R-06 | `Generation` start latency too high for interactive Writer use | Measure (Q-09); keep API providers as default | Medium |
| R-07 | Background features drain quota | Scheduler, off by default | High |
| R-08 | CLI flags or frames change | Version-qualified matrix; fail closed | Medium |
| R-09 | Existing native Chat ships before `LEGAL-01a` | Public builds gate it | **Blocking** |

Owner decisions (2026-12-03):

| ID | Decision |
|---|---|
| O-01 | Build the SDK worker prototype now **and** run the CLI spikes; choose by evidence at M0 exit (§6.3) |
| O-02 | Share the user's `~/.claude` session store; disclose that OneMind sessions appear in `claude --resume` |
| O-03 | No project hooks or MCP in v1 |
| O-04 | Background classes on a subscription are off by default, opt-in per feature with a budget |
| O-05 | Subscription modes, including native Chat, are development-only in public builds until `LEGAL-01` is answered. The owner sends the per-class question (naming CLI and SDK routes) to Anthropic |
| O-06 | Move the Guide `native-claude` route under AgentKit as a `PlainChat` turn with image input |
| O-07 | Accepted: OneMind Agent does not use the subscription as its model; users choose the Claude agent |
| O-08 | First public platform: macOS on Apple Silicon only |
| O-09 | Measure `Generation` latency (Q-09) first; API providers stay the default for Writer and Pages until a budget is agreed |
| O-10 | `Coding` is subscription-only in v1; no CLI credential path |

Decisions taken 2026-12-04 under the owner's autonomous-implementation mandate (the owner may override each):

| ID | Decision | Reason |
|---|---|---|
| D-01 | Keep the prefix denylist for the child environment; no allowlist in v1 | The driver-environment rerun showed no surviving variable changes the auth route, and the init auth check now fails closed. An allowlist would drop proxy and CA settings (`HTTPS_PROXY`, `NODE_EXTRA_CA_CERTS`) users need |
| D-02 | CLAUDE.md goes in as untrusted user-turn context, not system text | Repository content must not gain system authority (§8.5) |
| D-03 | `plan` mode is allowed; its `~/.claude/plans/` file is vendor state | Same class as the session store (O-02); no workspace writes observed |

Still open: the `LEGAL-01` answers per class; the M0-exit transport choice (the CLI route passed spikes Q-01–Q-04 and Q-13 on 2.1.336). `--safe-mode` for `Coding` is decided: never (live check 2026-12-04).

## 21. References

Anthropic documentation (checked 2026-12-03): [legal and compliance](https://code.claude.com/docs/en/legal-and-compliance); [Agent SDK overview](https://code.claude.com/docs/en/agent-sdk/overview); [authentication](https://code.claude.com/docs/en/authentication); [run programmatically](https://code.claude.com/docs/en/headless); [CLI reference](https://code.claude.com/docs/en/cli-reference); [SDK permissions](https://code.claude.com/docs/en/agent-sdk/permissions); [approvals and user input](https://code.claude.com/docs/en/agent-sdk/user-input); [hooks: defer](https://code.claude.com/docs/en/hooks#defer-a-tool-call-for-later); [settings](https://code.claude.com/docs/en/settings); [SDK sessions](https://code.claude.com/docs/en/agent-sdk/sessions); [secure deployment](https://code.claude.com/docs/en/agent-sdk/secure-deployment).

Repository sources: `rust/crates/claude/src/{launch,backend,transport,protocol,discovery}.rs`; `rust/crates/native/src/{target,ports,capability}.rs`; `rust/crates/native-broker/src/lib.rs`; ADR 0025; OneMind `onemind-backend/src/{agentkit_engine.rs,native_chat/,generation.rs,mail/triage/,agentkit_engine/memory/,services/modules/code/}`; OneMind `src-tauri/src/guide/`.

This document is not authoritative until committed and referenced from Plane.
