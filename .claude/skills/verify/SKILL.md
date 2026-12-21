---
name: verify
description: Show that a change to AgentKit works by exercising the changed part, not only by reading it. Use before calling a change done or opening a pull request.
---

# Verify a change

`scripts/check.sh` only proves formatting, layering and lint. This skill is the
behaviour check. Report what you ran with its output; say plainly what you did
not run.

## Set up from a fresh clone

```bash
bun install --frozen-lockfile
```

The Rust toolchain installs itself from `rust/rust-toolchain.toml` on the first
cargo command. Run cargo from `rust/`, bun and node from the repository root.

## Exercise the part you changed

| You changed | Run |
|---|---|
| A Rust crate | `cd rust && cargo test --locked -p agentkit-<crate> <filter>` |
| A wire DTO, the schema bundle or the TypeBox mirror | `bun run contracts:check` |
| `packages/contracts` or `packages/core` | `bun test packages/<pkg>` |
| `packages/client` or `packages/react` | `bun run build:fixture`, then `bun test packages/<pkg>` |
| The Node-API binding or `packages/native` | `bun run --cwd packages/native build:native`, then `AGENTKIT_REQUIRE_NATIVE=1 bun test packages/native` and `bun run smoke:node` |
| A layer rule or a dependency between crates | `bun run check:arch` |
| An exported TypeScript or Rust type | `bun run check:api`, `bun run check:rust-api` |
| The coding agent example or the coding tool pack | `bun run test:coding-agent` |

For each change:

1. Run the narrowest command that reaches the changed code and show it passing.
2. Try one case that should fail (bad input, a denied tool call, a missing
   row) and show that it fails the way the code says it should. If no test
   covers that case, add one.
3. A changed port needs its conformance suite run against both the in-memory
   twin in `testkit` and the real adapter.

Then, on a committed tree, run `node scripts/merge.mjs --base origin/master`
and report its summary line.

## Limits

- Tests marked `#[ignore = "live: ..."]` and `scripts/live/` spend tokens on
  real providers. They are not part of verification unless the owner asks.
- A check that did not run is reported as not run, never as passed.
- Report a step that is slow or flaky instead of retrying it silently.
