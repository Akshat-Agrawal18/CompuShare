# Architecture

CompuShare splits one language model across several machines by layer. Each
provider runs a contiguous range of transformer blocks. The consumer, the
machine where you type, keeps the tokenizer, the token embedding and the
output head, and drives each token through the chain of providers.

This page covers the components, how one token moves, which processes run
where, and who trusts whom. The wire formats are in [protocol.md](protocol.md)
and the engine pipe protocol is in [engine-ipc.md](engine-ipc.md). For what
providers can see, read [privacy.md](privacy.md).

## Components

| Component | Language | Job |
| --- | --- | --- |
| `compushare` | Rust | The one binary users run: CLI, node, local API. Built from `crates/compushare`. |
| `cs-node` | Rust | Provider service, route planning, layer placement, first-hand peer stats, model data serving. |
| `cs-net` | Rust | rust-libp2p swarm: QUIC (TCP fallback), Noise, Yamux, Kademlia, relay client and server, DCUtR hole punching, AutoNAT, the membership handshake, rate limits. |
| `cs-proto` | Rust | Canonical wire encoding, frame limits, signed provider records. |
| `cs-identity` | Rust | Ed25519 keys, swarm authority, membership certificates, revocation lists, invite tokens, pnet pre-shared keys. |
| `cs-models` | Rust | GGUF reader, signed manifests with a BLAKE3 hash per tensor, publisher keyring, verified resumable downloads, content-addressed store, slice assembly. |
| `cs-engine-host` | Rust | Spawns `cs-engine`, speaks the pipe protocol, applies timeouts, restarts a failed engine. |
| `cs-engine` | C++ | Tensor math on a pinned llama.cpp/ggml. Head mode (tokenize, embed, logits) or blocks mode (a layer range with per-session KV caches). Opens no sockets; sandboxed after load. |

Python is used only for tooling and test oracles (`tools/`), never at runtime.

## Where each part of the model lives

```
           consumer                      provider A          provider B
 ┌──────────────────────────┐        ┌───────────────┐   ┌───────────────┐
 │ tokenizer                │        │ blk.0 .. blk.15│   │blk.16 .. blk.31│
 │ token_embd (embedding)   │        │ KV cache per   │   │ KV cache per   │
 │ output_norm, output head │        │ session        │   │ session        │
 │ sampling                 │        └───────────────┘   └───────────────┘
 └──────────────────────────┘
```

Each provider downloads only the tensors for its range (`blk.{i}.*` plus
`rope_freqs.*` when the model has it). The consumer downloads only the head
set (`token_embd.*`, `output_norm.*`, `output.*`, `rope_freqs.*`). Nobody
needs the whole file.

Supported architectures are those `cs-engine` implements: `llama` (Llama 2
and 3, Mistral, TinyLlama and others with the llama layout) and `qwen2`.
Mixture-of-experts models are refused.

## One token, end to end

Take a model with 32 layers split between provider A (layers 0 to 15) and
provider B (layers 16 to 31). The consumer has already opened a session on
each (`/compushare/2/session`), and each provider has an empty KV cache for
it.

1. **Tokenize.** The consumer's head engine turns your text into token ids.
   Token ids never leave the consumer.
2. **Embed.** The head engine looks up the embedding for the new token and
   returns a hidden state: one row of `n_embd` numbers (4096 for an 8B
   Llama).
3. **Provider A.** The consumer sends a `ForwardRequest` to A: its session
   id, a step counter, the position, and the hidden state. A's node checks
   that the session belongs to this peer, that the step is the next one, and
   that the tensor's type, width and position fit the session. It then hands
   the tensor to its `cs-engine`, which runs layers 0 to 15, appends to the
   KV cache and returns the new hidden state.
4. **Provider B.** With direct forwarding (the default), the consumer sent
   B its step at the same time as A's, naming A as the only peer B's input
   may come from, and A's step named B as where to hand its output. A hands
   the hidden state straight to B and answers the consumer with it too. B
   runs layers 16 to 31 and answers. The consumer checks that each answer
   echoes the step and has the same shape, and books both hops exactly as
   if it had sent each one itself (history for failover, audits). With
   `[consumer] direct_forwarding = false`, or when anything goes wrong with
   a hand-off, the consumer sends A's output to B itself: every hop is then
   a round trip between the consumer and one provider.
5. **Logits and sampling.** B's output goes into the consumer's head engine,
   which applies the final norm and output projection. The consumer samples
   the next token locally (temperature, top-k, top-p, min-p, repetition
   penalty), turns it into text and streams it to you.

