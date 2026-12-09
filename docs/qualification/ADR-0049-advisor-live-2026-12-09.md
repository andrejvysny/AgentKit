# ADR 0049 live check: the Claude CLI advisor under the native launch

Date: 2026-12-09. CLI: `claude` 2.1.340. Host: macOS, Apple Silicon.
Account: owner's Claude subscription (`apiKeySource: none`). Executor
`sonnet`. Run on owner request.

Result: **FAIL.** Under the driver's `PlainChat` launch the CLI never offers
its advisor, whether the model comes from `advisorModel` in the pinned
`--settings` file or from `--advisor <model>` on the command line. The cause
is the pinned `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, which the owner
keeps. `advisor-model` is now `Unsupported` on every observed version
(`agentkit_claude::discovery`), and `RECORDED_QUALIFIED` stays empty.

Harness: `rust/crates/claude/tests/live_advisor.rs`
(`live_plain_chat_turn_consults_the_vendor_advisor`, ignored, runs only with
`AGENTKIT_LIVE_CLAUDE=1`). Every run used the driver's own plan:
`--setting-sources ""`, `--safe-mode`, `--tools ""`, `--disallowedTools
mcp__*`, `--max-turns 1`, `--model sonnet`, and the pinned environment
`CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1`,
`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`. The prompt asks the model to
call the advisor once, and to answer exactly `NO_ADVISOR` when no such tool
exists. Pass means an `AdvisorConsulted` event parsed from the stream and a
completed turn.

## Runs

Runs 1 to 4 were made earlier the same day. Their record is the header of
`live_advisor.rs`, the fixture and its replay test, and the notes handed
to the session that made run 5. Run 5 is the only one this record observed
directly.

| # | Launch | Advisor | Observed |
|---|---|---|---|
| 1 | Driver's launch, unchanged | `advisorModel: opus` in settings | `NO_ADVISOR`; exit 0; no warning frame; empty stderr |
| 2 | Run 1 plus `--debug-file` | same | No advisor. The debug log has `[servedCatalog] off (essential_traffic)` and `[Bootstrap] Skipped`, and no `[AdvisorTool]` line |
| 3 | Run 2 without `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` | `opus` | Consulted via `claude-opus-5-5`; answer `Paris.` Capture: `rust/crates/claude/tests/fixtures/live-2.1.340/plain_advisor_opus.ndjson` |
| 4 | `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` dropped | `fable` | Consulted via `claude-fable-5-2`; no consent prompt |
| 5 | Driver's launch plus `--advisor opus` (qualifying mode) | `opus`, flag and settings key | `NO_ADVISOR`; exit 0; empty stderr |

Runs 2 to 4 changed the launch, so they are diagnostic and qualify nothing.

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
- **What is not shown.** The CLI's on-disk feature cache holds `tengu_sage_compass2: {enabled: true}`, yet the gate was closed with the variable set and open without it. This reading does not establish which term the variable closes: the feature lookup, or a `Zdo()` term.

## Stream shapes (diagnostic runs 3 and 4)

These come from runs with the variable dropped, so the parser is pinned to
real shapes even though no host may use them yet. Replay:
`rust/crates/claude/tests/live_fixture_replay_2_1_340.rs`.

- `server_tool_use` with `name: "advisor"` and `caller: {type: "direct"}`, then `advisor_tool_result` with `content.type: "advisor_redacted_result"`.
- Each block arrives in its own `assistant` frame, and all three frames (tool use, result, text) share one message id.
- The result block also arrives whole in a `content_block_start`.
- The advisor's tokens appear only in `usage.iterations`, as an `advisor_message` entry with `model: "claude-opus-5-5"`, and in `modelUsage`. The top-level counters exclude them. `total_cost_usd` includes them: executor 0.0099074 + advisor 0.018664 = 0.0285714.
- No consent prompt for `opus` or `fable`.

## Still unverified

- Exact resume of a session holding advisor blocks, with the advisor turned off.
- Plain-text advice (`advisor_result`) and error advice (`advisor_tool_result_error`) shapes. Only `advisor_redacted_result` was seen.
- First-use consent on an account that has not used the advisor before.
- Whether `CLAUDE_CODE_ENABLE_EXPERIMENTAL_ADVISOR_TOOL=1` opens the gate under the native launch. It sits behind `Zdo()`, and adding it would change the pinned environment, which is an owner decision.

## Consequences

1. `ClaudeSupportMatrix::snapshot` marks `advisor-model` `Unsupported` at
   or above `ADVISOR_FLOOR`, with a reason naming the nonessential-traffic
   variable. Below the floor it was already `Unsupported`, and an unknown
   version stays `Unknown`. The driver's plan validation and host admission
   both refuse an advisor target (`capability_unsupported`).
2. Hosts that gate on the capability, such as OneMind, never admit an
   advisor that cannot run.
3. The launch is unchanged: settings key only, no `--advisor`.
