# ADR 0049: Claude CLI advisor on native turns

Status: proposed (2026-12-08). Live check on 2026-12-09: qualified on CLI
2.1.340 for `PlainChat` on macOS after the second amendment. Amends
[ADR 0042](0042-advisor-consult.md) §13 and extends
[ADR 0043](0043-claude-code-native-backend-all-features.md) decision 3. The
first live runs found that the CLI never runs its advisor under the native
launch. The owner then chose to pin the CLI's local advisor gate variable on
advisor turns (second amendment below), and a qualifying run passed.

## Context

ADR 0042 §13 left the Claude native lane's own advisor out. The Claude Code
CLI has a built-in advisor: the `advisorModel` settings key (a user's
`~/.claude/settings.json` may hold `"advisorModel": "fable"`). With it set,
the executor model can call a server-side `advisor` tool. The stronger model
reads the transcript on Anthropic's servers, and the advice comes back as a
result block in the same assistant message. A native turn runs with
`--setting-sources ""`, so a user's own setting never reaches it. A host that
wants the advisor on a native turn has to pin it.

Evidence (no live run, no token spend):

- Wire shapes come from the public Messages API types in
  `@anthropic-ai/sdk` 0.129.0. This is a local copy in an unrelated old
  checkout (`resources/beta/messages/messages.d.ts`), so it describes the
  API, not the CLI's stream-json output:
  - `BetaServerToolUseBlock` (`type: "server_tool_use"`, `name: "advisor"`, `id`, `input`).
  - `BetaAdvisorToolResultBlock` (`type: "advisor_tool_result"`, `tool_use_id`, `content`), where `content` is one of:
    - `advisor_result` `{text, stop_reason}`
    - `advisor_redacted_result` `{encrypted_content, stop_reason}`
    - `advisor_tool_result_error` `{error_code}`, with codes `max_uses_exceeded`, `prompt_too_long`, `too_many_requests`, `overloaded`, `unavailable`, `execution_time_exceeded` and `model_not_found`.
  - `BetaAdvisorMessageIterationUsage` (`usage.iterations[]` entries with `type: "advisor_message"`, `model` and token counters).
  - `content_block_start` may carry the whole `advisor_tool_result` block. No delta type exists for advisor content.
- The CLI bundles were read with `strings`-style grep, never executed with a prompt:
  - 2.1.335, 2.1.336, 2.1.337 and 2.1.339 all carry the strings `advisorModel`, `advisor_tool_result` and `server_tool_use`.
  - 2.1.339 lists `server_tool_use` and `advisor_tool_result` among its content block types, carries the message "the advisor's call with no advisor_tool_result for it in the same message", and has an error text naming "the advisorModel setting (or the --advisor flag)". The flag is inferred from that text only.
- The live capture fixtures `live-2.1.322` and `live-2.1.336` (`rust/crates/claude/tests/fixtures/`) show how blocks travel. Each `tool_use` that streams through a `content_block_start` also arrives once in a complete `assistant` frame, and no block repeats across `assistant` frames. Decision 5 relies on this holding for advisor blocks too.
- The live 2.1.336 fixtures show that the result frame's `usage` already carries `iterations` (empty without server-side iterations) and a per-model `modelUsage` map.

## Decision

1. **Frozen field.** `NativeExecutionTarget.advisor_model: Option<String>`
   uses serde default and is skipped when `None`. Old payloads parse, and
   advisor-less targets serialize as before. It is part of the target
   digest. `EXECUTION_TARGET_SCHEMA_VERSION` stays 1.
2. **Pinned settings, not argv.** With an advisor, the per-run `--settings`
   file gains `"advisorModel": "<model>"`. That is `{}` plus the key for
   `PlainChat` and `OwnedMcpChat`, and the Coding rules plus the key for
   `Coding` (`agentkit_claude::pinned_settings_json`). With no advisor the
   argv, the environment, the settings bytes and the launch
   `config_identity` stay byte-identical to the result before this ADR.
   With one, argv and environment are unchanged, and `config_identity`
   gains an `advisorModel` key.
3. **Validation.** The model id must match `^[a-z0-9][a-z0-9.-]{0,63}$`
   (`is_valid_advisor_model`), since it is written into a settings file
   (`advisor_model_invalid`). `Generation` refuses the advisor
   (`advisor_profile_unsupported`): it is one tool-free turn. The target
   needs the `advisor-model` capability (`capability_unsupported` or
   `capability_unknown`). `validate_execution_target`, which runs at host
   admission and in the executor, and the driver's plan validation apply
   the same checks.
