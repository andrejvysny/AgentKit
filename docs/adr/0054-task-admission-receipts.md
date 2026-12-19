# ADR 0054: Task admission receipts that survive task deletion

Status: accepted (2026-12-15, owner decision D13 of the OneMind proactive
watches plan). Work item AGENTKIT-233, first slice of AGENTKIT-99.

## Context

A consumer that admits AgentKit tasks from its own database (an outbox row,
a pending intent) runs two transactions in two files. If it crashes after
the AgentKit task commits but before it records the link, recovery must
decide whether to submit again. Reading `tasks` is not enough:

- Generic `submit` replays a duplicate task id when kind and scope match and
  never compares the payload.
- `agent_admissions` exists only on the teammate path and cascades on task
  delete.
- `delete_by_scope` and `delete_chat` remove settled tasks.

So "admitted, then deleted" looks identical to "never admitted", and a
resubmit can run the same work twice.

## Decision

1. `agentkit-engine` declares a port, `AdmissionReceiptRepository`, with
   `admit_with_receipt(input, key)` and `lookup_admission(key, digest)`.
   The task store implements it, because the receipt and the task row must
   commit together. `AgentHost::submit_receipted` wraps it with the same
   no-executor refusal as `submit`.
2. A receipt is immutable: admission key, envelope digest, task id, kind,
   scope, admission time. It is written in the task insert transaction.
3. The envelope digest is `canonical_sha256` over kind, scope, payload,
   dependencies and parent (`admission_envelope_digest`). Task id, priority
   and timing are excluded, so a retry with a fresh task id still matches.
4. Admission outcomes: `Admitted`, `Replayed` (same digest; nothing written,
   the task may be absent if deleted) or `Conflicting` (different digest;
   nothing written). A task id that already exists without a receipt is
   refused as a duplicate, never adopted.
5. Lookup outcomes: `Matching` (task may be absent), `Conflicting`,
   `ProvenAbsent`. A store fault is the fourth outcome, "unavailable", and
   travels as `Err`. Consumers must treat it as unknown, never as absent.
6. Storage: SQLite table `task_admission_receipts`, schema version 26, with
   no foreign key to `tasks`. No code path updates or deletes a receipt.
7. Retention: receipts are kept for the life of the database. Rows are
   small (one per admission). A later retention policy must be explicit,
   consumer-scoped and must never remove a receipt whose consumer may still
   reconcile it.

## Consequences

- OneMind's proactive watches reconcile pending intents by lookup, and send
  `ProvenAbsent` only to resubmission. A deleted admission replays.
- The in-memory twin in `agentkit-testkit` implements the port on
  `InMemoryTaskRepository`; the conformance suite
  `conformance::admission_receipts` runs on both. Survival across deletion
  and reopen is tested on the SQLite store only, the twin has no deletion
  path.
- Downgrade tests that rebuild older files drop the new table.
- Existing `submit` and teammate admission are unchanged.
