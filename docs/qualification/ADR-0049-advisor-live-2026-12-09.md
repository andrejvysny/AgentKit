# ADR 0049 live check: the Claude CLI advisor under the native launch

Date: 2026-12-09. CLI: `claude` 2.1.340. Host: macOS, Apple Silicon.
Account: owner's Claude subscription (`apiKeySource: none`). Executor
`sonnet`. Run on owner request.

Final result: **PASS** (run 7), after the launch began pinning
`CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1` on advisor turns (ADR 0049
amendment 2). `advisor-model` is `Supported` on 2.1.340 for `PlainChat` on
macOS. Runs 1 to 6 below record how it got there.

Result of runs 1 to 6: **FAIL.** Under the driver's `PlainChat` launch the CLI never offers
its advisor, whether the model comes from `advisorModel` in the pinned
`--settings` file or from `--advisor <model>` on the command line. The cause
is the pinned `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, which the owner
keeps. `advisor-model` is now `Unsupported` on every observed version
(`agentkit_claude::discovery`), and `RECORDED_QUALIFIED` stays empty.
Diagnostic run 6 kept that variable and added
`CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1`. The CLI then offered the
advisor and the model called it, but the one consult ended in an
`overloaded` error. The owner then chose to pin that variable.

Harness: `rust/crates/claude/tests/live_advisor.rs`
(`live_plain_chat_turn_consults_the_vendor_advisor`, ignored, runs only with
`AGENTKIT_LIVE_CLAUDE=1`). Every run used the driver's own plan:
`--setting-sources ""`, `--safe-mode`, `--tools ""`, `--disallowedTools
mcp__*`, `--max-turns 1`, `--model sonnet`, and the pinned environment
`CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1`,
`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`. The prompt asks the model to
call the advisor once, and to answer exactly `NO_ADVISOR` when no such tool
exists. Pass means a completed turn and an `AdvisorConsulted` event, parsed
from the stream, that carries advice (`advice` or `redacted`).

## Runs

Runs 1 to 4 were made earlier the same day. Their record is the header of
`live_advisor.rs`, the fixture and its replay test, and the notes handed
to the session that made run 5. Runs 5 and 6 are the ones this record
observed directly, each in its own session.

| # | Launch | Advisor | Observed |
|---|---|---|---|
| 1 | Driver's launch, unchanged | `advisorModel: opus` in settings | `NO_ADVISOR`; exit 0; no warning frame; empty stderr |
| 2 | Run 1 plus `--debug-file` | same | No advisor. The debug log has `[servedCatalog] off (essential_traffic)` and `[Bootstrap] Skipped`, and no `[AdvisorTool]` line |
| 3 | Run 2 without `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` | `opus` | Consulted via `claude-opus-5-5`; answer `Paris.` Capture: `rust/crates/claude/tests/fixtures/live-2.1.340/plain_advisor_opus.ndjson` |
| 4 | `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` dropped | `fable` | Consulted via `claude-fable-5-2`; no consent prompt |
| 5 | Driver's launch plus `--advisor opus` (qualifying mode) | `opus`, flag and settings key | `NO_ADVISOR`; exit 0; empty stderr |
| 6 | Driver's launch plus `CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1`; every pinned variable kept | `advisorModel: opus` in settings | Advisor offered and called; the server answered `advisor_tool_result_error` `overloaded`, so no advice. Answer `Paris.`; exit 0; empty stderr. Capture: `rust/crates/claude/tests/fixtures/live-2.1.340/plain_advisor_experimental_env.ndjson` |

Runs 2 to 4 and 6 changed the launch, so they are diagnostic and qualify
nothing.

### Run 5: the qualifying attempt

For this run the driver pushed `--advisor <model>` after `--model`, and
kept the settings key. The test ran with `AGENTKIT_LIVE_QUALIFY=1`, which
refuses the diagnostic knobs and checks that the plan pins the variable.

```text
claude -p --output-format stream-json --input-format stream-json --verbose
  --include-partial-messages --no-chrome --disable-slash-commands
  --setting-sources "" --strict-mcp-config --mcp-config <run>/mcp.json
  --tools "" --permission-prompts none --settings <run>/settings.json
  --safe-mode --disallowedTools mcp__* --model sonnet --advisor opus
  --session-id <uuid> --system-prompt-file <run>/prompt.txt --max-turns 1