The prompt itself goes through the same steps once, as a tensor with one row
per prompt token (prefill), streamed down the route in chunks so that the
hops work on different chunks at once and the prompt is uploaded only once.
Tensors on the wire are capped at 64 MiB per request. Over the internet a
token costs one trip around the chain (consumer, A, B, consumer) rather than
a round trip per hop; a swarm on one local network is much faster still.

A hop does not have to use everything a provider serves. A session may
cover any contiguous part of the provider's range, and the engine then
runs only those layers. So providers serving `0..20` and `12..32` form a
route for a 32-layer model: the planner picks a layer in the overlap where
the first hands over to the second. Any set of providers whose ranges
together cover the model works; the ranges need not line up.

If a provider errors or times out, the consumer opens a session on another
provider whose range contains that hop's layers and replays the hop's
inputs from position 0. If no other provider covers them, it plans a new
route and
replays every token so far through it. A `pos` smaller than the session
length truncates the KV cache, which also serves regeneration.

## Fitting a model larger than one machine

`compushare provide` without `--layers` or `--blocks` serves as many layers
as fit in the machine's free memory (80% of the available RAM minus
512 MiB, or `[provider] memory_budget_mib`), counting the weights and the
KV cache of two full-context sessions per layer. It then picks the
least-covered window of that size. A 70B model nobody can hold alone is
served once enough machines have each taken their share. See
[0004](decisions/0004-capacity-and-transfer.md).

## Throughput

See [0003](decisions/0003-throughput-batching-speculative.md) and
[0004](decisions/0004-capacity-and-transfer.md).

- **Hidden states travel as f16**, half the bytes of f32. A value that
  does not fit in f16 is never clipped: the generation switches to f32
  and replays. f16 rounds, so output can differ from a local run by a
  token where two candidates were nearly tied; `[consumer] wire_dtype =
  "f32"` gives exact results.
- **Prefill is pipelined.** With several hops the prompt is cut into
  chunks, and while hop 2 runs chunk 1, hop 1 already runs chunk 2. A
  chain then takes about as long as its slowest hop, not the sum of its
  hops. With direct forwarding the chunks also travel provider to
  provider, so the consumer uploads the prompt once whatever the number
  of hops.
- **Providers forward to each other.** See
  [0005](decisions/0005-direct-forwarding.md). A token costs one trip
  around the chain instead of a round trip per hop.
- **Sessions open on all hops at once.**

- **Providers batch.** Steps from concurrent sessions are queued and sent to
  `cs-engine` as one `FORWARD_BATCH` of up to 16 entries and
  `batch_max_rows` rows. Row-wise work runs once over all rows, and
  attention runs per session against its own KV cache. The scheduler takes
  the oldest step first, then one step per peer in turn, so a busy peer
  cannot starve the others. It waits up to `batch_window_ms` for more steps,
  but only when other sessions were active in the last second. If one entry
  fails, only that session's KV cache is rolled back.
- **Consumers can speculate.** With `[consumer] draft_model` set, a small
  local model with the same tokenizer drafts `k` tokens. The chain then
  checks all `k + 1` rows in one pass. Accepted tokens cost one round trip
  between them. Rejected rows are dropped by the next step's smaller `pos`,
  on the providers and on the draft engine. Greedy output is identical to
  plain decoding. With sampling, the acceptance rule keeps the target
  model's distribution.

## Process model

```
 compushare (one process, tokio)
 ├── network task (cs-net): libp2p swarm, auth gate, rate limits
 ├── node logic (cs-node): provider service or consumer pipeline, routing, stats
 ├── local API (consumer, 127.0.0.1 only)            [compushare serve]
 └── child: cs-engine --sandbox                      one per loaded slice
        stdin  <- requests (CSE1 frames)
        stdout -> responses
        stderr -> log lines, forwarded to the node's log
```

- The node starts `cs-engine` with a cleared environment (only an allowlist
  is passed through), pipes for stdin and stdout, and `kill_on_drop`.
- The engine reads the slice GGUF into memory with plain reads (no mmap),
  closes the file, then locks itself down before it answers `LOAD_OK`. From
  then on it only reads its stdin and writes its stdout and stderr.
- A timeout, a broken pipe or a malformed reply kills the engine. The host
  starts a fresh one and repeats the load. Sessions on the dead engine are
  gone; consumers fail over or replay.
- A consumer runs one head engine. A provider runs one blocks engine for the
  range it serves.

## Model distribution

