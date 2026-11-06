#!/usr/bin/env python3
"""Generate tiny random-weight GGUF models for engine tests.

The models are valid for llama.cpp: full LLaMA-family metadata and a small
SentencePiece ("llama") vocabulary with <unk>/<s>/</s>, 256 byte-fallback
tokens and a few hundred text pieces.

    python3 tools/gen_tiny_model.py --out-dir build/models

writes one file per variant (see VARIANTS) and prints their paths.
"""

from __future__ import annotations

import argparse
import dataclasses
import pathlib
import sys

import numpy as np

import gguf
from gguf import GGMLQuantizationType as QT


@dataclasses.dataclass(frozen=True)
class Variant:
    name: str
    arch: str = "llama"
    n_layer: int = 4
    n_embd: int = 64
    n_head: int = 4
    n_head_kv: int = 2
    n_ff: int = 128
    n_ctx_train: int = 256
    rope_base: float = 10000.0
    rope_scaling: str | None = None  # None | "linear" | "yarn"
    rope_factor: float = 1.0
    rope_orig_ctx: int | None = None
    rope_freqs: bool = False  # Llama 3.1 style rope_freqs.weight
    tied: bool = False  # no output.weight
    qkv_bias: bool = False  # qwen2
    qtype: QT = QT.F32  # type of the 2-D weight matrices
    seed: int = 1234
    extra_vocab: int = 0  # extra tokens: a different vocabulary
    keep_layers: int | None = None  # write only the first blocks (a draft model)


VARIANTS = [
    Variant("tiny-f32"),
    Variant("tiny-q8_0", qtype=QT.Q8_0),
    Variant("tiny-f16", qtype=QT.F16),
    Variant("tiny-mha-f32", n_head_kv=4, rope_scaling="linear", rope_factor=2.0, seed=7),
    Variant("tiny-llama3-f32", rope_base=500000.0, rope_freqs=True, tied=True, seed=11),
    Variant("tiny-yarn-f32", rope_scaling="yarn", rope_factor=4.0, rope_orig_ctx=64, seed=13),
    Variant("tiny-qwen2-f32", arch="qwen2", rope_base=1000000.0, qkv_bias=True, tied=True, seed=17),
    # Wide enough for K-quants (row length must be a multiple of 256);
    # tests re-quantize it to Q4_K with cs-test-quantize.
    Variant("wide-f32", n_layer=2, n_embd=256, n_head=4, n_head_kv=2, n_ff=512, seed=19),
    # Speculative decoding: tiny-f32 cut to its first 3 blocks (same weights
    # otherwise, so it often predicts what tiny-f32 does), and a model whose
    # vocabulary differs (a draft that must be refused).
    Variant("tiny-draft-f32", keep_layers=3),
    Variant("tiny-othervocab-f32", n_layer=2, extra_vocab=7, seed=29),
]


# ------------------------------------------------------------- tokenizer --

WORDS = [
    "the", "of", "and", "to", "in", "is", "that", "for", "it", "as", "was", "with", "be",
    "on", "not", "he", "by", "are", "this", "at", "from", "hello", "world", "peer", "network",
    "model", "layer", "token", "compute", "share", "open", "engine", "test", "tiny", "llama",
]
SUBWORDS = ["th", "he", "in", "er", "an", "re", "on", "at", "en", "nd", "ti", "es", "or",
            "te", "of", "ed", "is", "it", "al", "ar", "st", "to", "nt", "ng", "se", "ha",
            "ll", "lo", "ell", "llo", "wor", "orl", "rld"]


def build_vocab(extra: int = 0) -> tuple[list[str], list[float], list[int]]:
    tokens: list[str] = ["<unk>", "<s>", "</s>"]
    scores: list[float] = [0.0, 0.0, 0.0]
    types: list[int] = [
        gguf.TokenType.UNKNOWN, gguf.TokenType.CONTROL, gguf.TokenType.CONTROL,
    ]
    for b in range(256):
        tokens.append(f"<0x{b:02X}>")
        scores.append(0.0)
        types.append(gguf.TokenType.BYTE)
    pieces: list[str] = ["▁"]
    pieces += [chr(c) for c in range(33, 127)]
    pieces += ["▁" + chr(c) for c in range(ord("a"), ord("z") + 1)]
    pieces += SUBWORDS
    pieces += ["▁" + w for w in WORDS]
    pieces += [f"▁extra{i}" for i in range(extra)]
    seen = set(tokens)
    for i, p in enumerate(pieces):
        if p in seen:
            continue
        seen.add(p)
        tokens.append(p)
        # SPM merges prefer higher scores: favour longer pieces.
        scores.append(float(len(p)) - 1e-3 * i)
        types.append(gguf.TokenType.NORMAL)
    return tokens, scores, [int(t) for t in types]


# --------------------------------------------------------------- weights --

def rope_freq_factors(head_dim: int, base: float) -> np.ndarray:
    """Llama 3.1 style frequency factors (factor 8, low 1, high 4, orig 8192)."""
    factor, low, high, orig = 8.0, 1.0, 4.0, 8192
    freqs = 1.0 / (base ** (np.arange(0, head_dim, 2, dtype=np.float64) / head_dim))
    wavelen = 2 * np.pi / freqs
    low_wl, high_wl = orig / low, orig / high
    out = np.ones_like(freqs)
    for i, wl in enumerate(wavelen):
        if wl < high_wl:
            out[i] = 1.0
        elif wl > low_wl:
            out[i] = factor
        else:
            smooth = (orig / wl - low) / (high - low)
            out[i] = 1.0 / ((1 - smooth) / factor + smooth)
    return out.astype(np.float32)


