# 0005: Direct forwarding between providers

- Status: accepted
- Date: 2026-11-17
- Decided by: Akshat ("Direct forwarding everywhere": providers pass work
  to each other directly, on the public network too)

## Context

After [0004](0004-capacity-and-transfer.md) every hop of every step was
still a round trip between the consumer and one provider. For a route of
`n` providers a generated token cost `n` round trips, and a prompt was
uploaded `n` times, once per hop. In the model in
`cs-node/src/pipeline/tests.rs::simulated_internet_swarm` (8B-class model,
60 ms round trip per provider, 20 Mbit/s upload), four providers gave
3.5 tokens/s against 11.6 for one, and the first token of a 2,000-token
prompt took 29 s, most of it upload. Adding machines made a model fit, but
made it slower.

Letting providers send hidden states to each other removes most of that.
It also changes what a provider learns and how the consumer checks
providers, which is why it was a separate decision.

## Decision

1. **A new protocol, `/compushare/2/relay`** (see
   [protocol.md](../protocol.md) §7a). For each step the consumer sends a
   `Step` to every hop at once. Hop 1's carries the input; each later
   hop's names the previous hop as the only peer its input may come from;
   each names the next hop's peer, session and step. A provider that has
   computed its output starts a `Pass` to the next hop and answers its own
   step with the output straight away.
2. **The consumer stays in charge.** Sessions remain bound to their owner,
   and only the owner can send `Step` or `Cancel`. A `Pass` carries data
   only: it completes a step the owner already sent and that names the
   passing peer, for the same position and row count, and never starts
   work. A provider hands its output only to the peer the owner named.
   Waiting steps and hand-offs are bounded in time, count and bytes.
3. **Every hop still answers the consumer.** The consumer books each hop as
   on the old path (the input it ran goes into the hop's history, its step
   counter advances), and audits run on the same fraction of steps.
   Failover replays the history as before. Downloads stay one per hop;
   only uploads and the critical path shrink.
4. **The prompt streams.** Up to 4 chunks are in flight; a provider accepts
   steps up to 8 ahead of its session and runs them in order. Each chunk
   moves down the route as soon as the hop before is done with it.
5. **Any problem falls back.** If a hop has not answered within a grace
   period after the hop before it (2 s plus three times the transfer time
   at 10 Mbit/s), the consumer cancels its step; if the step was still
   waiting for its input, the consumer sends it itself. A provider that
   does not speak the protocol, a hand-off that cannot start, an audit
   that replaces an output, or a failed hop all end relaying for that
   step: the consumer withdraws the steps still waiting, books those that
   ran, and continues hop by hop with the usual failover. After two relay
   problems in one generation it stops relaying for the rest of it. A
   cancel may overtake its step; the provider then refuses the step when
   it arrives.
6. **On by default, everywhere**, including the public network
   (`[consumer] direct_forwarding`). The public-network warning says that
   providers learn which peer comes after them.

## Consequences

- In the simulation above (not a real network), four providers give
  5.2 tokens/s instead of 3.5 and the first token after 10.4 s instead of
  29.4 s, with 16 MiB uploaded instead of 64.5 MiB. Two providers give
  8.3 tokens/s instead of 6.6. At 500 Mbit/s upload four providers give
  5.6 tokens/s instead of 3.7. Same text in every mode.
- **Providers learn the route around them.** Each learns the peer before
  and after it (and that peer's session id on the next hop). Without
  relaying a provider learned neither. It still sees only the hidden states
  of its own layers, as before; what it can infer about the prompt does not
  change. On the public network, a group of colluding providers on one
  route can now link their sessions to each other directly instead of by
  timing.
- **A provider's output is trusted by the next provider only as far as the
  consumer trusts it.** The next hop runs on the output it was handed, so a
  cheating hop's error flows into the hops after it before an audit can
  catch it. The consumer receives every hop's output and audits the same
  fraction of steps; when an audit replaces an output, the later hops'
  results for that step are discarded and recomputed from the corrected
  one. Detection stays sampled and after the fact, as before.
- Providers open connections to each other. In a private swarm they are
  members already. Where two providers cannot reach each other, relaying
  falls back within a few seconds and costs only speed.
- A new error code `RELAY` (12) marks failures that are not the answering
  provider's fault (an input that never arrived, a withdrawn step); they
  never fail a provider over.
- An older provider without the protocol is used hop by hop.

## What this does not fix

- Each token still goes around the whole chain, so `n` providers 60 ms
  apart still cost `n` times the one-way delays. Only batching across
  users and speculative decoding amortize that.
- The consumer still downloads every hop's output. Dropping that would
  save download bandwidth but needs a different audit design.
- Never measured on a real multi-machine network.