4. **Capability.** `advisor-model` joins `well_known_flags`. The Claude
   support matrix sets it to `Capable` from `ADVISOR_FLOOR` 2.1.335, the
   oldest installed CLI whose bundle carries the key, and `Unsupported`
   below that. It is never `Supported` until a live run is recorded.
5. **Stream.**
   - An `advisor_tool_result` block in a complete `assistant` frame becomes one `NativeEvent::AdvisorConsulted` with these fields:
     - `vendorToolUseId`
     - `outcome`: `advice`, `redacted`, `error` or `unknown`
     - `text`: advice only, clipped at 16 KiB with a marker
     - `errorCode`: kept only when `[a-z0-9_]{1,64}`, else `unavailable`
     - `stopReason`: kept only when `[a-z0-9_]{1,64}`, else absent
     - `parentToolUseId`
   - The same block inside a `stream_event` `content_block_start` is framing. It is ignored, so a consult is reported once.
   - A `server_tool_use` named `advisor` only records its id.
   - Advisor blocks are never a protocol violation and never root text.
   - A result block without `tool_use_id` is counted as ignored. One with an unknown content shape is `unknown`.
   - The encrypted advice is never retained.
6. **Usage.** `NativeUsage.advisor: Option<Box<AdvisorUsage>>`
   (`{iterations, model?, tokens}`) sums the result frame's `advisor_message`
   iterations, kept apart from `perTurn` and `normalized`. A counter is
   known only when every iteration reports it, and `model` only when all
   iterations agree. `providerRaw` keeps the whole usage object as before.
   The executor's pending usage keeps the field. The `run.usage` projection
   is unchanged, so advisor tokens are not yet reported with `role:
   "advisor"` (ADR 0042 §10).
7. **No wire contract change.** `NativeExecutionTarget`, `NativeEvent` and
   `NativeUsage` are not in `agentkit-contracts` or `@agentkit/contracts`.
   The new event reaches hosts inside the existing durable `native.event`
   payload. No `run.warning` code is added.

## Consequences

- A host that turns the advisor on or off changes the frozen target and its
  launch identity. If the host feeds the advisor into the `config_identity`
  it freezes, an existing native continuation stops matching. That is
  intended, and the same holds for a changed model.
- Consumers that build `NativeExecutionTarget` or `NativeUsage` with struct
  literals add `advisor_model: None` or `advisor: None`. Exhaustive matches
  on `NativeEvent` add the new variant.
- The CLI decides when the executor consults, how often, and at what cost.
  AgentKit applies no `maxUsesPerTurn` or budget to it. Advisor tokens are
  spent on the user's own Claude account.

## Amendment (2026-12-09): live run on 2.1.340

Evidence: [`docs/qualification/ADR-0049-advisor-live-2026-12-09.md`](../qualification/ADR-0049-advisor-live-2026-12-09.md).

- **The advisor does not run under the native launch.** With the driver's
  `PlainChat` launch the CLI never offered its advisor. The cause is the
  pinned `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`: dropping only that
  variable made the advisor run (`opus`, `fable`). The owner keeps the
  variable, so decision 2's environment stays unchanged.
- **The `--advisor` flag was tried and reverted.** The CLI has a hidden
  `--advisor <model>` option (2.1.336 to 2.1.340). A qualifying run with
  it in argv, the variable still pinned, failed the same way. In the
  2.1.336 bundle, the flag and the settings key are read inside one
  feature gate, so neither can open it. Decision 2 stands: settings key
  only, argv unchanged.
- **Decision 4 changes.** `advisor-model` is `Unsupported` at or above
  `ADVISOR_FLOOR` too, with a reason naming the variable. Below the floor
  it was already `Unsupported`, and an unknown version stays `Unknown`.
  Plan validation and host admission refuse an advisor target with
  `capability_unsupported`. `RECORDED_QUALIFIED` stays empty.
- **The experimental variable opens the gate (run 6, diagnostic).** The run
  used the driver's launch with every pinned variable kept, plus
  `CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1`. The CLI offered the
  advisor and the executor called it. The server answered
  `advisor_tool_result_error` `overloaded`, so no advice came back and the
  stream reported no advisor tokens. The turn completed. One run cannot say
  whether the overload was transient. Nothing changes: the launch, the
  matrix and `RECORDED_QUALIFIED` stay as above.
- **Open owner decision.** Either pin the variable, which changes
  decision 2's environment, or keep the advisor off. The variable is named
  experimental. In the 2.1.336 bundle it also skips the CLI's advisor
  model-rank checks, so only AgentKit's model-id pattern and the CLI's
  model availability check stand before the server. Adopting it needs a
  qualifying run that returns advice.

