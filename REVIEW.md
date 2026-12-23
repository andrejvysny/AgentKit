# Review rules

For a reviewer, human or agent, reading a change to AgentKit. `CLAUDE.md` has
the rules a change must follow; this file says what a finding is worth.

## Important

The failures that cost the most here, so a change that risks one is Important:

- A turn with two execution owners, or a governed effect (staging, receipt,
  approval) that works for the model loop but not for a vendor runtime.
- A wire change where the Rust DTO, `schema_bundle.json` and the TypeBox
  mirror disagree, or a public API change that breaks OneMind without saying so.
- A sandbox, egress or approval check that a tool call can get around.
- Lost or double-applied durable state: tasks, attempts, leases, receipts,
  a `SCHEMA_VERSION` bump without the downgrade tests.
- A new entry in `rust/scripts/arch-allowlist.json` or
  `scripts/known-failures.json`, or a test skipped, ignored or weakened.
- A credential in a log, an error, a receipt or a test fixture.

## Evidence

A claim about behaviour names the file and line that shows it. "This could
break X" without the path through the code is a question, not a finding.

When one pattern repeats, report it once and list the places.

For changed code, check what broke there before: `git log --oneline -- <path>`
and the ADR the area cites.

## Skip

- `bun.lock`, `rust/Cargo.lock`, `docs/rust/api/*.api.md` and other baselines,
  beyond checking that the change explains them.
- Anything `cargo fmt`, clippy, `check:arch`, `check:api` or biome reports.
  The gates own those.

## Nits

Style and naming are Nit. Report at most five, and none if there is an
Important finding. Nits cause review rounds without making the change safer.
