Scripted stream-json fixtures, written by hand (not captured). Their frame
order follows the live captures: `live-2.1.322/plain_thinking_default_model`
and a metadata-only timing capture of CLI 2.1.353 with and without
`showThinkingSummaries` (2026-12-19, ONEMIND-729): `message_start`,
`content_block_start` (thinking), `thinking_delta`s, `signature_delta`, the
complete `assistant` thinking block, then `content_block_stop`.
A real capture with summaries on is `../live-2.1.353/thinking_summaries_on.ndjson`
(replayed by `tests/live_fixture_replay_2_1_353.rs`); it shows the same order.
