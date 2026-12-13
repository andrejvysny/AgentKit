# ADR 0055: Sandbox protocol v3 compatibility boundary

Status: proposed, implements B01 and B02 on 2026-12-13.
Amends [ADR 0038, decision 16](0038-agent-sandbox-workspaces.md),
[ADR 0039](0039-sandbox-track-b-server-backend.md), and
[ADR 0054](0054-sandbox-dispatch-fencing.md).

## Context

The published AgentKit baseline uses protocol v1. Two independent changes
then used the number v2: this repository's dispatch fencing, and the parallel
feature branch adding find, search, unpack and launcher describe. Version
equality therefore cannot prove wire compatibility. In particular, that
feature branch's exec and write messages do not carry the v2 fencing fields.

## Decision

B02 uses protocol v3 for the reviewed fencing contract already implemented by
ADR 0054. The guest and adapter must report exactly v3 in `hello`. Every launcher
request carries a `v3_`-prefixed type tag. An older client cannot name one
of these tags, and an older launcher rejects them as unknown before the
request can run. There is no downgrade or compatibility mode.

The compatibility matrix is:

| Peer pair | Result |
|---|---|
| v1 host and v3 guest, either direction | Refuse at guest hello |
| either v2 variant and v3, either direction | Refuse at guest hello |
| v1 with either v2 variant | Refuse at guest hello |
| v2 fencing with v2 feature branch | Not a supported pairing; do not infer compatibility from the shared number |
| matched v3 adapter and guest | Accept after generation, image and channel-token checks |
| v1/v2 launcher and v3 adapter, either direction | Refuse unknown request type before effects |

The only enabled guest operations that can create effects are `exec` and
`write`; both require a current epoch and a fresh, single-use guest permit.
`cancel` can stop an already accepted operation and remains available for
reconciliation. `read`, `list`, `status`, `output`, `usage` and `shutdown` do
not create new workspace content. The parallel branch's `unpack`, plus any
patch or Coding mutation, is deferred until it independently carries the
fence and permit contract and has authorization/receipt coverage. `find`,
`search` and launcher `describe` are deferred from this wire revision.

The release unit is the matched adapter, launcher, guest binary and image.
Consumers update their AgentKit dependency and image pins together; no old
image is accepted by a v3 adapter.

## Consequences

Protocol v3 breaks compatibility deliberately and requires a coordinated
image and host upgrade. A mixed installation cannot silently run unfenced
mutators. Deferred operations remain unavailable until reviewed and versioned
as a compatible protocol change.

## Rollout and recovery

1. Drain running jobs with the old launcher and retain the verified old
   image and data volumes. Reconcile open receipts and prove stop before
   replacing any component. Quarantine volumes whose stop cannot be proven.
2. Build the guest, adapter and launchers together. Record the source commit
   and artifact digests. Probe the actual launchers and guest, including an
   attempted connection from a previous client. Do not select the new
   backend for a workspace while an incompatible machine is still running.
3. Before enabling new starts, recheck saved grants. New Standard and
   Sensitive workspaces start offline. Development registries require a
   host opt-in and owner approval. These defaults leave existing grants
   intact. Revoke obsolete grants and verify old tunnels close.
4. Only reattach a retained volume to a compatible, authorized image.
   Disable new starts on rollback. Preserve stop, reconciliation and
   recovery, and never retry an operation with unknown delivery. If no
   compatible release remains, keep the workspace unavailable for writes.

## Authority at the product boundary

An automatic edit permission does not confer export permission. The
sandbox tool guard presents the preview and the execution path checks the
one-use answer against the approved content even under Full Access. The
host file store must deduplicate repeated delivery for one execution.

Host-selected computer identities use a separate key namespace. New
disposable identities require a unique run ID. Personal computers need a
tenant-qualified owner, and project computers require current membership.
The host must close admission and reconcile exports before discard. The
service verifies the expected storage ID and proves stop under lease.
Legacy workspace keys remain untouched. Host integration must explicitly
select this lifecycle before advertising disposable execution.