settings.json: {"advisorModel":"opus"}
```

The CLI accepted the flag, with no unknown-option error. The stream was
`system/init` (`tools: []`), `system/status`, one text block, a
`rate_limit_event` and a `success` result. Nothing else came: no
`server_tool_use`, no advisor block and no warning. The result frame had
`usage.iterations: []`, `modelUsage` named only `claude-sonnet-5-5`, and
`num_turns: 1`. The answer was `NO_ADVISOR`. It was not retried, because
the failure was not incidental. The flag change was reverted, and argv
stays as ADR 0049 decision 2 has it.

### Run 6: the experimental variable, nonessential traffic still off

One run, owner-approved, not retried. The test's
`AGENTKIT_LIVE_EXTRA_ENV` knob added one variable to the driver's plan. It
asserts that every pinned pair stays as the driver set it, and it is
refused together with `AGENTKIT_LIVE_QUALIFY`. No `--debug-file`, no
dropped variable.

```text
AGENTKIT_LIVE_CLAUDE=1 AGENTKIT_LIVE_CAPTURE_DIR=<scratch>/run-exp \
  AGENTKIT_LIVE_EXECUTOR_MODEL=sonnet AGENTKIT_LIVE_ADVISOR_MODEL=opus \
  AGENTKIT_LIVE_EXTRA_ENV=CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1 \
  cargo test --locked -p agentkit-claude --test live_advisor -- \
  --ignored --nocapture --exact live_plain_chat_turn_consults_the_vendor_advisor
argv: as run 5, without --advisor
settings.json: {"advisorModel":"opus"}
env: CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1
     CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
     CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1
```

- **The gate opened.** The model did not answer `NO_ADVISOR`. It called the advisor: a `server_tool_use` named `advisor` (`caller: {type: "direct"}`), then an `advisor_tool_result`. The variable opens the CLI's gate while nonessential traffic stays off.
- **No advice came back.** The result block's content was `{type: "advisor_tool_result_error", error_code: "overloaded"}`. The adapter reported one `AdvisorConsulted` with outcome `error` and code `overloaded`. The test's bar needs `advice` or `redacted`, so it FAILED on that assertion. The turn itself completed: `success`, `terminal_reason: completed`, `num_turns: 1`, answer `Paris.`, exit 0, empty stderr. There were no protocol violations, no ignored frames and no warning frame. One run cannot tell a transient overload from a systematic answer to this launch.
- **Stream shapes match run 3.** The same 18 frames came in the same order. Each block arrives in its own `assistant` frame, all three frames share one message id, and the result block also arrives whole in a `content_block_start`. Only the result content differs (`error_code` in place of `encrypted_content`). This is the first live `advisor_tool_result_error`.
- **Tokens.** None landed on the advisor. `usage.iterations` held two `message` entries and no `advisor_message`. `modelUsage` named only `claude-sonnet-5-5`, and `total_cost_usd` 0.0097392 equals its `costUSD`. The executor's counters were input 4, output 32, cache read 2257 and cache write 2320.
- **Nonessential traffic.** Without a debug log, no fetch can be seen, so this is inference only. The init frame differs from run 3's (variable dropped) in ways the nonessential-traffic variable explains:
  - `analytics_disabled: true` and `product_feedback_disabled: true` (run 3: both `false`);
  - no `cc-plugin-telemetry` or `cc-plugin-easel` plugin, and no `web-fetch` agent (run 3 had all three).

  No init frame from runs 1 or 5 was kept to compare with. This suggests the variable did not turn those features back on. Whether the advisor path itself made a nonessential fetch is not observed. In the 2.1.336 bundle, `O1()` returns before the `tengu_sage_compass2` lookup when the variable is set, so the gate itself needs no feature fetch.
- **Replay:** `rust/crates/claude/tests/live_fixture_replay_2_1_340.rs` (`advisor_error_is_reported_once_with_its_code`, `advisor_error_spends_no_advisor_tokens`).

### Run 7: qualifying, the advisor gate pinned

One run, owner-approved. The driver now pins the gate variable on advisor
turns, so no diagnostic knob was set. `AGENTKIT_LIVE_QUALIFY=1` refused the
knobs and checked that both variables are pinned.

```text
AGENTKIT_LIVE_CLAUDE=1 AGENTKIT_LIVE_QUALIFY=1 \
  AGENTKIT_LIVE_CAPTURE_DIR=<scratch>/run-qual \
  cargo test --locked -p agentkit-claude --test live_advisor -- \
  --ignored --nocapture --exact live_plain_chat_turn_consults_the_vendor_advisor
argv: as run 6
settings.json: {"advisorModel":"opus"}
env: CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1
     CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
     CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1
