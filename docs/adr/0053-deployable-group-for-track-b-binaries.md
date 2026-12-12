# ADR 0053: Deployable group for the Track B binaries

Status: accepted (2026-12-10, owner). Amends the layer
rules of [ADR 0021](0021-layered-crate-architecture.md) and the crate
placement in [ADR 0039](0039-sandbox-track-b-server-backend.md). Work
package AK-X.2 of the AgentKit target architecture (revision 3), decision
AK-D6.

## Context

ADR 0039 placed the Track B sandbox crates in layer 4 next to the driven
adapters: `agentkit-sandboxd` (guest supervisor, bin + lib),
`agentkit-egress` (host-side CONNECT proxy, lib) and
`agentkit-sandbox-launcher` (fixed-template container service, bin + lib).
`check-arch` treated them like any other adapter, so nothing stopped a
library crate from linking a process that runs with other privileges. The
launcher is the only holder of the Docker or Podman socket, and `sandboxd`
runs as PID 1 inside the container. Both need a deployment boundary of their
own and may follow their own release cadence.

The target architecture keeps the library side (the `workspaces` context,
the `SandboxBackend` port, the `sandbox-container` client, `toolpacks-sandbox`
and `sandbox-proto`) and names `sandboxd`, `egress` and `sandbox-launcher` as
deployables. A separate repository is not justified while deployment cadence
and maintainers are shared.

## Decision

1. `LAYERS` in `rust/scripts/check-arch.mjs` gains a group outside the
   numbered layers, `deployable`, holding `agentkit-sandboxd` and
   `agentkit-sandbox-launcher`. `agentkit-egress` stays in layer 4 (see
   "Egress stays a library" below).
2. **R14.** A deployable depends only on layer-1 crates and `agentkit-sys`.
   No library crate (layers 1–6 and `agentkit-testkit`) depends on a
   deployable. The finding id is `R14 <from> -> <to>`.
3. Dev-only edges are exempt, as for every graph rule. Integration tests of
   a library crate may still run a deployable in-process (for example
   `sandbox-container` runs `sandboxd` behind a fake launcher).
4. Deployables keep the source rules: R5 (no globs at the crate root, no
   `#[path]`, no process-global mutable state outside `agentkit-sys`). The
   inner-layer bans (R1) and the file-size budget (R12) do not apply, as
   before.
5. The protocol between deployables and the library stays in
   `agentkit-sandbox-proto` (layer 1), the only crate both sides share.

R13 of ADR 0021 (the allowlist shrinks) is unchanged; the new rule is R14.

## Consequences

- A library crate that needs something a deployable defines must get it
  from layer 1 (or `agentkit-sys`), not from the deployable.
- `check-arch` reports R14 in its per-rule summary.
- The rule finds no edge in today's tree.
- Release versioning for deployables stays the workspace version until a
  second deployment exists.

## Egress stays a library

The target architecture lists `agentkit-egress` as a deployable. In the code
it is a library: ADR 0039 runs the egress proxy inside the server process,
and `agentkit-sandbox-container` starts an `EgressProxy` per machine and maps
its config, ports and denial types. Putting egress in the deployable group
made R14 report `agentkit-sandbox-container -> agentkit-egress`, which would
leave the gate red. This ADR therefore keeps `agentkit-egress` in layer 4.

Owner decision (2026-12-10): egress stays a library in layer 4. No second
deployment needs it out of process today, and a split would add a protocol
without a consumer. If egress should become its own process later, move
the types the client needs (`EgressConfig`, `Target`, `DenialReason`, the
ports) into `agentkit-sandbox-proto` or another library crate, run the proxy
out of process, and then add egress to the deployable group in a later
change.
