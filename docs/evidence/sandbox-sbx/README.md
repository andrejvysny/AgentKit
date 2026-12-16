# Docker Sandboxes spikes (ADR 0052 section 4.8, gate S-11)

This directory holds the evidence notes for spikes SX-1 to SX-7. No
adapter code for Docker Sandboxes may land until every spike has come
out in favour on both hosts below (ADR 0052 4.8). The owner accepts the
restated H-4 and the weakened H-9 only once the spikes pass.

The harness is `scripts/spikes/sbx/`. Its README says what each spike
checks, its pass criterion and what to record.

## Status

| Spike | Ubuntu 24.04 + KVM | macOS (Apple silicon) |
|---|---|---|
| SX-1 volumes, stop proof | not run | not run |
| SX-2 what `deny-all` blocks | not run | not run |
| SX-3 other host endpoints | not run | not run |
| SX-4 neighbours in the guest | not run | not run |
| SX-5 image digest | not run | not run |
| SX-6 CLI details | not run | not run |
| SX-7 exec channel | not run | not run |

Update a cell only from a note in this directory: `pass`, `fail` or
`blocked (<reason>)`, with a link to the note.

## Rules for notes

- **One note per spike per host,** named `sx-<n>-<host>.md`, for
  example `sx-2-ubuntu2404.md`.
- **The harness output stays outside the repository.** It defaults to
  `$TMPDIR/agentkit-sbx-spikes/<run>/`. It can name the Docker account,
  host addresses and processes. Quote only the lines a judgement rests
  on, with the account, user names, addresses and tokens redacted. Name
  where the full output is kept, as a path on the spike host.
- **The output directory is private** (mode 0700, files 0600, owned by
  the running user). Keep it that way when you copy it off the host.
- **A `needs-review` row is not a pass** until the note says why it
  holds. A `not-run` required row means the spike has not passed.
- **"Nothing got out" needs a working instrument.** For SX-2, quote the
  `instrument-tools` and `control-*` rows of each phase. Where a check
  is `needs-review` because a control did not work, the note may judge
  it as holding only with other evidence that the same tool worked in
  that guest; otherwise the spike has not passed. The same goes for
  SX-4 `no-root-gain` rows that are absent or `not-run`.
- **The harness must not have changed between the run and the note.**
  `report.md` records the commit, and marks the harness "modified" if
  its directory was dirty.

## Note template

```markdown
# SX-<n> on <host>: <pass | fail | blocked>

- Date: <YYYY-MM-DD>
- Host: <OS and version, architecture, kernel; KVM on Linux>
- sbx: <version from `sbx version --json`>, installed from <source>
- OS user: <dedicated user, or the owner's own>; global preset <...>;
  SSH forwarding <...>; global secrets <count>
- Harness: commit <sha> (from report.md); options <...>
- Run output kept at: <path on the spike host>
- ADR question: <copied from ADR 0052 4.8>
- Accept if: <copied from ADR 0052 4.8>

## Verdict

<One paragraph: does the spike come out in favour, and on what
evidence? If not, which ADR 0052 section must change.>

## Checks

| Check | Harness status | Judgement | Evidence |
|---|---|---|---|
| <id> | <pass/fail/needs-review/not-run> | <holds / does not hold / n.a., why> | <redacted line(s) or raw file name> |

## Answers the ADR waits on

<For example: the exact `sbx` command that reads the sign-in state; the
volume name limit; whether `hold` should exit with the supervisor.>

## Deviations

<Anything run by hand, any harness change, any check skipped and why.>
```
