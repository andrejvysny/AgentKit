# ADR 0042: Advisor consult

Status: accepted (2026-11-30). Adds a second advisor mode beside the review
advisor of `agentkit-agents` (`advisor_review` and the Watchdog). Builds on
ADR 0028 (cache-stable prompt layout), ADR 0031 (deferred tools) and ADR 0037
(delegation contract).

## Context

The goal is higher answer quality without running an expensive model for a
whole turn. A cheap executor (a local model, or a small cloud model) does the
work, and a stronger model advises it at a few points.

The existing advisor is a reviewer. It starts from a fresh context with a
`focus` argument, runs its own read-tool loop (up to 12 provider requests on
the advisor model) and returns JSON findings. It never sees what the executor
saw, so it re-reads the workspace at advisor prices.

Anthropic's advisor tool (`advisor_20260301`) and Claude Code's `/advisor`
show a cheaper pattern: the executor calls a tool, the stronger model gets
the executor's whole transcript in one inference with no tools, and short
plain-text advice comes back as the tool result in the same turn. That tool
runs on Anthropic's servers and only pairs Claude models. AgentKit needs the
same pattern for every provider, local models included.

## Decision

1. **The run loop intercepts the `advisor` tool.** `agentkit-core` declares
   the `Consultant` port, `ConsultRequest`, `ConsultOutcome`, the
   `ConsultFailure` codes and the `advisor` tool definition
   (`core/src/consult.rs`). `RunOptions.consultant` is the per-run consultant.
   When it is set, a call named `advisor` is answered by the consultant, not
   by the registry tool. A plain `Tool` cannot do this, because
   `ToolContext` carries no messages and the store holds raw history, not the
   request after compaction and masking. The request the consultant gets is
   the run's own: the system blocks, the tool definitions, and every message
   so far, including results of earlier calls of the same step.
2. **The consult never runs in a parallel read batch** (`run_parallel.rs`),
   so the earlier calls of its step have finished and are in the snapshot.
3. **The tool takes one optional argument**, `question` (at most 500
   characters). The advisor sees the full transcript either way; the
   question helps weak executors say what they need. The name stays
   `advisor`, which Claude models already know.
4. **A consult is a provider request of the attempt.** It carries the
   turn's dispatch check (the attempt still holds its fence and its selected
   content is still granted), so the transcript never leaves after that
   authority was revoked. It spends one `toolCalls` and one
   `providerRequests` from the attempt's execution budget and ends with the
   attempt's deadline (`execution_time_exceeded`); a consult cut by the
   deadline is cancelled and still reports the usage it spent. `maxUsesPerTurn` counts
   answered consults by occurrence, direct or through `tool_call`, so a
   provider that reuses call ids cannot exceed it.
5. **A failed consult never fails the turn.** It is a failed tool result
   whose `errorCode` is one of `max_uses_exceeded`, `prompt_too_long`,
   `advisor_consent_required`, `too_many_requests`, `overloaded`,
   `execution_time_exceeded`, `cancelled` or `unavailable` (the Anthropic codes
   where one exists). The executor continues without advice.
6. **Harness triggers** (`ConsultTriggers`, all off by default) make the loop
   consult on its own for executors that call too rarely:
   - `failure_streak`: after N consecutive failed tool results with no
     consult in between, the loop issues one `advisor` call before the next
     model request. This is the Watchdog's repeated-failure signal acting
     inside the turn, where the advice can still change the next step; the
     Watchdog's own reviews are unchanged.
   - `before_finish`: when the model answers after a successful write that no
     consult followed, the answer becomes the text of a step that consults,
     and the model answers again with the advice in view. Once per run. Not
     on a provider-held continuation, whose checkpoint is that exact answer.
   - `nudge_step`: from model step N, the first tool result of a turn that has
     not consulted carries one reminder line.
   A harness-issued call is an ordinary `advisor` call with an id starting
   `advisor_h`, so it is stored, shown and counted like any other. The loop
   issues one only when the budget still covers it and the model request
   after it (two `providerRequests`, one `toolCalls`, and at least two
   minutes of deadline), and the consult leaves one minute of the deadline
   for that request: a trigger never turns a finished answer into an
   exhausted budget.
