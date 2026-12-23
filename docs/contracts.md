# Contracts

> **0.8.0 note.** The TypeScript packages `host`, `mcp-client`, `transport-http`, `adapters-memory`,
> `adapters-sqlite` and `runner-local` were deleted ([ADR 0023](adr/0023-retire-typescript-backend.md)).
> References to them below are historical design context, not live code; the source is recoverable
> from commit `a31dcb1` (`git show a31dcb1:packages/<name>/...`). The Rust engine owns these behaviours.

`@agentkit/contracts` is the serialized surface every other package and
every embedding host agrees on. This document covers the run-event
vocabulary, the tool envelope, usage accounting, message content parts, the
task-event envelope, the generic-kind pattern, and the TypeBox conventions
the package is built on.

Source: [`packages/contracts/src/`](../packages/contracts/src/).

## The event vocabulary

Thirteen event types, all discriminated on `type`
([`packages/contracts/src/run-events.ts`](../packages/contracts/src/run-events.ts)):

| Type | Payload (`data`) summary |
|---|---|
| `run.started` | `{ model, toolCount }` — the run began; which model, how many tools were advertised. |
| `run.message.delta` | `{ delta }` — one streamed content chunk. Display-only; not authoritative. |
| `run.message.reasoning-delta` | `{ delta }` — one provider-supplied public reasoning chunk, separate from answer content. The completed turn's `reasoningContent` replaces that turn's accumulated chunks rather than appending them again. |
| `run.message.completed` | `{ content, toolCallCount, toolCalls?, reasoningContent?, finishReason? }` — the authoritative turn content and tool calls, for streaming and non-streaming providers alike. `finishReason` may be the synthetic `"incomplete"` (see `stream_incomplete` below): the stream ended before the provider said why, and defaulting it to `"stop"` is what made a half answer look final. |
| `run.tool.preparing` | `{ toolCallId, toolName, argsBytes, step }` — a tool call the provider is still streaming: emitted when the call first appears, then on argument growth at most every 2 s per call. Informational; never authorizes or starts the tool and always precedes that call's `run.tool.requested`. Providers report it with `ProviderEvent::ToolCallProgress { id, name, args_bytes }` on every fragment; the run loop throttles. A run event only, never a conversation record. |
| `run.tool.requested` | `{ toolCallId, toolName, argumentsJson }` — a tool call was announced, before execution. |
| `run.tool.running` | `{ toolCallId, toolName }` — execution started. |
| `run.tool.succeeded` | `{ toolCallId, toolName, resultJson, sources, truncated, warnings, status?, summary?, modelResultJson? }` — the tool ran and reported success (or `partial`). `resultJson` is the full data; `modelResultJson` is the slim envelope fed to the model. |
| `run.tool.failed` | `{ toolCallId, toolName, errorMessage, errorCode?, modelResultJson?, status? }` — the call failed, was skipped (cap), or was cancelled. `modelResultJson` is present only when the tool actually ran and reported failure. |
| `run.warning` | `{ code, message, pass?, reason? }` — a non-fatal condition; see the warning-code table below. `pass`/`reason` carry pass context (set by `retry_pass`). |
| `run.usage` | `{ callId, attempt, step, model, promptTokens?, completionTokens?, totalTokens?, source, finalForCall }` — token accounting for one provider call. See "usage" below. |
| `run.context.compacted` | `{ summaryId, tokensBefore, tokensAfter, coveredMessages, reason }` — an agent-session turn compacted older history into a derived summary before its pass. `reason` is `threshold` or `manual`. Host-emitted, additive; canonical history is untouched. See [ADR 0017](adr/0017-context-assembly-and-compaction.md). |
| `run.verification` | `{ pass, status, deficiencies }` — the outcome of one post-run verification. `pass` is 0 for the run's own answer, then 1, 2, … per correction pass; `status` is `pass`/`partial` from the host's `DeficiencyReport`, or `unavailable` when the hook threw or answered `null`. **Emitted only under the correction harness** — a single-shot verification writes nothing, so absence is not evidence a run went unverified. See [`docs/ports.md`](ports.md#verification). |
| `run.progress` | `{ phase, step }` — what a streaming provider is busy with: `reasoning`, `generating` or `tool_args` (the kind of its latest delta). Emitted on provider activity when the phase changed since the last report, else at most every 5 s while no other event was persisted. Informational; a run event only. |
| `run.input.applied` | `{ inputId, kind, step }` — a durable input was placed before provider step `step` (1-based). `inputId` is the input's idempotency key; `kind` is an open vocabulary, today only `"steer"`. |
| `run.waiting` | `{ requestId, toolCallId, toolName, step, prompt, expiresAt? }` — the run paused for human input; the task parks in `waiting_approval` and continues on a later attempt. **Not a terminal event.** |
| `run.completed` | `{ iterations, finishReason? }` — the run ended with an answer. Carries the same possibly-synthetic `"incomplete"` as `run.message.completed`, or one of the loop's own: `"max_iterations"` (iterations spent) or `"repeated_failure"` (a tool call failed with identical arguments in three separate model steps; see the `repeated_failure` warning). |
| `run.failed` | `{ errorMessage, errorCode? }` — the run ended in a provider or transport error. |
| `run.cancelled` | `{ reason? }` — the run was aborted. |

### Session events (ADR 0016)

`run.input.applied` and `run.waiting` are emitted only when a host uses agent sessions, so plain `runChat`/`TurnRunner` consumers never see them. Both are additive; `CONTRACT_VERSION` is unchanged.

## The v2 base fields

Every event carries these fields alongside `type` and `data`
(`AiRunEventBaseSchema`):

| Field | Semantics |
|---|---|
| `runId` | The run these events belong to. |
| `timestamp` | ISO-8601 emission time. **Not an ordering key** — two events can share a millisecond, and clocks move. |
| `contractVersion` | The `CONTRACT_VERSION` the emitter spoke, so a consumer reading a persisted stream knows which shape it is looking at instead of guessing from the fields present. |
| `eventId` | Unique per event. The key deduplication and acknowledgement use when a stream is replayed or redelivered. |
| `seq` | Strictly increasing within a run. The real ordering key — lets a consumer detect a gap (dropped event) or a reorder, which `timestamp` cannot. |
| `attemptId` | Optional. Groups the events of one attempt when a run is retried, so a replay of attempt 2 is distinguishable from attempt 1. |

`eventId` and `seq` are stamped by `createEventStamper()` in
`@agentkit/core` ([`packages/core/src/events.ts`](../packages/core/src/events.ts)),
never by whoever constructs the event draft — see
[`docs/architecture.md`](architecture.md#event-flow) for how `seq`
stays unbroken across host-driven retries.

### `CONTRACT_VERSION` policy

```ts
export const CONTRACT_VERSION = "0.7.0";
```

([`packages/contracts/src/version.ts`](../packages/contracts/src/version.ts))

Deliberately independent of the npm package version: a packaging-only
release bumps `package.json` and leaves `CONTRACT_VERSION` alone. While the
contract is `0.x`, a breaking change to a DTO bumps the **minor**; from
`1.0.0` on it bumps the **major**. Additive changes never bump either — new
optional fields, new warning codes, new event types are non-breaking;
removing, narrowing or repurposing an existing field is not.

## Warning codes

`AiRunWarningCode` is the recognized vocabulary for `run.warning.data.code`
([`packages/contracts/src/run-events.ts`](../packages/contracts/src/run-events.ts)).
The wire schema keeps `code` an open `Type.String()` for forward-compat; the
TS type narrows it to the union below while still accepting any string.

| Code | Emitted by | Meaning |
|---|---|---|
| `tool_call_cap` | core (`runs/run-loop.ts`) | A turn produced more tool calls than `maxToolCallsPerIteration`; the excess was truncated. Also the `errorCode` on the `run.tool.failed` events for the skipped calls. |
| `tool_call_unparseable` | core provider client, with a run-loop fallback | The provider reported `finish_reason=tool_calls` but no usable tool call could be reconstructed (truncated or garbled tool block). |
| `truncated` | core (`runs/run-loop.ts`) | `finish_reason=length` — the answer was cut off. |
| `max_iterations` | core (`runs/run-loop.ts`) | `maxToolIterations` was reached without a final answer. |
| `sse_parse` | core (`providers/openai-compatible.ts`) | Malformed SSE lines were dropped; the response is likely incomplete. |
| `multimodal_flattened` | core (`providers/openai-compatible.ts`) | A `system`/`tool` message arrived with content parts (only `user`/`assistant` can carry them); the provider client flattened the text parts to a string and dropped the image parts rather than failing the request. **At most one per run** — see [Message content parts](#message-content-parts). |
| `attachment_unresolved` | host (`turn/turn-runner.ts`) | An image part carried a `ref` source the host could not turn into bytes for this pass — no `AttachmentResolver` is wired, or the resolver answered `null`. The part was dropped from what the provider was shown; the stored message keeps the ref. One warning per dropped part. |
| `attachment_budget_exceeded` | host (`turn/turn-runner.ts`) | A `ref` image resolved, but sending it would have blown the pass's attachment budget (per-image bytes, total bytes, or image count). Dropped from the pass, kept in the store. One warning per dropped part; the message names the ref and the cap it hit. |
| `stream_incomplete` | core (`providers/openai-compatible.ts`) | The provider's stream ended without a `[DONE]` sentinel and without any `finish_reason` — an idle proxy cut, a dropped socket. What arrived is a partial answer, and the turn's `finishReason` is the synthetic `"incomplete"` rather than the `"stop"` that would claim it finished. |
| `result_unserializable` | core (`runs/run-loop.ts`) | A tool RAN, but its result could not be turned into JSON (a `BigInt`, a cycle), so the model was fed a failure envelope instead. Its side effects still happened; only the reporting failed. Also the `errorCode` on the matching `run.tool.failed`. |
| `duplicate_tool_call_id` | core (`providers/openai-compatible.ts` and `runs/run-loop.ts`) | One streamed turn produced two tool calls with the same id — real providers do this. The later ones are re-keyed (`<id>#2`, `<id>#3`) so every call keeps a distinct, answerable `tool_call_id`. Emitted in the provider client and, for a host layering its own provider adapter, again in the loop. |
| `tool_late_result` | **reserved — nothing emits it** | A tool that ignored its deadline settling after the run had already reported it as timed out. Today the late result is dropped without an event; the code is declared so a detector can be added without widening the vocabulary. |
| `retry_pass` | host (`turn/turn-runner.ts`) | Written immediately BEFORE a recovery or correction pass. A run is not one pass — the host re-asks after a failed pass (`chat_only`), after a completed-but-empty one with no tool use (`empty_response`), after an empty final reply that followed tool use (`empty_after_tools`: asked once to continue, with its tools and only the steps it has left), after a reply cut at the output limit before it gave an answer or a tool call (`length_rescue`: asked once, with its tools, to take one concrete step at a lower reasoning effort and, when the host set `AgentExecutorOptions::length_rescue_max_output_tokens`, with its output limit raised toward that ceiling, within the model profile's output limit when the profile states one, and within the window; only when the turn has tools, a step left and budget room for one more pass and one more request; a rescue cut at the limit again before an answer or a tool call ends the run with `run.failed` `errorCode: "output_exhausted"`, with or without a ceiling), and once per correction round (`correction`) — and each pass writes its own `run.started` … terminal pair onto the same log. `data.pass` is the 1-based number of the pass about to run, `data.reason` is one of those five. Consumers must treat the run as live again (the terminal event they just saw was the previous pass's) and reset the text streamed so far, the way the host resets the stored answer. `data.keepsToolWork` is `true` for `empty_after_tools`, `length_rescue` and `correction`: the tool calls of the earlier passes ran and stay part of the turn, so consumers keep their tool rows and reset only the text (`chat_only` and `empty_response` follow a pass without tool calls and carry `false`). |
| `tool_schema_unsupported` | Rust (`providers/responses_request.rs`) | The Responses lane left one tool out of the request because its input schema uses a key outside the lane's allow-list or is otherwise not carryable. The message names the tool and the reason (offending key). Never silent. |
| `tool_less_retry` | Rust (`chat/correction.rs`) | The chat-only retry re-asked without tools because the provider error said tools are unsupported. Never emitted for a generic 400/422, or when the provider/settings declare the model tool-capable. The message carries the provider error text. Written right after the `retry_pass` (`reason: "chat_only"`) event. |
| `hook_timeout` | host (`turn/turn-runner.ts`, `turn/hook-deadline.ts`); core (`runs/loop-hooks.ts`) | One of the host's own hooks did not answer inside its deadline (`TurnRunnerDeps.hookTimeoutsMs`), so the turn went on without what it would have contributed — no bindings and no system prompt for `ContextProvider`, one contributor's tools missing for `ToolSetContributor.contribute`. The turn is degraded, not failed. A hook that settles after its deadline is not cancelled; its answer is discarded. `AttachmentResolver` timeouts report `attachment_unresolved` instead, because the outcome a consumer acts on is the dropped part. | Core emits it too, when a `runAgentLoop` observer hook (ADR 0015 §6) outlives `hookTimeoutMs`. The run continues without that hook's observation.
| `hook_failed` | core (`runs/loop-hooks.ts`) | A `runAgentLoop` observer hook (`onRunStart`, `onStepStart`, `onModelResponse` or `onToolResult`) threw. The message names the hook and its index, never the thrown text, and the run continues. A `beforeToolCall` gate that throws or times out does not warn; it DENIES the call (`run.tool.failed`, `errorCode: "tool_hook_denied"`), failing closed. |
| `empty_response` | Rust chat host (`chat/correction.rs`) | The turn completed with an empty final answer. With no tool use: after one tool-less re-ask (`retry_pass`, `reason: "empty_response"`), or, for a `length` cut in a turn that has tools, after a length rescue that ended empty on `stop`. After tool use: when the final reply is empty on a `stop` or `length` end, after one re-ask with tools (`retry_pass`, `reason: "empty_after_tools"` for a `stop` end, `reason: "length_rescue"` for a `length` end; a `length` end the budget has no room to rescue gets no re-ask). A length rescue cut at the limit again before an answer or a tool call is not this warning: the run fails with `errorCode: "output_exhausted"` (since 0.8.0; before, it completed with this warning). A rescue that made a tool call and was then cut empty still completes with this warning. Never for a step-limit (`max_iterations`) or `repeated_failure` end, whose own warning is the notice. Not produced by core. |
| `intent_without_action` | Rust chat host (`chat/correction.rs`, `chat/correction/intent.rs`) | Measure only. The final pass offered tools (a tool-less re-ask does not count), the turn made no tool call (in any of its passes), and its final reply ended on `stop` announcing a next step that nothing ran. The announcement is the final sentence of the last paragraph: an English first-person future cue (`I'll`, `let me`, `I'm going to`) or a Slovak first-person perfective verb, naming an operation on the environment (`run`, `create`, `read`, `search`, `spustím`, `vytvorím`, …). Generic verbs (`list`, `make`, `try`) never count; `check`, `look at`, `find`, `use` (`pozriem sa`, `skontrolujem`) count only with an object such as a file, log or tool. A sentence that gives its own result after a colon is not reported, nor are replies that ask (`?`), offer (`if you…`, `ak chceš`), refuse (`can't`, `nemôžem`) or wait for the user (`once you confirm`); these are read in the last two sentences. No re-ask and no banner; a consumer may offer a Continue action. Not emitted together with `emulated_tool_call`. |
| `emulated_tool_call` | host (`turn/turn-runner.ts`, `turn/emulated-tool-call.ts`) | The model wrote a JSON-shaped tool call as text instead of calling a real tool, so nothing ran. Not produced by core. |
| `context_budget_fallback` | host (`turn/turn-runner.ts`, `context/budget.ts`) | Agent-session turns only. No session `context.windowTokens`, stored model `contextWindowTokens` or provider `maxContextTokens` says how large the window is, so the budget assumed 32768 tokens. Refresh the provider's models or set `context.windowTokens` on the session. |
| `context_trimmed` | host (`turn/turn-runner.ts`, `context/budget.ts`) | Agent-session turns only. The transcript exceeded the window budget (window − reserve − tool definitions), so the oldest whole turns were left out of this pass. The message carries the turns dropped and the estimated tokens. Stored history is untouched. |
| `compaction_failed` | host (`turn/turn-runner.ts`, `context/compactor.ts`) | Agent-session turns only. The summarizer request failed (provider error, non-completed run, empty summary), so the pass fell back to `context_trimmed` trimming. The message carries no model text. |
| `advisor_config_invalid` | Rust (`chat/chat.rs`) | The turn's frozen `advisor` object (payload, or the session descriptor's `context.advisor` for a subagent child) is invalid: no `model`, a `providerSnapshot` whose model differs, or an unknown `profile`. The message names the reason. The turn runs without the advisor tool (ADR 0042). |
| `advisor_unavailable` | Rust (`chat/chat.rs`) | The turn asked for an advisor, but its provider could not be resolved (unknown `providerId`, a snapshot the host's factory refused, or no factory for a snapshot), or the tool could not join the turn's registry. The turn runs without the advisor tool (ADR 0042). A failed consult is not this warning: it is a failed `advisor` tool result with its own `errorCode` (`max_uses_exceeded`, `prompt_too_long`, `too_many_requests`, `overloaded`, `execution_time_exceeded`, `advisor_consent_required`, `cancelled`, `unavailable`). |
| `skill_unavailable` | host (`turn/turn-runner.ts`) | Agent-session turns only. A Skill the session carries over could not be activated (missing, or its revision or content hash changed). The message names the skill id; the turn went on without it. |
| `project_instructions_unavailable` | host (`turn/turn-runner.ts`, `context/instructions.ts`) | Agent-session turns only. An `AGENTS.md` / `CLAUDE.md` in the session workspace could not be read (symlink or outside the root) or exceeded 64 KiB and was truncated. |
| `prefix_refrozen` | Rust (`chat/prefix.rs`) | Agent-session turns only. The frozen prompt head (tools, system text, project rules, core memory or request parameters) differs from the session's recorded prefix, so the record was replaced under a new revision. `data` also carries `revision` and `changed` (names among `tools`, `system`, `rules`, `memoryCore`, `params`). A provider cache restarts from this request (ADR 0028). |
| `tool_choice_downgraded` | Rust (`core/model_profile/request.rs`) | The model profile allows `auto` only, so a `required` or named `tool_choice` was sent as `auto`. The message names what was asked and the profile. |
| `reasoning_effort_unmapped` | Rust (`core/model_profile/request.rs`) | The requested reasoning level has no mapping in the session's model profile; nothing was sent for it. |
| `reasoning_effort_dropped` | Rust (`core/model_profile/request.rs`) | The profile has no channel for a reasoning level, so the requested level was not sent. |
| `image_position_dropped` | Rust (`core/model_profile/messages.rs`) | Image parts were dropped from messages where the profile does not allow images (it allows them only in user messages, or nowhere). The message carries the count. |
| `system_message_moved` | Rust (`core/model_profile/messages.rs`) | The profile allows one system message, first; later system messages were moved into user turns. The message carries the count. |
| `system_moved_to_user` | Rust (`core/model_profile/messages.rs`) | The request had no user message, which the profile requires, so the system text was sent as the user turn. |
| `no_user_message` | Rust (`core/model_profile/messages.rs`) | The request has no user message and no system text to stand in for one, which the profile requires. Reported; the request is sent as built. |
| `tool_result_tags_escaped` | Rust (`core/model_profile/messages.rs`) | Tool-response tags in message text were escaped because the model's template would read them as a tool result. The message carries the count. |
| `history_arguments_sanitized` | Rust (`providers/chat_completions_request.rs`) | On the Chat Completions lane, malformed arguments of earlier tool calls were replaced with `{}` in the history sent to the server (a strict server rejects the whole request otherwise). The message lists the call ids. |
| `tool_call_salvaged` | Rust (`providers/chat_completions.rs`; marked on the call by `core/run.rs`) | The server returned tool calls as reply text; they were parsed from it and are marked salvaged on their `run.tool.record`. |
| `tool_call_repaired` | Rust (`providers/chat_completions.rs`, `providers/responses.rs`) | A provider tool call was incomplete (cut off or malformed); it is answered with a failure the model reads and can retry. The message names the repairs. |
| `toolset_promoted` | Rust (`core/run.rs`) | Promote mode: a toolset `toolset_load` asked for joined the tools array at the turn boundary. `data` also carries `toolset`, `tools` and `revision` (the manifest revision recorded for it). |
| `tool_deferred` | Rust (`chat/prefix.rs`, `core/run.rs`; also `errorCode` of `run.tool.failed`) | As a warning: tools joined after the session's tool list was fixed and are in the deferred catalog (`data.tools`); with `data.reason: "visible_bound"`, tools the model profile's visible-tool bound had no room for (at the freeze, or a toolset promotion refused at a turn boundary, `data.toolset`) stay deferred and are run with `tool_call`. As an `errorCode`: a call named a deferred tool directly; the message says to use `tool_call`. |
| `tool_unavailable` | Rust (`chat/prefix.rs`; also `errorCode` of `run.tool.failed`) | As a warning: tools in the session's frozen tool list are not offered by any contributor this turn (`data.tools`). As an `errorCode`: a call named a tool that is not available now. |
| `tool_name_collision` | Rust (`chat/prefix.rs`) | More than one tool would be offered under the same name in the session's dialect; only the first is in the tool list. `data.tools` names them. |
| `repeated_failure` | Rust (`core/run.rs`) | A tool call failed with identical arguments in three separate model steps (identical calls in one step count once; cancelled calls and calls skipped by a cap or budget do not count). Every call of that step is still answered; then the run completes with `finishReason: "repeated_failure"` instead of asking the model again. |
| `finish_normalized` | Rust (`providers/chat_completions.rs`) | The server reported a finish reason other than `length`, but the output reached the max-output-token limit, so the turn is treated as cut off (`length`). The message names the reported reason and the limit. |
| `quoted_call_refused` | Rust (`core/run.rs`, `core/quoted_call/`; the call's `run.tool.failed` carries `errorCode: "quoted_call"`) | A tool call was not run because it is identical (name and every argument, after the type conversions a server applies) to a tool-call block in content read during the current turn — tool output or host-attached turn context, also when escaped, entity-encoded or line-prefixed — so it looks like quoted data a server turned into a call. The message names the tool, never its arguments. Output of earlier turns does not count, so the user can confirm the action in a new message; a steer or correction follow-up does not start a new turn when the host sets `RunOptions::turn_start`. Not covered: a block split across two tool outputs or two string values; output read before any new user message; `resume_calls` (approved by a human through the host, not checked); what a parent run read, for its child run. |

**Removed, never emitted**: `duplicate_loop`, `stall`, `tool_cap`,
`timeout`. These were declared in an earlier iteration as reserved for
detectors that were never implemented; they are documented here so a
consumer does not go looking for code that emits them.

## Message content parts

`AiChatMessage.content` (`packages/contracts/src/provider.ts`) widened from
`Type.String()` to `string | AiContentPart[]` — a message body is either the
plain string it has always been, or an ordered array of provider-neutral
parts (`packages/contracts/src/content.ts`):

```ts
export type AiTextPart = { type: "text"; text: string };
export type AiImagePart = {
  type: "image";
  source:
    | { kind: "url"; url: string }
    | { kind: "data"; base64: string; mediaType: string }
    | { kind: "ref"; ref: string };
  detail?: "auto" | "low" | "high";
};
export type AiContentPart = AiTextPart | AiImagePart;
export type AiMessageContent = string | AiContentPart[];
```

Two constraints the TS types cannot express, both enforced by the JSON
Schema: a parts array has `minItems: 1` (an empty body is the empty
STRING — `content: []` is a caller bug, and providers reject it), and
`mediaType` is a bare `type/subtype` over RFC 6838's restricted-name
characters. The second is a safety constraint, not pedantry: an adapter
interpolates it into `data:<mediaType>;base64,<payload>`, so a `;` or a `,`
would end the field early and change what the provider decodes.

**Provider-neutral by design.** These are not OpenAI's `image_url` blocks,
nor Anthropic's `source` blocks — an adapter maps them onto whatever its
provider speaks; `OpenAiCompatibleClient` (`@agentkit/core`) is the shipped
mapping.

**Turn context.** `AiTurnContextPart` (`{ type: "turn_context", text }`) is the
fourth member. The runtime writes one on the user message that starts a turn
(selected skills and templates, source snapshots, the date, delta notes) and
replays it unchanged; transports send it as plain text (ADR 0036). Clients
should not render it as something the user typed. It is host-only: a submit
(`SubmitMessageRequestSchema`, and every session send) that carries one is
refused with `invalid_input`.

**Closed union.** An unknown part `type` must not validate; new kinds
(audio, file, …) are additive union members, decided when they arrive, not
an escape hatch left open in advance.

**Where parts are legal.** Meaningful on `user` and `assistant` messages
only. `system` and `tool` messages keep string semantics — every provider
models a system prompt as plain text, and a tool result is a serialized
envelope by construction. A client handed parts on one of those roles
flattens them to text and drops the non-text parts, emitting
`multimodal_flattened` (see the warning-code table above) rather than
failing the request — a dropped image degrades a turn, it does not break
one.

**One flatten warning per RUN, not per provider call.** A tool-using run
re-sends the same history on every iteration, so the client — which knows
nothing about iterations — re-derives the identical warning each time.
`runChat` yields it on the first iteration only and suppresses the repeats
(the same treatment `run.started` gets, in `runs/run-loop.ts`). A consumer
reading a run's event log therefore sees exactly one, and does not have to
dedupe. A caller driving `streamChat` directly still gets one per call,
because there is no run for them to be one per.

**`messageContentToText()`**
([`packages/core/src/messages/content.ts`](../packages/core/src/messages/content.ts))
is the string-only escape hatch for consumers that need text: a string
passes through unchanged; a parts array reduces to its text parts, joined
by newlines, dropping the rest.

**Three image sources, and one of them never reaches a provider.** `url` and
`data` are wire values an adapter serializes directly. `ref` is an opaque
handle into the HOST's own blob storage: the store persists the handle, and
`TurnRunner` resolves it to a `data` source in memory, per provider pass,
under byte budgets — see `AttachmentResolver` in
[`docs/ports.md`](ports.md#attachmentresolver). Storing the handle instead of
the bytes is what keeps a conversation with a 4 MB screenshot in it cheap to
append to, to fork, and to page through, and what lets the same message be
re-resolved (or refused) on a later turn. A `ref` that reaches a provider
client is a host bug; the client drops the part rather than inventing a URL,
having already been told about it by `attachment_unresolved`.

**Host persistence carries parts end to end.** `MessageRecord.content`,
`AppendMessageInput.content`, `SubmitMessageInput.content`, the REST
`MessageDto.content` and `SubmitMessageRequest.content` are all
`string | AiContentPart[]`; both reference store adapters round-trip parts
losslessly (the sqlite one with a `content_format` column beside `content`).
The REST projection passes content through unchanged, refs included — a client
that understands the host's refs renders them, one that does not skips the
part. Full rationale: [ADR 0002](adr/0002-multimodal-content.md).

## The tool envelope

Two related shapes, both in
[`packages/contracts/src/tool.ts`](../packages/contracts/src/tool.ts):

`AiToolResult<T>` — what a tool's `execute()` returns:

```ts
{ ok, data, sources, warnings, truncated, limits, modelData?, summary?, status? }
```

`AiToolEnvelope` — the balanced, model-facing shape the run-loop builds from
a result via `buildEnvelope()` and feeds back as the `role: "tool"` message
content:

```ts
{ ok, status: "ok" | "error" | "partial", summary?, warnings, truncated, data }
```

**The slim-vs-full rule**: `envelope.data` is `result.modelData ?? result.data`
— the model sees the slim payload when a tool provides one, falling back to
the full `data` otherwise. The full `data` always stays available in the
`run.tool.succeeded` event's `resultJson`, so a UI or a later audit can read
it — the model just never has to spend context on it.

The same slim/full split holds at persistence: the run projection
persists `event.data.modelResultJson ?? event.data.resultJson` as the
`role: "tool"` message's content (what gets replayed into the model's
context on every later turn), while the full payload stays only on the
event log
(`packages/host/src/turn/projection.ts`)
— for a host's own turn executor as much as for `chat.turn`, since both
drive the same projector.

`status: "partial"` survives even when `ok: false` — see the "partial wins"
invariant in [`docs/architecture.md`](architecture.md#loop-invariants).

### The error side of the envelope

A failed call's `envelope.data` is `AiToolErrorData`:

```ts
{ errorCode, errorMessage, phase?, retryable? }
```

| Field | What it says |
| --- | --- |
| `errorCode` | Machine-readable cause — `tool_missing`, `bad_args`, `schema_invalid`, `exec_failed`, `tool_call_cap`, `cancelled`, `tool_guard_refused`, `quoted_call`, `result_unserializable`, or a tool's own code. A tool that blew its **deadline** reports `exec_failed` like any other executor failure; there is no distinct timeout code, and the deadline is named in `errorMessage` (`Tool <name> timed out after <n>ms`). |
| `errorMessage` | The human/model-facing explanation; also the envelope's `summary`. |
| `phase?` | `"validation" \| "guard" \| "execution"` — WHERE it died: the argument schema, the guard chain, or the tool's own body. |
| `retryable?` | Whether another attempt could plausibly succeed. Advice for whoever is deciding; nothing in this repository retries a tool call by itself. |

Both new fields are **optional and additive**, and are set only where the
producer actually knows them — absent means "unrecorded", never "false":

| Failure | `phase` | `retryable` |
| --- | --- | --- |
| `AiToolRegistry` input-schema validation (`schema_invalid`) | `validation` | `false` — the same arguments fail the same way; the model must write different ones |
| `ToolGuard.canExecute` refusal (`tool_guard_refused`) | `guard` | `false` — a decision, not a fault |
| `ToolGuard.canExecute` THREW (`tool_guard_refused`, message `"guard error"`) | `guard` | `false` — the guard failed closed; the thrown message is deliberately not forwarded, since a guard's reason reaches the model verbatim |
| A call identical to a tool-call block in content read this turn, tool output or attached material (`quoted_call`, see the `quoted_call_refused` warning) | `guard` | `false` — the same call is refused again for the rest of the run |
| A tool's `execute` threw, or blew its deadline (`exec_failed`) | `execution` | the error's own `retryable` property, default `false` |
| The tool ran but its result would not serialize (`result_unserializable`) | `execution` | `false` — the same value fails the same way; the side effects already happened |
| Everything else (`tool_missing`, `bad_args`, `tool_call_cap`, `cancelled`) | absent | absent |

**`run.failed.errorCode`** is a different, smaller vocabulary — it names why the
*run* ended, not why one call did. The core provider client sets it on every
failure path it has (`packages/core/src/providers/openai-compatible.ts`):
`network_error` (the request never completed), `empty_body` (a 2xx with nothing
in it), `provider_error` (the stream was unreadable), and the **HTTP status as a
string** for a non-2xx response. A `run.failed` written by the host instead
carries the `AgentKitHostError.code` that caused it, or `internal_error`
(`packages/host/src/turn/turn-runner.ts`). The Rust chat host writes
`output_exhausted` when a length rescue (`retry_pass` reason `length_rescue`)
was cut at the output limit again before it produced an answer or a tool call:
the task settles `Failed` with the error `output_exhausted: <message>`, is not
retried, and keeps the tool calls and results its passes stored. This holds
whether or not the host set `length_rescue_max_output_tokens`; before 0.8.0
such a turn completed with an `empty_response` warning. A rescue pass that made
a tool call is not exhausted and completes as before.

### Sandbox tool codes

The `sandbox` tools (`agentkit-toolpacks-sandbox` over `agentkit-workspaces`,
[ADR 0038](adr/0038-agent-sandbox-workspaces.md)) answer a user-level error as
`ok: false`, `<code>: <message>` and `data.errorCode`. A refused
`sandbox_run`, `sandbox_write_file` or `sandbox_edit_file` that never reached
the backend carries
the ledger's not-started shape instead: `errorCode: "command_not_started"`,
`phase: "before_spawn"`, `started: false`, and the code below in `data.code`.
A refusal by `SandboxPermissionGuard` is a guard-phase envelope with
`errorCode: "tool_guard_refused"`; its reason is `<code>: <detail>`, so
`data.failure.code` is the code below (`failure_catalog::from_refusal`). An
ask (`export_approval_required`, `network_approval_required`) is not a result:
the call parks for the owner, whose request carries the approval card. Each code has a
row (class, default sentence, next step) in `core/src/failure_table_sandbox.rs`;
the codes the pack shares with other tools (`invalid_arguments`, `read_only`,
`file_too_large`, `tool_result_uncertain`, and for the
[ADR 0055](adr/0055-native-coding-turns-in-the-sandbox.md) parity tools
`edit_no_change`, `encoding_unsupported`, `invalid_glob` and `search_limit`)
keep their existing rows. No event type is added.

`tool_result_uncertain` ends a call in two ways: a body's own unknown outcome,
and the ledger's barrier. A body's own unknown outcome (`sandbox_run` or
`sandbox_write_file`: a lost ack, a timeout, an observe error) carries
`data.uncertain: true` and `data.approvalGeneration`, the operation id, which
is the execution id. The ledger keeps that receipt admitted, so the same call
under any tool-call id (a redelivery included) asks the owner on an
uncertainty card naming that generation, and one yes runs it once. A command
the desktop quit interrupted, whose receipt was read, is a result and is
recorded as one. When more than one distinct unresolved execution blocks a
call (this run, another run, every matching barrier) the call ends with it
and `data.unresolvedGenerations` instead of asking, because one approval
names one generation. The list starts with the ones an operator can resolve
now, `data.approvalGeneration` names the first, and this run's own receipt
comes last (it can be resolved only after the run ends). A barrier is
resolved by its id through `SessionService.resolveUncertaintyBarrier({chatId,
barrierId})` (napi; `SqliteStore::resolve_uncertainty_barrier` in Rust),
which removes the barrier and answers it; a receipt through
`resolveUncertainExecution` as before. `sandbox_export_file` answers
`invalid_arguments` before anything is asked when the escaped path is over
1,024 characters or the title over 200.

An uncertain re-run's approval request (Rust only) carries the reserved content
key `cardKind: "uncertain"` and the id `hreq:<run>:<call>:uncertain:<generation>`.
Its prompt leads with the uncertainty line, then "This call also asks:" with
every other guard's ask (at most 4,000 characters, cut visibly): its preview,
or for an ask without one the first line of its reason (at most 200
characters), or `Approve <tool>?`. It requests no mode.

| Code | Raised by | Meaning |
| --- | --- | --- |
| `sandbox_not_attached` | pack, service | The run has no pinned workspace, or the attachment changed since the tools were staged. |
| `sandbox_unavailable` | service | The machine cannot start (image missing, runtime down). |
| `sandbox_busy` | service | Another operation held the workspace past the lease wait; the message names the holder. |
| `sandbox_fenced` | service | The workspace is fenced after an unknown outcome; the owner must recover it. |
| `network_denied` | service; `sandbox_run` result | A connection was refused by policy; the message names host and port, and a request was recorded for the owner. |
| `quota_exceeded` | service | The disk quota is reached. |
| `path_outside_workspace` | pack, service | A path resolves outside the workspace folder or home. |
| `not_a_regular_file` | service | A file tool was pointed at a directory, link or special file. |
| `sandbox_operation_conflict` | service | The execution id is known with other arguments; never reported as not started. |
| `sandbox_stale_generation` | service, backend | The call named a machine generation older than the current one. |
| `sandbox_image_unavailable` | service, backend | The workspace's recorded image is no longer one the backend boots; nothing started. The owner updates the workspace's image (home reset, `/workspace` kept). |
| `sandbox_image_outdated` | backend | The machine's guest speaks an older protocol than the request needs (find, search, a compare-and-swap write or an unpack need protocol 2); refused before anything is sent. The owner updates the workspace's image. |
| `sandbox_not_found` | service, backend | A file, machine or record does not exist. |
| `sandbox_cancelled` | service | The caller cancelled before dispatch; nothing started. |
| `sandbox_backend_failed` | service, backend | Backend fault (including a call that did not answer within the call timeout). |
| `sandbox_store_failed` | service | Workspace repository refusal or fault. |
| `durable_execution_required` | pack | A changing tool ran without an execution id from the durable ledger. |
| `plan_mode` | pack (guard and body) | Run, write or export in Plan mode: final refusal. |
| `permission_unavailable` | pack | The host's permission authority could not answer; the call fails closed. |
| `write_failed` | `sandbox_write_file` result | The write ran and did not succeed. |
| `unknown_sandbox_tool` | guard | A `sandbox`-namespace call named no sandbox tool. |
| `export_approval_required` | guard (ask reason) | An export outside Full access waits for the owner's approval of its exact content. |
| `network_approval_required` | guard (ask reason) | Pending network requests wait for the owner's decision. |
| `export_not_approved` | `sandbox_export_file` | The call carries no answer approving the file's current content (or the answer was to an uncertain re-run). |
| `export_stale` | guard, `sandbox_export_file` | The file changed after it was shown for approval; nothing was exported. |
| `export_refused` | host `SandboxExportSink` | The host refused the export (type, size, policy). |
| `export_failed` | host `SandboxExportSink` | The host could not store the export. |
| `export_sensitive_path` | `sandbox_export_file` | The path names a credential or secret file; sandbox policy blocks its export. Nothing was read or exported. |
| `edit_not_found` | service; `sandbox_edit_file` (not started) | The text to replace does not occur in the file; nothing was written. |
| `edit_not_unique` | service; `sandbox_edit_file` (not started) | The text occurs more than once and `replace_all` is not set; the message gives the count. Nothing was written. |
| `edit_stale` | `sandbox_edit_file` result | The compare-and-swap write found the file changed after the edit read it (receipt `failed`, exit 116); nothing was written. |
| `search_limit` | service; `sandbox_glob`, `sandbox_grep` | A pattern or glob over 4,096 bytes (refused before the guest), or a search the guest ended at its 30 s deadline (`data.partial` holds what it found). Shares the coding pack's row. |
| `encoding_unsupported` | service; `sandbox_edit_file` (not started) | The file is not UTF-8 text; it is not edited. Shares the coding pack's row. |
| `edit_no_change` | `sandbox_edit_file` (not started) | `old_string` equals `new_string`. Shares the coding pack's row. |
| `invalid_glob` | `sandbox_glob` | The guest's ripgrep refused the glob. A refused `sandbox_grep` pattern, glob or type is `invalid_arguments` with ripgrep's message. Shares the coding pack's row. |
| `clone_too_large` | host copy-in (`git::GitFlow::clone_in`) | The repository at the base is over a copy-in limit: 50,000 paths, 1 GiB of files, 256 MiB for one file or 4,096 bytes for a path ([ADR 0055](adr/0055-native-coding-turns-in-the-sandbox.md) §4). Nothing entered the sandbox. |
| `clone_refused` | host copy-in | A tracked entry the guest must not receive: a `.git` path in any spelling, a non-normal or escaping path, a mode outside `100644`/`100755`/`120000`/`160000`, or a link whose target is absolute or leaves the clone. Nothing entered the sandbox. |
| `clone_tree_mismatch` | host copy-in | The guest's base commit does not hold the tree the host computed from its listing (gitlinks left out). The clone is not recorded. |
| `clone_base_missing` | host copy-in, export, apply | The base commit is gone from the owner's repository (pruned, or the session's base pin deleted) or from the guest clone, or the folder holds no ready clone. |
| `patch_refused` | host export, applier | The export patch broke a validator rule; `reason` is one of `git_dir`, `symlink`, `gitlink`, `path_escape`, `path_collision`, `mode`, `too_large`, `grammar`, with the offending path escaped. Nothing was proposed or applied. |
| `patch_tree_mismatch` | applier, accept | `git apply --cached` on the host base did not give the guest's tree (computed in Rust, gitlinks left out), changed files the validated list does not name, or the proposal is no longer against the clone's export base. No ref was made; objects git wrote stay unreachable. |
| `git_failed` | host copy-in, export, applier | A host or guest git step failed or answered outside its grammar, or a ref the host meant to create or move already points elsewhere. No ref was made. Host git timeouts are `git_timeout` and an unusable repository filter config is `git_config_unreadable` (the coding pack's rows); a proposal the host sink refuses is `export_refused` or `export_failed`. |

## `run.usage` — per-call delta semantics

Token accounting is reported **per provider call**, not once per run — a run
makes several calls (every tool round-trip is another), so summing across
calls is the consumer's job
([`packages/contracts/src/run-events.ts`](../packages/contracts/src/run-events.ts)):

- `callId` — identifies one provider call; stable across that call's
  events, distinct between calls of the same run. Minted per call by
  `OpenAiCompatibleClient.streamChat` via `newCallId()`
  ([`packages/core/src/ids.ts`](../packages/core/src/ids.ts)).
- **Dedup key**: `callId` (+ `attempt`, for a retried request billed again
  under the same call).
- `source` — `"stream"` when scraped off a streaming chunk, `"response"`
  when read from a non-streaming response body.
- `finalForCall` — true on the last usage event for this `callId`/`attempt`,
  so a consumer knows the numbers are settled.
- `step` — the run-loop iteration the call belongs to. The provider client
  has no loop context and stamps `0`; `runChat()` re-stamps it with the
  actual iteration number as the event passes through
  (`packages/core/src/runs/run-loop.ts`, the `run.usage` case).

Token fields (`promptTokens`, `completionTokens`, `totalTokens`) are
optional throughout: `OpenAiCompatibleClient` only emits `run.usage` when
the server actually reported usage (it sets `stream_options: { include_usage:
true }` on every streamed request to ask for it, but not every
OpenAI-compatible server honors that).

An advisor consult (ADR 0042) reports the advisor's provider calls as
`run.usage` events of the executor's run with three more fields: `role:
"advisor"`, `toolCallId` (the `advisor` call they answered) and `providerId`
(the advisor's provider). A consumer that sums the executor's context use
must skip them; a billing consumer must charge them to that provider and
`model`, not to the executor's.

Normalized `run.usage` counters are additive snake_case fields:
`input_uncached`, `cache_read`, `cache_write_short`, `cache_write_long`,
`output`, and `reasoning`. An absent counter is unknown, not zero. `output`
excludes reasoning; `completionTokens` retains the provider's original total.
For OpenAI-compatible transports, uncached input and visible output are derived
only when their respective cached and reasoning details are reported. The
`provider_raw` field preserves the original provider usage object for audit.
Claude Code reports uncached input directly. Its cache writes use the reported
5-minute and 1-hour classes; when no lifetime split is reported, the aggregate
is classified as the provider-default short class.

## Generic kinds: `AiSourceRef<K>` / `AiContextBinding<K>`

Both `AiSourceRef` (a citation on a tool result) and `AiContextBinding` (an
object pinned into a run's context) have a `kind` field that is an **open
string on the wire** and a **type parameter in TypeScript**:

```ts
export type AiSourceRef<K extends string = string> = Omit<
  Static<typeof AiSourceRefSchema>, "kind"
> & { kind: K };
```

([`packages/contracts/src/source-ref.ts`](../packages/contracts/src/source-ref.ts),
mirrored in
[`packages/contracts/src/context-binding.ts`](../packages/contracts/src/context-binding.ts))

AgentKit is domain-agnostic: what a host can cite or bind is the host's
business, not the framework's. A host narrows the field by declaring its own
union and passing it as the type parameter — for example, an EDA host might
declare:

```ts
type EdaSourceKind =
  | "design" | "schematic" | "pcb" | "net" | "part"
  | "library-component" | "symbol" | "footprint"
  | "file" | "tool" | "external";

type EdaSourceRef = AiSourceRef<EdaSourceKind>;
```

That list is an example only — it is not shipped by this package, and no
EDA-specific vocabulary is hard-coded here. `AiContextBinding`'s `role`
(`primary` | `reference` | `comparison`) and `status`
(`active` | `missing` | `stale`) stay closed unions, because those *are*
framework-level concepts.

## `TaskEventEnvelope`

`TaskEventEnvelopeSchema`
([`packages/contracts/src/task-events.ts`](../packages/contracts/src/task-events.ts))
is the minimal shape a durable task-event log actually stores and orders —
not a new event vocabulary, but the floor every vocabulary must clear:

```ts
{ type, seq, eventId, timestamp, contractVersion, attemptId? }
```

`additionalProperties` is open, so `data`, `runId`, and whatever else a
kind's vocabulary adds ride through untouched. The store reads exactly two
of these fields — it **orders by `seq`** and **dedups by `eventId`** — and
nothing else, so one `TaskStore` event log can hold a chat turn's
`AiRunEvent`s and another kind's vocabulary without knowing either.

`AiRunEvent` structurally satisfies `TaskEventEnvelope`: every member
carries all six base fields (see "The v2 base fields" above), so `chat.turn`
events pass through `TaskStore.appendEvents`/`listEvents` unchanged and keep
their `runId` field — its value is the task id. A non-chat executor emits
its own vocabulary — its own `type` strings, whatever `data` its kind needs
— stamped the same way, through `createTaskEventWriter` (`@agentkit/host`).
Full rationale, including why the durable unit generalized from a chat run
to a task of any kind: [ADR 0001](adr/0001-generic-task-foundation.md).

## REST v1 surface

[`packages/contracts/src/rest.ts`](../packages/contracts/src/rest.ts) is the
versioned HTTP surface as **types and JSON Schemas only** — this package
stays server-free by design, so the shapes are reviewable and validatable
independent of any adapter. `@agentkit/transport-http` is the official
adapter that serves it (fetch-standard handler, SSE `streamRun`; see
`packages/transport-http/README.md`
and [ADR 0005](adr/0005-http-transport.md)); `@agentkit/client` is the
official typed client calling it, and `@agentkit/react` is headless React
hooks over that client (see
[`packages/client/README.md`](../packages/client/README.md),
[`packages/react/README.md`](../packages/react/README.md), and [ADR
0013](adr/0013-serving-surfaces.md)).

- `REST_API_VERSION` (`"v1"`) is the URL-visible version, distinct from
  `CONTRACT_VERSION`: additive DTO fields leave both versions unchanged;
  breaking DTO changes follow the contract-version policy above.
- `REST_ROUTES` is the route table as data — 38 operations keyed by name,
  `{ method, path }` each, `as const satisfies Readonly<Record<string,
  RouteDef>>` — so a router, a client generator, and the documentation
  cannot drift apart by transcription. Three carry header semantics no path
  expresses: `submitMessage` and `regenerateMessage` require an
  `Idempotency-Key` (each creates a run and at least one message, and a retried
  POST without one duplicates the turn) — they are the only two that do — and
  `streamRun` is SSE resuming from `Last-Event-ID`, whose value is an
  `AiRunEvent.eventId`, which is why `eventId` and `seq` are required base
  fields rather than decoration.

The surface is grouped as follows. Everything past the conversation block is
**management**: the routes a settings pane and a chat sidebar need, and the
reason the adapter's optional dependencies exist (see
`packages/transport-http/README.md` —
an unwired dependency answers **501**, never 404).

| Operation | Method + path |
|---|---|
| `createChat` / `listChats` | `POST` / `GET` `/v1/chats` |
| `getChat` / `updateChat` / `deleteChat` | `GET` / `PATCH` / `DELETE` `/v1/chats/:chatId` |
| `listMessages` / `submitMessage` | `GET` / `POST` `/v1/chats/:chatId/messages` |
| `regenerateMessage` | `POST /v1/chats/:chatId/messages/:messageId/regenerate` |
| `forkChat` | `POST /v1/chats/:chatId/fork` |
| `searchMessages` | `GET /v1/search?q=&chatId=&limit=` |
| `activateBranch` / `listSiblings` | `POST` `/v1/messages/:messageId/activate` / `GET` `.../siblings` |
| `getRun` / `streamRun` / `cancelRun` | `GET` `/v1/runs/:runId` / `.../stream` / `POST .../cancel` |
| `listToolEvents` | `GET /v1/chats/:chatId/tool-events` |
| `listProposals` | `GET /v1/chats/:chatId/proposals` |
| `approveProposal` / `rejectProposal` / `applyProposal` | `POST /v1/proposals/:proposalId/{approve,reject,apply}` |
| `listProviders` / `createProvider` | `GET` / `POST` `/v1/providers` |
| `updateProvider` / `deleteProvider` | `PATCH` / `DELETE` `/v1/providers/:providerId` |
| `listModels` / `refreshProviderModels` | `GET /v1/providers/:providerId/models` / `POST .../models/refresh` |
| `testProvider` | `POST /v1/providers/:providerId/test` |
| `getSettings` / `updateSettings` | `GET` / `PATCH` `/v1/settings` |
| `listAllowances` / `grantAllowance` | `GET` / `POST` `/v1/chats/:chatId/write-policy/allowances` |
| `revokeAllowance` | `DELETE /v1/chats/:chatId/write-policy/allowances/:allowanceId` |
| `listMcpServers` / `createMcpServer` | `GET` / `POST` `/v1/mcp/servers` |
| `updateMcpServer` / `deleteMcpServer` | `PATCH` / `DELETE` `/v1/mcp/servers/:serverId` |
| `listTools` / `getVersion` | `GET` `/v1/tools` / `/v1/version` |

Two entries are shaped by something other than taste. All three allowance
routes are **nested under the chat** because `WritePolicy` holds grants per
`(chat, tool, kind)` and offers no unscoped listing — widening the port to serve
a prettier URL would let one chat's UI enumerate and revoke another's consent —
and because the chat has to be somewhere an authorizer can read it: an
`AuthorizationPort` is handed the path and the URL, never the body, so
`GrantAllowanceRequest` carries no `chatId` and the path carries it instead. And
`regenerateMessage` answers with the same
`SubmitMessageResponse` a submit does, whose `userMessageId` names the question
that was **already there**: a regenerate re-answers rather than re-asks, and
the old answer stays in the tree at its own `branchIndex`, off the active path,
reachable through `listSiblings` and restorable through `activateBranch`.

Two request fields are **write-only** and never come back: `CreateProviderRequest`
/ `UpdateProviderRequest`'s `apiKey` (stored through the host's `SecretStore`;
`ProviderDto` publishes the `apiKeySecretRef` instead, so a UI can answer "is a
key configured?" without ever holding one) and `extraHeaders` (which routinely
carries another credential). `McpServerDto`, by contrast, publishes its
`secretRefs` map whole — the record carries refs, never values.

**DTOs are projections of host records, not copies.** Each one mirrors a
record in `packages/host/src/ports/` with the
orchestrator's internals removed — leases and fencing tokens, queue
bookkeeping (`priority`, `availableAt`, `attemptCount`, `poisonCount`), the
host-shaped `envelope`/`operations` body of a proposal, the `operationId` and
`revisionAtCreate` behind idempotency and staleness. Those exist so the
system can recover from a crash; publishing them would freeze private
mechanics into a public contract. Every omission is documented on the DTO
that makes it.

Six unions are **mirrored rather than imported** — `RunStatusDto`,
`ProposalStatusDto`, `RiskLevelDto`, `WritePolicyModeDto`,
`ToolCallingModeDto` and `McpTransportDto` — because contracts sits below both
host and `@agentkit/mcp-client` and cannot depend on either. They restate
`RunStatus`, `ProposalStatus`, `RiskLevel`, `WritePolicyMode`,
`ToolCallingMode` and `McpTransportConfig` verbatim and must be kept in step by
hand; `RunStatusDto`, `WritePolicyModeDto` and `ToolCallingModeDto` are
cross-checked at compile time in
`packages/host/tests/state-machines.test.ts` (a bidirectional assignment that
stops compiling the moment either side gains a member).

Where a DTO carries something this package already defines, it embeds the
existing schema by reference rather than re-declaring it: `MessageDto` embeds
`AiToolCallSchema`, `ToolEventDto` embeds `AiSourceRefSchema` and
`AiToolStatusSchema`, `ToolDefinitionDto` *is* `AiToolDefinition` (the
definition a model is shown and the one a client lists are the same
document), and an SSE frame (`RunEventFrameDto`) is an `AiRunEvent`.

Errors are RFC 7807 `application/problem+json` (`ProblemDetailsDto`) on every
route, with one AgentKit extension member: `code`, the stable machine-readable
code host errors already carry (`lease_lost`, `duplicate_action_id`,
`revision_conflict`, `usage_denied`, …). A client branches on `code`;
`type`/`title` are for humans.

Four codes a `0.5.0` client should expect and did not have to handle before:

- **`chat_busy` (409)** on `submitMessage` and `regenerateMessage`. A chat
  serializes its turns, and the store refuses a second one inside the same
  transaction that would have written the user message. A host that genuinely
  wants concurrent turns opts out with `TurnRunnerDeps.allowConcurrentSubmit`.
- **`idempotency_key_mismatch` (422)** when an `Idempotency-Key` the server has
  already answered is replayed with a **different body**. 422 rather than 409
  because nothing about the stored record moved, and retrying is not the fix —
  the client sent two different requests under one key.
- **`body_too_large` (413)** when a request body exceeds `maxBodyBytes`
  (`RestHandlerDeps`, default 1 MiB), and `invalid_body` (400) when it nests
  deeper than 64 levels. Both are transport bounds, applied before routing.
- **`transaction_gate_timeout` (500)** when a store gave up waiting for someone
  else's open transaction. A host-side fault, not a client one: nothing about
  the request was wrong and repeating it verbatim will not help.

Two codes in that member are decided by the *transport* rather than thrown by
the host: `not_implemented` (501 — the route exists in the contract but this
deployment cannot serve it) and `forbidden` (403 — the host's
`AuthorizationPort` refused this principal for this route's resource). They are
not part of `HostErrorCode` for exactly that reason: no host error was raised,
and inventing one to carry them would put a code in the host's closed union
that the host never throws. `usage_denied` is the opposite case — a genuine
host error (`UsageDeniedError`, raised when the `UsageAuthorizer` refuses a
provider call), mapped to **429** because the caller may retry once the budget
refills.

## Rust is the source of truth; TypeBox mirrors it

The wire authority is `agentkit-contracts`
([ADR 0022](adr/0022-rust-contract-authority.md)): the hand-owned DTOs in
`rust/crates/contracts/src/dto/`, the route table in `routes.rs` and
`schema_bundle.json`. The TypeBox schemas below are the hand-written TypeScript
mirror; `bun run contracts:check` fails when a TypeBox schema emits JSON that
differs from the Rust bundle. Change the Rust side first, then the TypeScript.

Every wire DTO is declared once as a `<Name>Schema` TypeBox value; its
TypeScript type is `Static<typeof <Name>Schema>` under the name the type has
always had
([`packages/contracts/src/index.ts`](../packages/contracts/src/index.ts)).
`content.ts` (message content parts) and `task-events.ts` (the durable
task-event envelope) follow the same pattern as everything else in the
package — no special-casing for being newer additions.
`packages/contracts/src/schemas.ts` re-exports every schema value as one
enumerable barrel, separate from the type-only barrel, so validation/codegen
tooling can import runtime values without pulling in the type surface. Every
schema is Ajv-compatible — `packages/contracts/tests/schemas-compile.test.ts`
compiles each one, and `packages/contracts/tests/golden-validate.test.ts`
validates every event in the committed golden traces
(`packages/testing/src/golden/traces/*.json`) against `AiRunEventSchema`.

Three documented divergences exist where a TypeScript-level nicety outruns
what `Static<>` can express — each is a hybrid: most fields come straight
from `Static<typeof Schema>`, and the divergent field is re-declared over it:

| Type | Divergence |
|---|---|
| `AiToolResult<T>` | `data` is generic in `T`; the schema types it `Type.Unknown()`. |
| `AiSourceRef<K>` / `AiContextBinding<K>` | `kind` is a type parameter; the schema types it an open string. |
| `AiRunWarningEvent` | `data.code` narrows to `AiRunWarningCode \| (string & {})`; the schema keeps it `Type.String()` for forward-compat. |
| `AiRunEvent` | Spelled out as a union rather than `Static<typeof AiRunEventSchema>`, so the `run.warning` member carries the layered `AiRunWarningEvent` type instead of the schema's raw `code: string`. |

One exemption from "every DTO is derived from its schema":
`AiJsonSchemaObject`
([`packages/contracts/src/json-schema.ts`](../packages/contracts/src/json-schema.ts))
is a hand-written interface, not derived from a schema. It is a *meta-type*
— it describes the JSON Schema documents a tool author writes for
`AiToolDefinition.inputSchema`/`outputSchema` — and encoding a schema-of-schemas
recursively in TypeBox would buy nothing over a plain, documented interface.
`AiJsonSchemaObjectSchema` is the TypeBox handle used to embed the shape in
another schema: a `Type.Unsafe` over "any JSON object" that carries
`AiJsonSchemaObject` as its static type.
