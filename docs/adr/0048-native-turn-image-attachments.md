# ADR 0048: Image attachments on native turns

Status: proposed (2026-12-08). Amends [ADR 0025](0025-claude-code-native-backend-contracts.md)
§2, §3 and §5 and extends [ADR 0043](0043-claude-code-native-backend-all-features.md).
Not live-qualified: spike Q-07 in
[`docs/architecture/claude-code-native-backend.md`](../architecture/claude-code-native-backend.md)
is still open.

## Context

A native turn carried only text: `TurnInput.text` plus text context blocks,
sent as `message.content` = string on the CLI's stream-json stdin. OneMind
refuses image parts on the native lane. The frozen `TurnInput` lives in the
durable task payload, so putting image bytes there would bloat every task row
and every retry would re-read whatever the payload held.

## Decision

1. **References in the payload, bytes at attempt time.** `TurnInput` gains
   `images: Vec<ImageInput>` (`#[serde(default, skip_serializing_if =
   "Vec::is_empty")]`). `ImageInput { reference, mediaType, contentIdentity }`
   names a host-owned object and its lowercase hex SHA-256. Text-only payloads
   serialize byte for byte as before and old payloads parse.
   `EXECUTION_TARGET_SCHEMA_VERSION` stays 1.

2. **New host port `NativeImageResolver`** in `agentkit-native`
   (`resolve(&ImageInput, &CancellationToken) -> Result<ResolvedImage,
   NativeRefusal>`), injected through
   `NativeExecutorOptions::image_resolver`. The executor resolves after
   preflight and before the broker, admission lease, plan or spawn, then
   checks media type, size and digest (`verify_resolved_image`). A changed
   object is refused (`image_identity_mismatch`), never resent with
   different bytes.

3. **Limits** (`agentkit-native`): at most 8 images
   (`image_count_exceeded`), 5 MiB decoded each (`image_too_large`), media
   types `image/png`, `image/jpeg`, `image/gif`, `image/webp`
   (`image_media_type_unsupported`). An image turn's stdin frame is encoded
   before spawn and must fit `ResourceLimits::max_stdin_bytes`
   (`image_stdin_budget_exceeded`); the default 10 MiB budget fits one
   5 MiB image, not two. Text-only turns keep encoding at delivery.

4. **Capability.** The existing `image-input` flag (already in
   `well_known_flags`) moves from `Unsupported` to `Capable` in the Claude
   support matrix for versions at or above the qualified floor. It is
   inserted outside `RECORDED_QUALIFIED`, so it never reads `Supported`
   until a live run is recorded. A turn with images requires the frozen
   `ContentPolicy.images` (`image_input_not_enabled`), which
   `validate_execution_target` already ties to `image-input`. The same
   checks (`validate_turn_images`) run at admission
   (`validate_frozen_stanza`), at the executor before any probe, and in the
   driver's plan validation.

5. **Encoding.** `NativeBackend::encode_input_with_images(input, images)`
   is a new method with a default that serves text-only turns through
   `encode_input` and refuses any image (`image_input_unsupported`), so
   existing drivers compile unchanged and none drops an image. The executor
   always calls it. The Claude driver builds `message.content` as one
   base64 `image` block per image, in order, followed by one `text` block,
   and only when images are present; a text-only frame is unchanged. An
   image-only turn (empty or whitespace text) is admissible and sends the
   image blocks with no text block; empty text without images or context
   still refuses (`empty_input`).
   `ClaudeCodeBackend::encode_input` refuses a turn with images
   (`image_input_unresolved`).

6. **No silent drop.** Images without a resolver are refused before any
   spawn (`image_resolver_missing`), in the executor and in the standalone
   `NativeChat` facade, which has no resolver.

## Consequences

- Images add no argv, environment or `config_identity` change: those stay
  identical for every profile.
- Consumers that build `TurnInput` or `NativeExecutorOptions` with struct
  literals add `images: Vec::new()`; options built with
  `..NativeExecutorOptions::default()` need no change.
- No contract in `agentkit-contracts` or `@agentkit/contracts` carries
  `TurnInput`, so there is no TypeScript wire change.

## Verification

Unit tests in `agentkit-native` (serde, limits, digest, admission),
`agentkit-claude` (frame bytes, launch identity, refusals) and
`agentkit-native-exec` (a scripted child receives the resolved bytes;
refusals happen before spawn). Live qualification (Q-07) is not done.
