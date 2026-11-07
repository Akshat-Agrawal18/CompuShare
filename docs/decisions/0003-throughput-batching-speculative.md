# 0003: Batch steps on providers and decode speculatively on consumers

- Status: accepted
- Date: 2026-11-06
- Decided by: Akshat (request for provider batching and speculative decoding)

## Context

Every generated token costs one round trip per provider in the chain, and
each provider ran one FORWARD per step. Two costs follow:

- A provider with many sessions runs many one-row graphs. On a CPU each
  one-row graph reads all of the provider's weights from memory, so the
  provider is bound by memory bandwidth and its CPU is mostly idle.
- A consumer far from its providers waits for the network, not for compute.
  On a 50 ms link with two providers, a token cannot take less than about
  100 ms, however fast the providers are.

## Decision

1. **FORWARD_BATCH (23) and TENSOR_BATCH (24)** in the engine pipe protocol.
   One frame carries 1 to 64 independent `(session, pos, tensor)` entries.
   The engine checks each entry on its own and runs up to 16 of them in one
   ggml graph. Row-wise work (norms, projections, RoPE, FFN) runs once over
   all rows. Attention runs per session, against that session's own KV cache
   and causal mask. If an entry fails, only that entry's KV cache is rolled
   back, and the other entries still get their results. A malformed frame
   is still BAD_ARG for the whole frame. FORWARD is unchanged.
2. **A provider scheduler.** Steps from all peers go into one queue. A drain
   task takes the oldest job first, then one job per peer in turn, up to
   `batch_max_rows` rows and 16 entries. It waits up to `batch_window_ms`
   (default 2) for more jobs, but only when another session was active in
   the last second. A lone session never waits. Per-peer and per-session
   checks still run before a step reaches the queue.
3. **Speculative decoding on the consumer**, turned on with
   `[consumer] draft_model`.
   - A small local model drafts `k` tokens (default 4, adapted from 1 to 8
     by the acceptance rate).
   - The swarm checks all `k + 1` rows in one pass, and the head returns
     logits for every row.
   - With greedy decoding a draft token is kept while it equals the target's
     argmax. With temperature above 0 the consumer uses the acceptance rule
     of Leviathan et al.: accept with probability `min(1, p/q)`, and
     otherwise sample from `max(0, p − q)`. The output distribution is then
     the target model's.
   - Rejected rows are dropped by sending the next step with a smaller
     `pos`, which truncates the KV cache on every provider and on the local
     draft engine.
   - A draft model is refused if its vocabulary size, BOS or EOS, or
     tokenizer differs from the main model's. Tokenizers are compared by
     tokenizing fixed probe strings.

## Consequences

- A provider's total throughput rises under concurrent load, because one
  read of the weights now serves several sessions. Latency for a single
  stream does not improve. When the provider is busy, a step may wait up to
  2 ms for others to join it.
- Batched results match sequential FORWARDs up to float rounding: about
  1e-6 in tests, and bit-exact for f32 weights on the CPU paths tested. Each
  entry still uses ggml's one-row kernel when it has one row, so results do
  not depend on who else is in the batch. This relies on ggml CPU kernel
  behaviour at the pinned commit, and needs rechecking when the pin moves.
- With a good draft, speculation cuts round trips per token to about
  `1 / (1 + accepted per pass)`. On links with high round-trip times we
  expect about 1.5 to 3 times more tokens per second. With a poor draft
  (under about 30% acceptance) it gains nothing, or is a little slower. The
  draft also uses local CPU, memory (a KV budget of 1 GiB) and the time
  taken to verify `k + 1` rows on each provider.
- With temperature above 0, a given seed does not produce the same text as
  without speculation. Only the distribution is the same. Greedy output is
  identical.
- Audits still compare whole steps, including multi-row steps.
