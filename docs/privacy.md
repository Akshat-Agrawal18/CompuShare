# Privacy

CompuShare encrypts all traffic between peers, but it does **not** hide your
prompts from the providers who run them. A provider that processes your request
can read your prompt and the model's response.

Use providers you trust for anything you would not post publicly. That is what
private swarms are for.

## What each party can see

| Who | Can they read your prompt and response? | Why |
| --- | --- | --- |
| Someone on your network path (ISP, Wi-Fi owner) | No | Every connection uses libp2p Noise encryption with authenticated peer ids |
| A provider running layers of your model | **Yes** | It receives hidden states for every token and keeps the attention cache for your session. Hidden states can be turned back into the input text, so treat them as plaintext. |
| Other peers that do not serve your request | No | They never receive your data |

Your machine keeps the tokenizer, the token embedding and the output head, so
providers never receive token ids or output probabilities directly. This makes
casual inspection harder but is **not** a privacy guarantee.

## What CompuShare promises

1. Traffic between peers is encrypted and authenticated.
2. Providers who run your request can see it. CompuShare says so before your
   first request on the public network.
3. In a private swarm, only members holding a certificate signed by the swarm
   admin can serve or use the swarm.

CompuShare does not promise that providers cannot see your data.

## Why not homomorphic encryption or TEEs

Running a 7B chat model under fully homomorphic encryption is not practical:
published systems take minutes per inference even for small models. GPU
trusted execution (NVIDIA confidential computing) works only on data-center
GPUs. Both are out of scope for v2. See
[decision 0001](decisions/0001-privacy-guarantee.md).
