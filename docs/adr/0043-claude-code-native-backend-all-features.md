# ADR 0043: Claude Code native backend beyond Chat

Status: proposed (2026-12-03); owner decisions recorded the same day.
Implementation (uncommitted; decision 1 and `Coding` live-checked 2026-12-04, not qualified): decision 1's broker
permission prompt tool (`agentkit-native-broker`, `BrokerOptions`) and the
`Coding` launch profile (`agentkit-claude`, `CODING_FLOOR` 2.1.336,
capability `Capable` only); decision 2's `Generation` profile; decision 3's
scrub narrowed to observed markers; decision 4's run check; decision 7's
`feature_class` target field; decision 6's per-connection admission
scheduler (`agentkit-native-exec`, schema version 25). Decision 5 is not
started. Extends [ADR 0025](0025-claude-code-native-backend-contracts.md).
Specification: [`docs/architecture/claude-code-native-backend.md`](../architecture/claude-code-native-backend.md).

## Context

ADR 0025 made the user's installed, unmodified Claude Code executable a native
backend for general Chat, with two profiles (`PlainChat`, `OwnedMcpChat`) and
no JavaScript or Python inference runtime. OneMind wants the same connection,
including a user's own Claude subscription, for Code Space, writing and
structured features, and bounded autonomous tasks.

Facts that shape the decision (verified 2026-12-03, CLI 2.1.335):

- The CLI documents a permission host for print mode: `--permission-prompts
  host` with `--permission-prompt-tool mcp__<server>__<tool>`. The
  `agentkit-native-broker` already parks MCP calls for a human decision.
- Project settings files may set `apiKeyHelper`, `env`, `hooks`,
  `permissions` and MCP options. `apiKeyHelper` outranks subscription OAuth.
- The driver strips every `ANTHROPIC_*` and `CLAUDE_CODE_*` variable and pins
  an empty settings file, so only the CLI's stored sign-in can authenticate.
  Spikes showed host-session markers (`CLAUDECODE`, `CLAUDE_EFFORT`,
  `CLAUDE_AGENT_SDK_*`) also leaked; the scrub now covers those, and
  other CLI knobs (`MCP_*`) still pass.
- Anthropic's terms restrict third-party products from offering Claude.ai
  login or subscription rate limits without approval, while allowing an end
  user to sign in to the unmodified binary. Whether a given OneMind feature is
  permitted is not decided here.

## Decision (proposed)

1. **Two permission-host tracks, chosen by evidence.** An Agent SDK worker
   prototype and the CLI prompt-tool route (`--permission-prompts host` with
   `mcp__agentkit__permission_prompt`) are qualified in parallel. This ADR
   amends ADR 0025 §1 to permit the worker as an AgentKit-owned subprocess
   that drives the user's installed, admitted executable (never the SDK's
   bundled binary). The production transport is chosen at M0 exit: the route
   Anthropic permits, then the one passing approval, question, identifier and
   stop qualification, then the one with no new runtime. In both, AgentKit
   mints approval identities and the consumer's `BrokerAuthority` makes the
   human decision.

2. **Two new profiles.** `NativeProfile` gains `Coding` (qualified built-in
   tools in a granted workspace, broker permission host) and `Generation`
   (one vendor turn, no tools, no session persistence, optional
   `--json-schema`). `PlainChat` and `OwnedMcpChat` keep their discriminants,
   wire names, argv and `config_identity`. The variants are additive and
   `EXECUTION_TARGET_SCHEMA_VERSION` stays 1: it is equality-checked at
   admission, so a bump would refuse every persisted Chat target.

3. **No ambient setting sources.** Every profile keeps
   `--setting-sources ""` and `--strict-mcp-config`. Deny rules, ask rules,
   hooks and environment come only from the per-run pinned `--settings` file,
   which is part of `config_identity`. Spikes (2026-12-03, CLI 2.1.336)
   showed no setting source loads CLAUDE.md in print mode and the `project`
   source runs project hooks, so AgentKit delivers CLAUDE.md itself (as
   system text or user-turn context, open) and v1 has no project skills.
   CLAUDE.md is passed as untrusted user-turn context (spec D-02). The
   ambient scrub also removes the observed host-session markers
   (`CLAUDECODE`, `CLAUDE_AGENT_SDK_*` and similar); a rerun under the
   driver's own environment showed no surviving variable changes the auth
   route, so the denylist stays (spec D-01). `Coding` never passes
   `--safe-mode`: it drops MCP servers, so the permission prompt tool is
   missing (live check 2026-12-04).