## Amendment 2 (2026-12-09): pin the advisor gate on advisor turns

Owner decision after run 6: adopt the variable and qualify.

- **Decision 2 changes.** The launch pins
  `CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1` on advisor turns only
  (`advisor_model` set), beside the unchanged
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`. Argv stays unchanged.
  Advisor-less turns keep their environment, so their configuration
  identity stays byte-identical. The identity of an advisor turn now also
  carries the new environment key; no advisor session could be admitted
  before, so none is stranded.
- **Decision 4 changes again.** `ADVISOR_FLOOR` rises to 2.1.336, the
  oldest installed bundle where the gate variable was read (2.1.335 was not
  available to check). `advisor-model` is `Supported` on exactly 2.1.340
  (evidence `qualification:ADR-0049-2026-12-09`), `Capable` on other
  versions at or above the floor, `Unsupported` below it and `Unknown` for
  an unknown version. The flag stays out of `RECORDED_QUALIFIED`, which has
  no version scope.
- **Qualifying run 7 passed.** The driver's launch, unchanged, with
  `AGENTKIT_LIVE_QUALIFY=1`: `sonnet` executor, `opus` advisor, macOS. One
  consult with redacted advice; the turn completed.
- **Risks the owner accepted.** The variable is named experimental. In the
  2.1.336 bundle it also skips the CLI's advisor model-rank checks, and the
  CLI may silently retry without the advisor when the server refuses it.
- **Scope of the qualification.** `PlainChat` only. `OwnedMcpChat` and
  `Coding` with an advisor have never run live.

## Unverified items, answered (diagnostic runs, variable dropped)

- **`advisorModel` under the native launch flags.** Honoured under
  `--setting-sources ""`, `--safe-mode`, `--tools ""` and `--max-turns 1`,
  but only without the nonessential-traffic variable.
- **Consent.** No consent prompt appeared in print mode for `opus` or
  `fable` on the owner's account.
- **Stream shapes.**
  - Each block is forwarded in its own `assistant` frame, and the frames share one message id:
    - `server_tool_use` with `name: "advisor"` and `caller: {type: "direct"}`;
    - `advisor_tool_result` with `advisor_redacted_result`.
  - The result block also arrives whole in a `content_block_start`. Decision 5's rule (report a consult once) holds.
  - The advisor's tokens appear only in `usage.iterations` (`advisor_message`, with its `model`) and in `modelUsage`. The top-level counters exclude them, and `total_cost_usd` includes them.
  - Replay: `rust/crates/claude/tests/live_fixture_replay_2_1_340.rs`.

## Amendment 3 (2026-12-16): ledger qualification for `advisor-model`

The matrix marks `advisor-model` `Supported` on exactly 2.1.340, and every
routine CLI update leaves the flag `Capable`. OneMind runs the advisor only
when the flag is `Supported` (owner decision, 2026-12-08), so on 2.1.349 no
Claude Code turn had an advisor.

- `native-broker/tests/live_claude_mcp.rs` gains `qualify_the_vendor_advisor`.
  It runs one `PlainChat` turn with `advisorModel` pinned, using the
  driver's launch unchanged. It passes when the turn completes cleanly and
  makes at least one consult (advice or redacted). With
  `AGENTKIT_QUALIFICATION_LEDGER` set, it appends an `advisorModel` record.
- A consumer may treat an `advisorModel` ledger record as the recorded live
  qualification of a `Capable` `advisor-model` flag. Records follow the
  ledger's rules: same operating system, same `major.minor`, and an exact
  profile match; an `"all"` record never counts. The matrix itself is
  unchanged, and 2.1.340 stays `Supported`.
- The same file gains `qualify_the_generation_profile` (a `generation`
  record): one tool-free `Generation` turn that answers with text and
  nothing else. This is the profile OneMind's advisor consult runs on.
- Run on 2.1.349 (macOS, Haiku executor, Opus advisor): both passed, and
  the advisor usage reported `claude-opus-5-5`. Through OneMind with the
  record bundled, the advisor was also consulted on an `ownedMcpChat` turn
  (server) and on a `Coding` turn (desktop, with the permission host). These
  are the first live runs on those profiles.

## Still unverified

- Exact resume of a session whose history holds advisor blocks, after the
  advisor was turned off.
- The `advisor_result` (plain-text advice) shape. `advisor_redacted_result`
  and `advisor_tool_result_error` (`overloaded`, run 6) were seen live.
- First-use consent on an account that never used the advisor.
- An advisor on `OwnedMcpChat` and `Coding` turns.
- The CLI's silent retry without the advisor after a server refusal, and
  how it would show in the stream.