7. **The chat executor owns the consultant** (`chat/src/chat/consult/`). The
   host freezes an `advisor` object into the turn payload:
   `{model, providerId?, providerSnapshot?, maxUsesPerTurn?, maxOutputTokens?,
   contextTokens?, profile?: "standard" | "strict", triggers?: {failureStreak?,
   beforeFinish?, nudgeStep?}}`. Defaults: 3 consults per turn (at most 10),
   2048 output tokens (1024 to 16384), a 200,000-token advisor window. The
   advisor's provider is the snapshot resolved by the host's provider factory,
   else the registered `providerId`, else the executor's provider with the
   advisor's model. An invalid object (`advisor_config_invalid`) or an
   unresolvable provider (`advisor_unavailable`) is reported as a warning and
   the turn runs without the tool.
8. **The advisor prompt is quoted text, append-only.** One system message,
   then one user message holding the executor's instructions and a summary of
   its tools, the transcript with every item quoted inside
   `<transcript>` (tags inside quoted text are neutralized, single items over
   12,000 characters are cut in the middle), and the request last. Replayed
   roles would bring each provider's tool-pairing rules into a cross-provider
   call; quoted text avoids them. Because the instruction comes last, a later
   consult shares the earlier one's prefix and a provider prefix cache hits.
   A prompt that does not fit `contextTokens` is refused with
   `prompt_too_long`, never cut silently.
9. **The executor learns the tool from the system text.** The `standard`
   profile block (timing and weighting guidance) or the `strict` block
   (standard plus "consult before the first state-changing call") is
   appended to the S2 system text. The tool and the block are part of the
   frozen prefix; turning the advisor on or off between turns of a session
   refreezes it once (`prefix_refrozen`). When the advisor joins after the
   session's manifest was fixed, it lands in the deferred catalog like any
   late tool (ADR 0031), but a direct `advisor` call is still answered: the
   harness triggers and the prompt block call it by name. The advisor is
   never deferred by a classification or demoted by a visible-tool bound.
   A consult that fails repeatedly never trips the repeated-failure stop.
   Harness-issued calls take runtime-minted ids, unique in the
   conversation.
10. **Spend goes through the host's usage port.** Before the inference the
   consultant calls `UsageAuthorizer::authorize` with `role: "advisor"`, the
   advisor's provider and model and the estimated tokens; a refusal is
   `unavailable`. Each usage event of the advisor's provider call becomes a
   `run.usage` event of the executor's run with `role: "advisor"`,
   `toolCallId` and the advisor's `providerId`. The durable event sink records
   it under that provider instead of the executor's, and the context-budget
   calibration ignores it.
11. **A host that cannot write the payload sets it per attempt.** The
    session service stages a session turn's payload, and a frozen stanza
    there is native admission only, so a host whose turns go through it
    (OneMind's Code) cannot add `advisor` at admission. Such a host decides
    the advisor once per turn when the first attempt starts, keeps that
    decision durably (without the provider snapshot), and inserts the
    pinned object into each attempt's payload before the chat executor
    runs. Every attempt of a turn then sees the same advisor.
12. **Subagents inherit the advisor.** A child session's descriptor gets the
    parent turn's `advisor` object as `context.advisor`; the child's turns,
    which carry no admission of their own, use it. Only a subagent child
    (host metadata `agentkit.subagent`) reads it: a root session's context
    is set by whoever created the session, never by the host's admission.
13. **What is not decided here.** The REST and TypeScript submit surfaces do
    not carry `advisor` yet; in-process Rust hosts write the payload
    directly. The Claude native lane (`advisorModel` in the per-run settings)
    and Anthropic's server-side `advisor_20260301` stay out until the
    emulated consult is measured.

## Consequences

- A consult costs one advisor inference over the transcript, not a tool loop.
  With caching, the second and later consults of a session mostly read the
  cached prefix.
- A consult interrupted by a crash runs again on the resumed attempt and is
  billed again. A finished consult's result is in the durable history, so it
  is never repeated.
- The advisor sees everything the executor saw, including untrusted tool
  output. Its system text tells it that quoted text is data. The advice
  reaches the executor as a tool result, which the executor already treats as
  data.
- The host decides which advisor may pair with which executor, who may
  consent to sending a local transcript to a cloud advisor, and which models
  get the strict profile and the triggers.
- Amendment (2026-12-08): a host may resolve the advisor's provider to the
  local Claude Code CLI through the advisor-only exception recorded in ADR
  0043. Nothing in the consult changes: it is still one tool-less inference
  on the advisor's `ChatProvider`.
- Amendment (2026-12-08) to §13: the Claude native lane's own advisor
  (`advisorModel` in the per-run settings) is now decided in
  [ADR 0049](0049-claude-cli-advisor-on-native-turns.md). It is the CLI's
  server-side advisor, not this consult: no `Consultant` and no
  `maxUsesPerTurn`. AgentKit only pins the model and reports each consult.
