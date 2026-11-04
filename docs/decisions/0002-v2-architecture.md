# 0002: Rewrite as a Rust node and a sandboxed C++ layer engine

- Status: accepted
- Date: 2026-11-04
- Decided by: Akshat (request to redesign and rewrite in Rust and C++)
- Design doc: https://claude.ai/artifact/ECwBrpdpcwSAvbMWHoARxD

## Context

The Go implementation (v0.1) never ran end to end. Its main problems were
structural rather than local bugs:

- Providers exposed llama.cpp `rpc-server` to the network. rpc-server executes
  arbitrary ggml graph operations and is not designed for untrusted input.
- The consumer had to hold the whole model and ship weights to providers,
  which defeats the purpose of sharing compute.
- Provider selection used gossiped karma that any peer could forge.
- llama.cpp binaries were downloaded at runtime without verification.
- Model manifests had placeholder hashes and no signatures.
- The privacy claim relied on a mock homomorphic-encryption engine
  (see [0001](0001-privacy-guarantee.md)).

## Decision

1. Split work by layers, Petals-style. Each provider serves a contiguous range
   of transformer blocks and downloads only those weights. The consumer keeps
   the tokenizer, embedding and output head.
2. Only hidden-state tensors of a fixed, validated shape cross the network.
3. Rust owns everything that faces the network or makes policy decisions:
   transport (rust-libp2p, QUIC + Noise), protocols, identity, swarm membership,
   model manifests and downloads, routing, CLI and local API.
4. C++ owns tensor math: `cs-engine` builds its own ggml graph for a block range
   and uses llama.cpp only for GGUF parsing and the tokenizer. It runs as a
   separate process, speaks a small pipe protocol (`docs/engine-ipc.md`),
   opens no sockets and is sandboxed after loading.
5. Python is used only for tooling and test oracles, never at runtime.
6. Trust comes from signed private-swarm membership and each node's own
   first-hand observations. Nothing reputational is gossiped.
7. Every model file is checked against a signed manifest with a BLAKE3 hash
   per tensor before the engine reads it. No binaries are downloaded at runtime.

## Consequences

- The Go code and open PRs #1 to #4 are superseded. Their fixes (allowlists,
  pinned llama.cpp, real hashes, stream limits) are carried into the design.
- Tokens per second over the internet are bounded by round trips through the
  provider chain, as with Petals. Local-network swarms are much faster.
- Only LLaMA-family architectures (Llama 2/3, Mistral, TinyLlama, Qwen2) are
  supported until another block implementation is added to the engine.
- The privacy statement in [0001](0001-privacy-guarantee.md) still holds:
  providers can read what they process.
