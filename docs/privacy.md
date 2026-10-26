# Privacy

CompuShare encrypts all traffic between peers, but it does **not** hide your
prompts from the providers who run them. A provider that processes your request
can read your prompt and the model's response.

Use providers you trust for anything you would not post publicly.

## What each party can see

| Who | Can they read your prompt and response? | Why |
|-----|------------------------------------------|-----|
| Someone on your network path (ISP, Wi-Fi owner) | No | libp2p encrypts every connection (Noise or TLS) |
| A provider running layers of your model | **Yes** | It receives the hidden states for every token and keeps the KV cache for the session. Hidden states can be turned back into the input text, so treat them as plaintext. A provider holding the last layers also sees the output. |
| Other peers not serving your request | No | They never receive your data |

## How inference works today

The consumer runs `llama-cli` with the model locally and offloads layers to
each provider's llama.cpp `rpc-server` through a libp2p tunnel. Providers
receive model weights, activations and the KV cache in plaintext. No
homomorphic encryption is used on this path.

## What CompuShare promises

1. Traffic between peers is encrypted and authenticated.
2. Providers who run your request can see it. CompuShare will say so, plainly,
   everywhere it matters.
3. For sensitive work, you choose which providers serve you (private swarms,
   in progress).

CompuShare does not promise that providers cannot see your data.

## Using it safely

- Only send data you would be comfortable sharing with the people running the
  providers you use.
- For anything sensitive, run your own providers or use machines owned by
  people or organizations you trust.

## Roadmap

| Item | Status |
|------|--------|
| Encrypted, authenticated transport | Done (libp2p) |
| Providers admit only allowed peers | In progress |
| Private swarms: consumers route only to providers they allow | Planned |
| Warning in the consumer before the first request | Planned |
| Keep the token embedding and output head on the consumer | Planned, as defense in depth only; it is not a privacy guarantee |
| Confidential tier on GPUs with hardware attestation (NVIDIA Hopper/Blackwell confidential computing) | Considered for later; needs data-center GPUs |

## Why not homomorphic encryption

Running a 7B chat model under fully homomorphic encryption is not practical
today. Published end-to-end systems take several minutes per inference even
for small encoder models, and no system runs a 7B decoder at interactive speed.
The `crypto/he` package and `pipeline/he_engine.go` are experiments; they are
not used for inference and provide no privacy. See
[decision 0001](decisions/0001-privacy-guarantee.md) for the full reasoning.
