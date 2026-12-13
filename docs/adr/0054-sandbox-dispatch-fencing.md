# ADR 0054: Sandbox dispatch fencing on the wire

Status: proposed, implemented for AGENTKIT-204 on 2026-12-13.
Amends [ADR 0038, decision 16](0038-agent-sandbox-workspaces.md)
and [ADR 0039](0039-sandbox-track-b-server-backend.md).

## Context

A machine generation outlives individual writers. A worker can sleep after
renewing its lease, wake after a takeover and still hold a usable channel.
Renewing immediately before dispatch leaves that gap. Checking only the
largest epoch on a command also misses an idle successor.

## Decision

The host treats a lease as reserved until it has installed the writer epoch
and revalidated the same lease. Every grant, ensure and dispatch reaches the
launcher. The launcher serializes its durable maximum with generation changes.
A lower epoch receives `Fenced { current }`. The maximum survives a stop,
storage cleanup and launcher restart. A missing epoch on an old state record
means zero. Commands require positive epochs.

A live channel must acknowledge `Fence` before activation. If the adapter
cannot reach the previous guest, it must prove absence or stop that generation.
A recovery or failed-start `Stop` includes `if_epoch`. The launcher compares
it under the workspace lock so a delayed cleanup cannot stop a successor.
Ordinary generation-based administrative stops retain their existing contract.

Guest protocol v3 requires a fresh `Permit` exchange for each new exec or
write. A permit belongs to one guest session and one epoch. The guest starts
its deadline at issuance and consumes the permit on admission. Epoch changes
revoke earlier authorizations, including work queued behind a lock. Checks
before filesystem changes, spawn and publication serialize with revocation.
A stalled write stream cannot hold the revocation lock. A previously accepted
operation keeps its identity and receipt across an epoch change. Status and
cancellation remain available for adoption.

## Consequences

The extra round trips trade latency for a check at the point of execution.
A host lease with five seconds or less remaining cannot authorize a fresh
dispatch. This duration check avoids comparing host and guest timestamps.
It relies on elapsed guest time for expiry without a successor. If both guest
clocks freeze, only acknowledged revocation or a proven stop establishes a
transfer of ownership. An already running command must still be reconciled
before a new writer starts.

A refusal of the original request before any effect supports a durable
`NotDispatched` receipt. Once preparation may have changed the filesystem,
loss of authority prevents further publication but cannot prove that nothing
happened. Preserve the existing operation and reconcile its outcome.

Protocol v3 records the coordinated compatibility boundary and the operations enabled by this fencing contract; see [ADR 0055](0055-sandbox-protocol-v3.md). Upgrade both launchers, the adapter and the guest image together. The guest
hello rejects a different protocol version. Consumers must refresh their
AgentKit dependency and image pins before enabling the upgraded sandbox.