```

- **PASS.** One `AdvisorConsulted` with outcome `redacted` (`advisor_redacted_result`), answer `Paris.`, `success`, one turn. No protocol violations, no ignored frames.
- **Tokens.** Executor counters: input 4, output 32, cache read 2259, cache write 2364. Advisor (`advisor_message` iteration, `claude-opus-5-5`): input 3841, output 133. `total_cost_usd` 0.0278764 is the executor's 0.0098524 plus the advisor's 0.018024, so the cost includes the advisor while the top-level token counters do not.
- **Advice stayed encrypted**, so the plain-text shape is still unseen.
- **Replay:** `plain_advisor_gate_pinned.ndjson` (`qualifying_run_reports_one_redacted_consult`, `qualifying_run_keeps_advisor_tokens_apart`). Paths, `credential_expires_at` and the encrypted advice are redacted.

## Why the flag cannot help: the CLI bundle

This was read without a model call. 2.1.336's bundle yields readable
JavaScript; 2.1.340's does not, so for 2.1.340 the reading below is a
prediction that run 5 confirms.

- **The flag.** `--advisor <model>` is a hidden option: "Turn on the advisor tool with this model (alias or full ID)". It has `.hideHelp()` and is absent from `claude --help`. The installed 2.1.336, 2.1.337, 2.1.339 and 2.1.340 bundles all carry it. 2.1.335 is not installed, so whether it has the flag is unverified.
- **One gate covers both inputs.** The flag and the settings key are read inside the same gate: `if (O1()) { r = options.advisor; …; model = r ?? K7r() }`. `K7r()` returns the `advisorModel` setting, also only when `O1()` holds. The flag wins over the key. With the gate closed, neither input is read and nothing is logged, which matches run 2.
- **The gate.** `O1()` first requires `Zdo()`, which is false under:
  - `CLAUDE_CODE_DISABLE_ADVISOR_TOOL`;
  - a provider other than first-party or the Anthropic AWS/GCP routes;
  - other terms not read here.

  Next, `CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL` opens it outright. Otherwise it is the remote feature value `tengu_sage_compass2`, whose default for first-party is `{enabled: false}`.
- **Which term closes.** The CLI's on-disk feature cache holds `tengu_sage_compass2: {enabled: true}`, yet the gate was closed with the variable set and open without it. The bundle reading alone could not say which term the variable closes. Run 6 answers it, if 2.1.340's `O1()` has 2.1.336's shape. With `CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1` the gate opened while nonessential traffic stayed off. `Zdo()` is checked before that variable, so `Zdo()` held. The term the nonessential-traffic variable closes is therefore the `tengu_sage_compass2` lookup.
- **What else the experimental variable does (2.1.336).** Besides opening `O1()`, the same variable (`Wu()`) skips three model checks:
  - the base model must have an advisor rank (`PSe`), else the warning "Advisor disabled … has no advisor rank";
  - the advisor model's own rank floor (`Zy`);
  - the advisor must be at least as capable as the base model (`kut`).

  It does not skip `Zdo()`, the advisor model's availability check (`e_`) or the server. When the server refuses the advisor beta header or entry, the CLI retries once without the advisor and turns it off for the process or host (`[advisor] the server refused the advisor …`). The 2.1.340 bundle carries the same variable and warning strings, but its code is not readable.

## Stream shapes (diagnostic runs 3, 4 and 6)

These come from diagnostic launches, so the parser is pinned to
real shapes even though no host may use them yet. Replay:
`rust/crates/claude/tests/live_fixture_replay_2_1_340.rs`.

- `server_tool_use` with `name: "advisor"` and `caller: {type: "direct"}`, then `advisor_tool_result` with `content.type: "advisor_redacted_result"`.
- Each block arrives in its own `assistant` frame, and all three frames (tool use, result, text) share one message id.
- The result block also arrives whole in a `content_block_start`.
- The advisor's tokens appear only in `usage.iterations`, as an `advisor_message` entry with `model: "claude-opus-5-5"`, and in `modelUsage`. The top-level counters exclude them. `total_cost_usd` includes them: executor 0.0099074 + advisor 0.018664 = 0.0285714.
- No consent prompt for `opus` or `fable`.
- Run 6 added the error shape: `advisor_tool_result` with `content: {type: "advisor_tool_result_error", error_code: "overloaded"}`, framed the same way. A failed consult adds no `advisor_message` iteration and no `modelUsage` entry.

## Still unverified

- Exact resume of a session holding advisor blocks, with the advisor turned off.
- Plain-text advice (`advisor_result`). `advisor_redacted_result` (run 3) and `advisor_tool_result_error` (run 6) were seen.
- First-use consent on an account that has not used the advisor before.
- An advisor on `OwnedMcpChat` and `Coding` turns.
- Whether run 6's `overloaded` was transient. Run 7, one run later, returned advice.

## Consequences

1. `ClaudeSupportMatrix::snapshot` marks `advisor-model` `Supported` on
   exactly 2.1.340, `Capable` on other versions at or above
   `ADVISOR_FLOOR` (now 2.1.336), `Unsupported` below it and `Unknown` for
   an unknown version. `RECORDED_QUALIFIED` stays flag-only and does not
   list it.
2. The launch pins `CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1` on
   advisor turns only; argv and the advisor-less environment are unchanged.
3. Hosts that gate on the capability, such as OneMind, admit an advisor on
   2.1.340 again after re-vendoring.
