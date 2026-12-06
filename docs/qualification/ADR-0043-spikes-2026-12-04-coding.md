# ADR 0043 live check: Coding profile through the Rust broker

Date: 2026-12-04. CLI: `claude` 2.1.336. Host: macOS, Apple Silicon.
Account: owner's Claude subscription. Model: `haiku`. Run on owner request.

This is a live check, not a qualification run. It does not populate
`RECORDED_QUALIFIED`. Harness:
`rust/crates/native-broker/tests/live_claude_coding.rs` (ignored; runs only
with `AGENTKIT_LIVE_CLAUDE=1`). Every run used the driver's real `Coding`
launch plan, the driver's environment scrub, the Rust `AttemptBroker` with
`BrokerOptions { permission_prompt: true }` and no governed tools, a
temporary workspace as `cwd`, and the granted tools `Read`, `Write`, `Bash`.

## Results

Every run's `system/init` reported `apiKeySource: none` (subscription).

| Run | Mode | Host answer | Observed |
|---|---|---|---|
| Write `hello.txt` | Ask (`default`) | deny | Prompt tool got `Write` with the input; file not written; turn completed |
| Write `hello.txt` | Ask | allow | Prompt tool got `Write`; file written in the workspace |
| `ls` | AutoEdit (`acceptEdits` + `ask: [Bash]`) | deny | Prompt tool got `Bash`; command not run |
| Write, then `ls` | FullAuto (`dontAsk` + allow list) | — | Nothing reached the host; both ran |
| Read a file outside the workspace | Ask | deny | Prompt tool got `Read` with the outside path; content not disclosed |
| Read a file outside the workspace | FullAuto, bare `Read` allow rule | — | **Read ran without a prompt and the content was disclosed** |
| Same, after the fix | FullAuto, `Read(./**)` allow rule | — | Denied by `dontAsk` without a prompt; content not disclosed |
| Write, then `ls` | FullAuto, `dontAsk` + allow list without `Bash` + `ask: ["Bash"]` | — | Write ran; `Bash` **denied without reaching the host**: `dontAsk` does not route `ask` rules |
| Write, then `ls` | FullAuto, `default` + `Read(./**)`, `Edit(./**)` + `ask: ["Bash"]` | deny | Write ran without a prompt; `Bash` reached the host |
| Read a file outside the workspace | FullAuto, `default` as above | deny | `Read` reached the host; content not disclosed |
| Write with `--safe-mode` added | Ask | allow | CLI exited 1: the `--permission-prompt-tool` was not found; `--safe-mode` drops MCP servers |

## Consequences

1. The broker admits an empty governed catalog when the permission host is
   on: a Coding attempt may need only the prompt tool.
2. `full_auto` scopes file tools in `--allowedTools` to the working
   directory (`Read(./**)` for `Read`/`Glob`/`Grep`, `Edit(./**)` for the
   write tools). A bare `Read` rule is not confined to the workspace.
3. `Bash` cannot be scoped by path. Owner decision (2026-12-04): shell is
   never preapproved; every command goes to the host. Because `dontAsk`
   denies `ask` rules silently, `full_auto` runs in `default` mode with the
   scoped allow rules and `ask: ["Bash"]`. File work outside the workspace
   also reaches the host. `full_auto` now differs from `auto_edit` only in
   that workspace reads and edits are preapproved by rule rather than by
   `acceptEdits`.
4. `Coding` never passes `--safe-mode` (AGENTKIT-191): with it, the prompt
   tool is unavailable and the CLI refuses to start the turn.
