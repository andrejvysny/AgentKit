# ADR 0045: Approval inheritance on fork and rewind

Status: accepted (2026-12-05, owner decision). Builds on ADR 0019 (execution
grants and standing approvals) and ADR 0024 (the sessions context owns the
session metadata rules).

## Context

A session keeps two kinds of durable permission in its chat metadata: the plan
grant (`agentkit.session.execution`, written when the owner approves a plan)
and the standing approvals (`agentkit.session.approvals`, written when the
owner approves a call with "remember"). Both were scoped to the whole chat,
not to a branch of its message tree.

Two cases showed that this is too wide.

- **Fork.** `fork_chat` cloned the whole source metadata. A fork therefore
  started with the source's plan grant (so a plan the owner approved for one
  conversation ran unreviewed in another) and with every standing approval,
  including ones made after the fork point, in a history the fork never had.
  No test covered either.
- **Rewind.** Activating an earlier message, or regenerating a reply, makes a
  sibling branch the active one. A standing approval the owner gave on the
  abandoned branch kept covering calls on the new branch, though the
  conversation that justified it was no longer the one in progress.

## Decision

1. **A grant is anchored to the request's own turn.** When a standing
   approval is written, it records `anchorMessageId`: the last non-placeholder
   message of the run (turn) that raised the request, not the chat's leaf at
   answer time. The leaf can have moved while the approval was pending (a
   rewind, a regenerate), and anchoring there would grant a branch the call
   never came from. If that turn has no such message, or the message is not on
   the chat's current active path, **no grant is written**: the one-time
   approval still proceeds and the "remember" is silently skipped. A new grant
   is never written without an anchor.
2. **A grant applies only on its branch.** A grant covers a call when it is not
   revoked and either has no `anchorMessageId` or its anchor message is on the
   chat's current active path (active, not archived, not a placeholder). Every matching site
   uses this one rule: the run-profile dispatch check in the store, the
   durable-execution gate in governance, and the in-memory twin.
   Governance reads the answer from the new port method
   `SessionRepository::list_standing_approvals`, so the store and the twin
   each apply the rule where the messages are.
3. **A branch switch disables, never deletes.** Activating or regenerating to
   an earlier point turns off the grants anchored on the abandoned branch;
   switching back turns them on again. Grants are never removed by a branch
   switch. `list_approval_grants` keeps returning every grant, revoked ones
   included, and adds a computed boolean `active` using the same rule. The
   flag is a read-time view and is never stored. The result is raw JSON, not a
   typed DTO, so no wire schema changes.
4. **A fork inherits only eligible standing approvals, with provenance.** While
   the fork re-appends the active path up to the fork message, it builds an
   old-to-new message id map of the messages it copied. A source grant is kept
   only if it is not revoked and either has no anchor or its anchor was copied
   (the fork message included). Kept grants get their anchor remapped to the
   copy and an `inheritedFrom: {"sessionId": <source chat id>, "grantId":
   <original grantId>}` field. The `grantId` stays as it was. An anchor that
   was not copied, a placeholder included (a fork drops placeholders), drops
   the grant; it is never remapped to an earlier message.
5. **A fork never inherits the plan grant.** When the source execution state
   carries a plan grant (`grantedPlan`), the fork gets the state a session has
   in plan mode with no grant: `execution_state_for_mode("plan", ...)`, which
   is what session creation writes for a plan-mode profile. Its history is
   empty, so past grants do not travel either. A source without a plan grant
   keeps its execution state unchanged, an explicit mode choice included.
6. **Placeholders are not part of the active path.** `message_on_active_path`
   and the active-path id set ignore placeholder messages (the metadata flag
   `fork_chat` drops), so a grant anchored on one is inactive.
7. **An unreadable approvals list forks as an empty list.** A fork of a chat
   whose approvals list is malformed gets `{"version":1,"grants":[]}`, never a
   verbatim copy. An absent key stays absent. All other metadata keys are
   copied unchanged.

## Consequences

- **Previous behavior.** `fork_chat` copied all metadata, including the plan
  grant and every standing approval, regardless of the fork point. The new
  rules replace that and are covered by the session repository conformance
  suite (run on the SQLite store and the in-memory twin) and by a chat
  integration test.
- **Legacy grants stay active everywhere.** A grant written before this change
  has no anchor, so it applies on every branch of its own session and is
  inherited by every fork (unless revoked). Only grants written from now on
  are branch-scoped.
- **A malformed `anchorMessageId`** (present but not a non-empty string) makes
  the whole approvals list unreadable, which already means "grants nothing".
  It is never read as a legacy grant. One bad record therefore disables every
  grant of that chat; this is deliberate (fail closed) and the fork starts
  clean (decision 7).
- **Write-policy allowances are unaffected.** They are held in memory for the
  life of a run and are not session metadata; this change does not touch them.
- **Single-use and pending approvals are never copied.** A pending approval is
  an agent input, and a fork does not copy pending inputs (unchanged). An
  approve-once answer leaves no grant.
- **A fork's inherited grants are its own.** Revoking one in the fork does not
  revoke the source's, and the reverse.

## Performance

A grant check reads the chat's active-path message ids once (one query) and
tests each anchor in memory; only grants whose digest matches are examined,
and the query runs only when such a grant has an anchor. There is no per-grant
SQL. This holds for the durable-execution gate (via
`list_standing_approvals`), the run-profile dispatch check and
`list_standing_approvals` itself. The in-memory twin computes the same set.