A model is pinned by a signed manifest ([protocol.md §9](protocol.md)). The
manifest lists every tensor with its offset, size and BLAKE3 hash, plus a
hash of the GGUF header. Nodes accept a manifest only if its publisher key is
in their keyring.

The downloader fetches the header and the tensors a node needs, either with
HTTP range requests from the manifest's `source_url` or from peers over
`/compushare/2/chunk`. Sizes come only from the signed manifest. Each blob is
written to a temporary file, hashed, compared, fsynced and renamed into the
store, so the store only holds verified content. A slice GGUF is then
assembled from verified blobs and given to the engine.

No program code is downloaded at runtime. `cs-engine` and llama.cpp are built
from a pinned commit at build time.

## Trust model

**Swarm authority.** A private swarm is defined by an authority key pair.
The swarm id is derived from the authority's public key. The authority signs
membership certificates (subject key, role, validity window, serial) and
revocation lists. Roles: admin and provider may serve layers; every role may
consume. Certificates are valid for at most five years.

**Joining.** An invite token (`csinv1.…`) carries the authority's public key,
the swarm name, the invitee's signed certificate, optionally the swarm's pnet
pre-shared key, and bootstrap addresses. The invitee checks that the
certificate names its own node key. A token with a pre-shared key is a
secret.

**Connecting.** Every connection is encrypted and authenticated with Noise,
which binds the connection to the peer's Ed25519 node key. In a private swarm
both sides then run `/compushare/2/auth`: each presents its certificate and
newest revocation list, and checks that the other's certificate is signed by
the authority, is in its validity window, is not revoked, and names the key
behind the Noise-authenticated peer id. Until that succeeds the peer gets
`UNAUTHORIZED` on every other protocol and is not added to the routing table.
A peer that fails is disconnected and blocked for ten minutes. With a
pre-shared key, connections are also wrapped in libp2p pnet, so non-members
cannot even complete a handshake; pnet works only over TCP, so QUIC is off in
that mode.

**Revocation.** Revocation lists are signed by the authority, so any peer may
pass one on. A node accepts a list only if it verifies and is newer than the
one it holds, then drops connected peers that it now revokes.

**Provider records.** Providers sign short-lived records (at most one hour)
describing the model, layer range, backend, throughput and free sessions.
Kademlia stores only which peers provide what; the signed record is fetched
from the provider itself and accepted only if that provider signed it.
Records are claims, not reputation.

**Local stats only.** Each consumer keeps its own measurements of each peer
(latency, successes, failures, audits) in a local file with mode `0600`.
Nothing about other peers is gossiped or accepted from others. Route
planning uses these measurements (a peer not yet measured costs no less
than the median measured peer), penalizes chains that reuse the same
network prefix (IPv4 /24, IPv6 /48), and never uses a peer marked
distrusted.

**Audits.** On a random 5% of steps (the default on the public network;
off by default in a private swarm, set `[consumer] audit_rate` to turn it
on), the consumer has a second provider for the same range recompute the
step and compares the two outputs with a relative tolerance of 0.02. On a
mismatch a third provider, if one serves the range, replays the session and
breaks the tie; the loser is excluded for the run and charged a loss, and
if that was the primary the auditor takes over. With no third provider
both are excluded for this run only and get an in-memory strike. A peer is
distrusted for good after 3 confirmed losses. This is sampled detection, not a proof that any single
answer is correct, and it needs two providers for the same range.

**Direct forwarding.** Providers hand hidden states to each other only for
steps the session's owner sent, and only to the peer it named; a hand-off
never starts work by itself. Each provider therefore learns the peer before
and after it on the route. Every hop still answers the consumer, so audits
and failover work as before.

**Public network.** `cs-net` also has a public mode with no membership:
anyone may connect and serve. In that mode a provider can read your prompts
and can return wrong results; the design keeps it opt-in, shows a warning
first, and turns audits on. Private swarms are the default.

## What lives in which crate

```
crates/
  compushare/      CLI binary (in progress)
  cs-node/         provider, consumer pipeline, routing, placement, sampling, stats, chunks
  cs-net/          libp2p swarm and CompuShare protocols
  cs-proto/        wire formats (fuzzed)
  cs-identity/     keys, certificates, invites, PSKs (fuzzed)
  cs-models/       GGUF, manifests, downloads, store (fuzzed)
  cs-engine-host/  engine process client (fuzzed codec) and a mock engine for tests
engine/            cs-engine (C++20, pinned llama.cpp)
tools/             Python tooling and test oracles
```