def make_weights(v: Variant, n_vocab: int) -> dict[str, np.ndarray]:
    rng = np.random.default_rng(v.seed)
    hd = v.n_embd // v.n_head
    q_dim, kv_dim = hd * v.n_head, hd * v.n_head_kv

    def mat(n_out: int, n_in: int, gain: float = 1.0) -> np.ndarray:
        # numpy shape (n_out, n_in) == ggml ne [n_in, n_out]
        return (rng.standard_normal((n_out, n_in)) * gain / np.sqrt(n_in)).astype(np.float32)

    def norm(n: int) -> np.ndarray:
        return (1.0 + 0.1 * rng.standard_normal(n)).astype(np.float32)

    w: dict[str, np.ndarray] = {}
    w["token_embd.weight"] = rng.standard_normal((n_vocab, v.n_embd)).astype(np.float32)
    for il in range(v.n_layer):
        p = f"blk.{il}."
        w[p + "attn_norm.weight"] = norm(v.n_embd)
        w[p + "attn_q.weight"] = mat(q_dim, v.n_embd, 2.0)
        w[p + "attn_k.weight"] = mat(kv_dim, v.n_embd, 2.0)
        w[p + "attn_v.weight"] = mat(kv_dim, v.n_embd)
        if v.qkv_bias:
            w[p + "attn_q.bias"] = (0.1 * rng.standard_normal(q_dim)).astype(np.float32)
            w[p + "attn_k.bias"] = (0.1 * rng.standard_normal(kv_dim)).astype(np.float32)
            w[p + "attn_v.bias"] = (0.1 * rng.standard_normal(kv_dim)).astype(np.float32)
        w[p + "attn_output.weight"] = mat(v.n_embd, q_dim, 0.5)
        w[p + "ffn_norm.weight"] = norm(v.n_embd)
        w[p + "ffn_gate.weight"] = mat(v.n_ff, v.n_embd)
        w[p + "ffn_up.weight"] = mat(v.n_ff, v.n_embd)
        w[p + "ffn_down.weight"] = mat(v.n_embd, v.n_ff, 0.5)
    w["output_norm.weight"] = norm(v.n_embd)
    if not v.tied:
        w["output.weight"] = mat(n_vocab, v.n_embd)
    if v.rope_freqs:
        w["rope_freqs.weight"] = rope_freq_factors(hd, v.rope_base)
    return w


def write_variant(v: Variant, path: pathlib.Path) -> None:
    tokens, scores, types = build_vocab(v.extra_vocab)
    n_vocab = len(tokens)
    hd = v.n_embd // v.n_head
    a = v.arch
    wr = gguf.GGUFWriter(str(path), a)
    wr.add_string("general.name", v.name)
    n_blocks = v.n_layer if v.keep_layers is None else v.keep_layers
    wr.add_uint32(f"{a}.block_count", n_blocks)
    wr.add_uint32(f"{a}.context_length", v.n_ctx_train)
    wr.add_uint32(f"{a}.embedding_length", v.n_embd)
    wr.add_uint32(f"{a}.feed_forward_length", v.n_ff)
    wr.add_uint32(f"{a}.attention.head_count", v.n_head)
    wr.add_uint32(f"{a}.attention.head_count_kv", v.n_head_kv)
    wr.add_float32(f"{a}.attention.layer_norm_rms_epsilon", 1e-5)
    wr.add_float32(f"{a}.rope.freq_base", v.rope_base)
    wr.add_uint32(f"{a}.rope.dimension_count", hd)
    if v.rope_scaling is not None:
        wr.add_string(f"{a}.rope.scaling.type", v.rope_scaling)
        wr.add_float32(f"{a}.rope.scaling.factor", v.rope_factor)
        if v.rope_orig_ctx is not None:
            wr.add_uint32(f"{a}.rope.scaling.original_context_length", v.rope_orig_ctx)
    if a == "llama":
        wr.add_uint32(f"{a}.vocab_size", n_vocab)
    wr.add_string("tokenizer.ggml.model", "llama")
    wr.add_array("tokenizer.ggml.tokens", tokens)
    wr.add_array("tokenizer.ggml.scores", scores)
    wr.add_array("tokenizer.ggml.token_type", types)
    wr.add_uint32("tokenizer.ggml.unknown_token_id", 0)
    wr.add_uint32("tokenizer.ggml.bos_token_id", 1)
    wr.add_uint32("tokenizer.ggml.eos_token_id", 2)
    wr.add_bool("tokenizer.ggml.add_bos_token", True)
    wr.add_bool("tokenizer.ggml.add_eos_token", False)

    for name, arr in make_weights(v, n_vocab).items():
        if name.startswith("blk.") and int(name.split(".")[1]) >= n_blocks:
            continue
        if arr.ndim == 2 and v.qtype != QT.F32:
            if v.qtype == QT.F16:
                wr.add_tensor(name, arr.astype(np.float16))
            else:
                wr.add_tensor(name, gguf.quants.quantize(arr, v.qtype), raw_dtype=v.qtype)
        else:
            wr.add_tensor(name, arr)

    wr.write_header_to_file()
    wr.write_kv_data_to_file()
    wr.write_tensors_to_file()
    wr.close()


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out-dir", required=True, type=pathlib.Path)
    ap.add_argument("--only", nargs="*", help="variant names to generate (default: all)")
    args = ap.parse_args(argv)
    args.out_dir.mkdir(parents=True, exist_ok=True)
    for v in VARIANTS:
        if args.only and v.name not in args.only:
            continue
        path = args.out_dir / f"{v.name}.gguf"
        write_variant(v, path)
        print(path)
    return 0


if __name__ == "__main__":
    sys.exit(main())
