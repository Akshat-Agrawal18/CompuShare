# 0001. Privacy guarantee: honest default plus private swarms

- Status: Accepted
- Date: 2026-10-26
- Decided by: Akshat (project owner)

## Context

The README promised that homomorphic encryption (HE) keeps every prompt hidden
from providers. The code does not do this:

- The live inference path (`Orchestrator.RequestInference`) runs `llama-cli`
  locally and offloads layers to providers' llama.cpp `rpc-server`. Providers
  receive weights, activations and the KV cache in plaintext.
- `pipeline/he_engine.go` only adds a ciphertext to itself once per "layer". It
  runs no model weights and is not on the inference path.

Activations can be inverted back into the input text, and the provider holding
the last layers sees the output, so providers can read prompts and responses.

## Options considered

| Option | Guarantee against providers | Practical for 7B chat on home GPUs? |
|--------|------------------------------|-------------------------------------|
| Plaintext, stated clearly | None | Yes |
| Private swarms (allowlisted providers) | Trust-based | Yes |
| GPU TEEs (confidential computing) with attestation | Hardware-based | No: needs data-center GPUs (Hopper, Blackwell, Rubin) and a SEV-SNP or TDX host |
| Fully homomorphic encryption | Mathematical | No: minutes per inference even for small encoder models |
| Multi-party computation across providers | Only if providers do not collude | No: minutes per token, high bandwidth, broken by Sybils |
| Keep first and last layers local, add noise | Obfuscation only | Yes, but not a guarantee |

## Decision

1. Stop claiming encrypted inference. Docs say plainly that providers running a
   request can read it, and that transport between peers is encrypted.
2. Build private swarms so users choose which providers serve them.
3. Keep the embedding and output head on the consumer later as defense in
   depth, never marketed as privacy.
4. Treat a TEE tier as a later option if data-center providers join.
5. Remove HE from product claims. The HE code stays only as an experiment.

## Consequences

- Every privacy statement in the docs is true on the day it ships.
- Users with sensitive data need trusted providers until private swarms ship.
- The "share your gaming GPU" premise is kept; a TEE-only design would have
  dropped it.
- Anyone re-adding an encryption claim must first show a working path that
  keeps prompts from providers, and update this record.

The full analysis, with sources, is in the project's decision doc.