4. **Auth source checked twice.** Preflight reads `claude auth status --json`
   with a version-qualified parser (only `--text` is documented). The run
   checks the auth source reported in its `system/init` frame against the
   admitted mode and fails before any tool runs on a mismatch
   (implemented: `NativeEvent::Init.observed_auth`, failure class
   `authModeMismatch`).

5. **No new credential path except for Coding.** API-billed Claude for Chat
   and generation uses the consumer's existing HTTP provider. Ambient
   credentials stay stripped and no credential material is written to disk.
   A CLI credential path for API-billed `Coding` is left open (keychain-reading
   helper binary or post-scrub environment injection).

6. **Per-connection admission scheduler** in `agentkit-native-exec`, with an
   `interactive` and a `background` class. Background work has a budget,
   pauses on a non-`allowed` `rate_limit_event`, and is off by default for
   subscription connections.

7. **Feature class in the frozen target, release policy in the product.** The
   target records the feature class (Chat, coding, bounded agent,
   generation) for audit. AgentKit holds no release policy; the consumer
   checks the `LEGAL-01` gate for that class before admission. Where the
   existing Chat path is gated is an open decision.

## Consequences

- The Rust crate graph from ADR 0025 is unchanged. The SDK worker, if kept,
  is a separate TypeScript package spawned by `agentkit-claude`.
- `agentkit-native` takes an additive wire change (profiles, feature class,
  new refusal codes, approval and question events). The three wire edits and
  `contracts:check` apply, and the store gains tables for approvals, leases and
  the quota ledger with a `SCHEMA_VERSION` bump.
- `agentkit-claude` owns the new argv layouts and the init-frame auth check.
- OneMind routes `Generation` features at its service layer. No `ChatProvider`
  wraps the CLI, so the Claude subscription never appears as a raw model to
  AgentKit's own loop. OneMind Agent cannot use it as its model.
  **Amendment (2026-12-08, owner decision):** one exception, the advisor
  consult (ADR 0042). OneMind may resolve a host-built advisor snapshot
  (`kind: claude-code`, `metadata.role: "advisor"`) to a `ChatProvider` that
  runs one `Generation` turn per consult: advisor system text by file, the
  quoted transcript on stdin, no tools, no session persistence. The
  provider is refused for any snapshot without the advisor mark, so it is
  never an executor model. It runs only where the native lane is built
  (desktop) and only once the `Generation` profile is qualified; until then
  every consult reports the advisor unavailable. The adapter lives in the
  consumer; AgentKit is unchanged.
- Amendment (2026-12-08): decision 3's pinned settings file may also carry
  `advisorModel` when the frozen target names a vendor advisor
  ([ADR 0049](0049-claude-cli-advisor-on-native-turns.md)). The key enters
  `config_identity` only when present, so advisor-less identities are
  unchanged. `Generation` refuses it.
- Coding sessions live in the user's own vendor session store unless a later
  decision isolates it. Users see them in `claude --resume`.
- Interactive coding remains unavailable if both the CLI host and the SDK
  fallback are rejected.

## Verification

- Contract tests: new profiles round-trip; persisted version-1 Chat targets
  still parse and resume; an older build refuses a new variant cleanly; `PlainChat` and `OwnedMcpChat` argv and `config_identity` unchanged.
- Scripted fixtures: approval fencing, stale decisions, malformed prompt-tool
  results as deny, auth-source mismatch, scheduler priorities.
- Live qualification (owner go-ahead, spends tokens): Q-01 to Q-13 in the
  specification, recorded against an exact CLI version. Spike results for
  2.1.336: [`docs/qualification/ADR-0043-spikes-2026-12-03.md`](../qualification/ADR-0043-spikes-2026-12-03.md).

## Open

`LEGAL-01` answers per feature class (the question names both the CLI and
the SDK route) and the M0-exit transport choice. Owner decisions O-01 to O-10
are recorded in the specification §20.
