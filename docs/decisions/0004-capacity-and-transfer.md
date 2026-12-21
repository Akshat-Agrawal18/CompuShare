# 0004: Partial layer ranges, memory-sized providers, f16 transfers and pipelined prefill

- Status: accepted
- Date: 2026-11-17
- Decided by: Akshat (request to run larger models faster by combining
  machines); defaults marked below are open to his review

## Context

After [0003](0003-throughput-batching-speculative.md) four things still
limited how large a model a swarm can hold and how fast a chain of
providers answers.

1. **Ranges had to abut.** A session had to name exactly the range a
   provider serves. Providers serving `0..20` and `12..32` cover a 32-layer
   model, and the consumer's wait-for-providers check counted them as
   covering it, but no route existed. Machines of different sizes rarely pick ranges that line up.
2. **A provider tried to load the whole model.** Without `--blocks`,
   `provide` took every layer. On a model larger than the machine's memory
   that fails or swaps. A swarm can only hold a model larger than any one
   member when each member takes the share it can hold.
3. **Hidden states crossed the network as f32.** A 2,000-token prompt for
   an 8B model is 32 MiB per provider in each direction. On a home upload
   link that transfer, not the computation, sets the time to the first
   token.
4. **Prefill ran one chunk through one hop at a time.** While provider B
   worked on a chunk, provider A sat idle, so a chain cost the sum of its
   hops. Sessions were also opened one hop after the other.

## Decision

1. **Sessions over part of a served range.** `SessionRequest::Open` may
   name any contiguous part of the provider's range. The provider checks
   that the part lies inside what it serves and opens the engine session
   with `OPEN_SESSION_RANGE` (25), which runs only those layers and
   allocates the KV cache only for them. One graph batches only sessions
   with the same layers. The route planner hands over at any layer where
   some provider's range starts or ends. Failover and audits accept any
   provider whose range contains the hop's layers. Placement no longer
   needs aligned windows and picks the least-covered one.
2. **Layer count from memory.** Without `--layers` or `--blocks`, `provide`
   serves as many layers as fit in `[provider] memory_budget_mib`, or by
   default in 80% of the available RAM minus 512 MiB. One layer costs the
   largest block's weights plus the KV cache of two sessions of
   `n_ctx_max` tokens. What the budget leaves after the weights also caps
   the engine's KV budget. If not even one layer fits, `provide` says so
   and exits.
3. **f16 hidden states by default** (`[consumer] wire_dtype = "f16"`). The
   engine already took and returned f16. The consumer converts with
   round-to-nearest-even. A value too large for f16 is never clipped: the
   consumer sees it before sending, or the engine refuses to answer in f16,
   and the generation switches to f32 once and replays. No provider is
   blamed for that.
4. **Pipelined prefill** (`[consumer] pipelined_prefill = true`). With two
   or more hops the prompt is cut into about two chunks per hop (at least
   32 tokens each). In every round each hop runs the chunk waiting for it,
   all at once, and outputs move one hop down. Each hop still gets its
   chunks in order with the same step and position checks, and audits run
   on the same fraction of steps. On a failure the hop fails over as
   before and the prefill continues one chunk at a time from the last
   position that went through the whole chain.
5. **Sessions open in parallel** on all hops of a route.

## Consequences

- Any set of providers whose ranges together cover the model forms a
  route. Tested with the real engine: two providers serving `0..n-1` and
  `1..n` give the same tokens as a local run.
- A session over part of a range gives bit-identical results to an engine
  loaded with only those layers (engine tests, f32 and Q8_0 weights).
- **f16 rounds.** Each value is rounded to about 3 decimal digits per hop,
  so greedy output is no longer guaranteed to match a local f32 run token
  for token: a near-tie between two tokens can fall the other way. On the
  random test models this shows up after some tens of tokens on some
  routes; on a trained model, near-ties are rarer. Set
  `wire_dtype = "f32"` for exact reproduction. The audit tolerance (0.02
  relative) is far above the rounding (about 0.0005).
- A provider that reports a bad request while the run is in f16 causes one
  switch to f32 instead of a failover. A second failure is handled as
  before, so this cannot be used to stall a run.
- The memory estimate knows only system RAM. With a GPU backend, set
  `memory_budget_mib` to the free VRAM.
- `sysinfo` is a new dependency of the `compushare` crate (MIT), used only
  to read available memory.
- An older provider refuses partial ranges with `NOT_FOUND`; the consumer
  then treats it as failed for that run. There is no released version with
  the old behaviour.

## What this does not fix

Every hop is still a round trip between the consumer and one provider, so
a token costs the sum of the round-trip times, and every prompt row is
uploaded once per hop. In the model in
`cs-node/src/pipeline/tests.rs::simulated_internet_swarm` (60 ms round
trip per provider, 20 Mbit/s upload, 8B-class model), four providers give
about 3.5 tokens/s against 11.6 for one, and the first token of a
2,000-token prompt takes 29 s, of which most is upload. Letting providers
forward hidden states to each other would upload the prompt once and
remove about half of the round-trip time. It changes who learns the route
and how audits work, so it is a separate decision:
[0005](0005-direct-forwarding.md).
