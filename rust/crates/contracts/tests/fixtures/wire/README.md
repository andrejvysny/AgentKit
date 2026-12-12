# Wire fixture corpus (AK-C.1)

These files record wire values **as released**. Each test checks that the
current code still defines every recorded value and accepts released shapes.
A new vocabulary value passes without a fixture change. A removed or renamed
value fails.

| File | What it records | Checked against |
|---|---|---|
| `run-frames.json` | Run event frame types (the SSE `event:` name and the `type` field), the run stream's SSE control events, and each frame's shape | `AiRunEventTypeSchema`, `AiRunEventSchema`, `AiRunEventType` (Rust); the TypeBox mirror (TS); `http` source for control events |
| `shapes.json` | `AiToolErrorData`, `ProblemDetailsDto`, `TaskEventEnvelope` shapes | schema bundle (Rust), TypeBox mirror (TS) |
| `warning-codes.json` | `run.warning` `data.code` vocabulary | rows in `docs/contracts.md` "Warning codes" (Rust, TS); the `AiRunWarningCode` union (TS) |
| `error-codes.json` | Tool error phases, tool error codes, sandbox tool codes, `run.failed` provider codes, REST problem codes with their HTTP status | `AiToolErrorPhase` and its schema; source text of `core`, `workspaces`, `toolpacks-sandbox` and `http`; `docs/contracts.md` "Sandbox tool codes" |
| `tool-names.json` | Tool names the built-in packs and contexts offer | The named constant in the owning crate (string literals for `toolpacks-web`, `lsp` and the `core` output-store tools) |
| `task-kinds.json` | Task kinds AgentKit registers | The named constant in the owning crate |

Rust: `rust/crates/contracts/tests/wire_corpus.rs`. TypeScript:
`packages/contracts/tests/wire-corpus.test.ts`. The TS test checks only what
the TypeBox mirror defines and what is documented. Tool names, task kinds and
the Rust-only error codes are checked by the Rust test.

## Shape descriptors

A shape maps a property path (`data.toolCalls[].id`) to a descriptor: the JSON
type (`string`, `number`, `object`, ...), `const:<json>`, `enum:a|b`,
`union:["null","number"]` with sorted arm descriptors, or `any`. A trailing
`?` marks an optional property. A released path must keep
the same descriptor. The one exception is an enum, which may gain members but
must keep its optionality. New properties on released objects must be optional.

## Scope (owner, 2026-12-10)

- The HTTP status is part of the wire guarantee for REST problem codes.
  Clients branch on it, so a changed status is a breaking change, just like
  a renamed code.
- The Rust test may read the source text of higher-layer crates. This keeps
  the contracts crate free of build dependencies on them. It is a test-only
  read and adds no layer edge. Once a value moves into a constant that
  contracts owns, the test checks that constant instead.

## Rules

- Add a value or path when it ships. Never remove or rename one to make a test
  pass. A removal or rename of a released wire value is a breaking wire change
  (OneMind NG-15). It needs its own work package, an ADR and a
  `CONTRACT_VERSION` decision before the fixture changes.
- A failure that says a crate or constant cannot be read means the definition
  moved. Update the locator (`crate`, `name`, `literalIn`), never the values.
- `warning-codes.json` `tsUnion.knownMissing` lists documented codes the
  `AiRunWarningCode` union does not carry yet. This list only shrinks. The TS
  test fails on an entry the union has gained, so the fix removes the entry.
