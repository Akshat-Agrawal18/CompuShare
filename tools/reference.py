#!/usr/bin/env python3
"""NumPy reference forward pass for LLaMA-family GGUF models (llama, qwen2).

Independent of ggml: reads the GGUF with gguf-py, dequantizes every tensor to
float64 and runs the transformer in float64. With `ggml_f16=True` it mimics the
two roundings the engine's ggml graph performs on purpose (f16 KV cache, and
the f16 operands ggml's CPU matmul uses against an f16 cache), so results
match the engine to ~1e-5 on F32 models.

    python3 tools/reference.py MODEL.gguf "some text"     # prints top-5 next tokens
"""

from __future__ import annotations

import math
import sys
from dataclasses import dataclass, field

import numpy as np

import gguf


def _field(reader: gguf.GGUFReader, key: str, default=None):
    f = reader.fields.get(key)
    if f is None:
        return default
    v = f.contents()
    return v


@dataclass
class HParams:
    arch: str
    n_layer: int
    n_embd: int
    n_head: int
    n_head_kv: int
    n_ff: int
    n_vocab: int
    n_ctx_train: int
    head_dim: int
    eps: float
    kq_scale: float
    rope_neox: bool
    rope_base: float
    rope_freq_scale: float
    rope_ext_factor: float
    rope_attn_factor: float
    rope_n_ctx_orig: int
    beta_fast: float = 32.0
    beta_slow: float = 1.0


def read_hparams(reader: gguf.GGUFReader) -> HParams:
    arch = _field(reader, "general.architecture")
    if arch not in ("llama", "qwen2"):
        raise ValueError(f"unsupported arch {arch}")
    a = arch + "."
    n_embd = int(_field(reader, a + "embedding_length"))
    n_head = int(_field(reader, a + "attention.head_count"))
    n_head_kv = int(_field(reader, a + "attention.head_count_kv", n_head))
    head_dim = int(_field(reader, a + "attention.key_length", n_embd // n_head))
    scaling = _field(reader, a + "rope.scaling.type", "linear")
    factor = float(_field(reader, a + "rope.scaling.factor", _field(reader, a + "rope.scale_linear", 0.0)))
    freq_scale = 1.0 if factor == 0.0 else 1.0 / factor
    if scaling == "none":
        freq_scale = 1.0
    n_ctx_train = int(_field(reader, a + "context_length"))
    ext = 1.0 if scaling == "yarn" else 0.0
    attn = 1.0
    if ext != 0.0:
        fac = 1.0 / freq_scale
        mscale = 1.0 if fac <= 1.0 else 0.1 * math.log(fac) + 1.0
        attn = mscale / (1.0 + 0.1 * math.log(fac))
    attn *= float(_field(reader, a + "rope.scaling.attn_factor", 1.0))
    kq_scale = 1.0 / math.sqrt(head_dim)
    if arch == "llama":
        s = float(_field(reader, a + "attention.scale", 0.0))
        if s != 0.0:
            kq_scale = s
    return HParams(
        arch=arch,
        n_layer=int(_field(reader, a + "block_count")),
        n_embd=n_embd,
        n_head=n_head,
        n_head_kv=n_head_kv,
        n_ff=int(_field(reader, a + "feed_forward_length")),
        n_vocab=len(reader.fields["tokenizer.ggml.tokens"].data),
        n_ctx_train=n_ctx_train,
        head_dim=head_dim,
        eps=float(_field(reader, a + "attention.layer_norm_rms_epsilon")),
        kq_scale=kq_scale,
        rope_neox=(arch == "qwen2"),
        rope_base=float(_field(reader, a + "rope.freq_base", 10000.0)),
        rope_freq_scale=freq_scale,
        rope_ext_factor=ext,
        rope_attn_factor=attn,
        rope_n_ctx_orig=int(_field(reader, a + "rope.scaling.original_context_length", n_ctx_train)),
    )


def dequant(t) -> np.ndarray:
    if t.tensor_type in (gguf.GGMLQuantizationType.F32, gguf.GGMLQuantizationType.F16):
        arr = np.asarray(t.data)
    else:
        arr = gguf.quants.dequantize(np.asarray(t.data), t.tensor_type)
    shape = tuple(int(x) for x in reversed(t.shape))  # numpy order
    return arr.astype(np.float64).reshape(shape)


def f16(x: np.ndarray) -> np.ndarray:
    return x.astype(np.float16).astype(np.float64)


@dataclass
class KVCache:
    n_ctx: int
    k: list = field(default_factory=list)  # per layer [n_ctx, n_kv_heads*hd]
    v: list = field(default_factory=list)
    length: int = 0


class Model:
    def __init__(self, path: str):
        self.reader = gguf.GGUFReader(path)
        self.hp = read_hparams(self.reader)
        self.w = {t.name: dequant(t) for t in self.reader.tensors}

    # -------------------------------------------------------------- head --
    def embed(self, ids) -> np.ndarray:
        return self.w["token_embd.weight"][np.asarray(ids)]

    def logits(self, x: np.ndarray) -> np.ndarray:
        h = self._rms(x, self.w["output_norm.weight"])
        out = self.w.get("output.weight", self.w["token_embd.weight"])
        y = h @ out.T
        if "output.bias" in self.w:
            y = y + self.w["output.bias"]
        return y

    # ------------------------------------------------------------ blocks --
    def new_cache(self, n_ctx: int, layer_start: int, layer_end: int) -> KVCache:
        kvd = self.hp.n_head_kv * self.hp.head_dim
        c = KVCache(n_ctx)
        for _ in range(layer_start, layer_end):
            c.k.append(np.zeros((n_ctx, kvd)))
            c.v.append(np.zeros((n_ctx, kvd)))
        return c

    def _rms(self, x, w):
        return x / np.sqrt(np.mean(x * x, axis=-1, keepdims=True) + self.hp.eps) * w

    def _rope(self, x: np.ndarray, pos: np.ndarray) -> np.ndarray:
        """x: [n, heads, hd]; ggml_rope_ext semantics (NORM or NEOX)."""
        hp = self.hp
        nd = hp.head_dim
        ff = self.w.get("rope_freqs.weight")
        theta_scale = hp.rope_base ** (-2.0 / nd)

        def corr_dim(n_rot):
            return nd * math.log(hp.rope_n_ctx_orig / (n_rot * 2 * math.pi)) / (2 * math.log(hp.rope_base))

        lo = max(0.0, math.floor(corr_dim(hp.beta_fast)))
        hi = min(nd - 1.0, math.ceil(corr_dim(hp.beta_slow)))
        out = x.copy()
        for t, p in enumerate(pos):
            for i0 in range(0, nd, 2):
                theta_extrap = p * theta_scale ** (i0 // 2)
                if ff is not None:
                    theta_extrap /= ff[i0 // 2]
                theta_interp = hp.rope_freq_scale * theta_extrap
                theta = theta_interp
                mscale = hp.rope_attn_factor
                if hp.rope_ext_factor != 0.0:
                    y = (i0 // 2 - lo) / max(0.001, hi - lo)
                    ramp = (1 - min(1.0, max(0.0, y))) * hp.rope_ext_factor
                    theta = theta_interp * (1 - ramp) + theta_extrap * ramp
                    mscale *= 1.0 + 0.1 * math.log(1.0 / hp.rope_freq_scale)
                c, s = math.cos(theta) * mscale, math.sin(theta) * mscale
                if hp.rope_neox:
                    a, b = i0 // 2, i0 // 2 + nd // 2
                else:
                    a, b = i0, i0 + 1
                x0, x1 = x[t, :, a], x[t, :, b]
                out[t, :, a] = x0 * c - x1 * s
                out[t, :, b] = x0 * s + x1 * c
        return out

    def _lin(self, x, name, bias=None):
        y = x @ self.w[name].T
        if bias is not None and bias in self.w:
            y = y + self.w[bias]
        return y

    def blocks(self, x: np.ndarray, layer_start: int, layer_end: int, pos0: int,
               cache: KVCache, ggml_f16: bool = True) -> np.ndarray:
        hp = self.hp
        n = x.shape[0]
        if pos0 > cache.length or pos0 + n > cache.n_ctx:
            raise ValueError("bad pos")
        hd, H, HKV = hp.head_dim, hp.n_head, hp.n_head_kv
        group = H // HKV
        pos = np.arange(pos0, pos0 + n)
        n_kv = pos0 + n
        rnd = f16 if ggml_f16 else (lambda a: a)
        x = np.asarray(x, dtype=np.float64)
        for li, il in enumerate(range(layer_start, layer_end)):
            p = f"blk.{il}."
            h = self._rms(x, self.w[p + "attn_norm.weight"])
            q = self._lin(h, p + "attn_q.weight", p + "attn_q.bias").reshape(n, H, hd)
            k = self._lin(h, p + "attn_k.weight", p + "attn_k.bias").reshape(n, HKV, hd)
            v = self._lin(h, p + "attn_v.weight", p + "attn_v.bias")
            q = self._rope(q, pos)
            k = self._rope(k, pos)
            cache.k[li][pos0:n_kv] = rnd(k.reshape(n, HKV * hd))
            cache.v[li][pos0:n_kv] = rnd(v)
            kk = cache.k[li][:n_kv].reshape(n_kv, HKV, hd)
            vv = cache.v[li][:n_kv].reshape(n_kv, HKV, hd)
            att = np.zeros((n, H, hd))
            qr = rnd(q)
            for hh in range(H):
                g = hh // group
                sc = qr[:, hh, :] @ kk[:, g, :].T * hp.kq_scale  # [n, n_kv]
                mask = np.arange(n_kv)[None, :] > pos[:, None]
                sc = np.where(mask, -np.inf, sc)
                sc = sc - sc.max(axis=1, keepdims=True)
                pr = np.exp(sc)
                pr = pr / pr.sum(axis=1, keepdims=True)
                att[:, hh, :] = rnd(pr) @ vv[:, g, :]
            o = self._lin(att.reshape(n, H * hd), p + "attn_output.weight", p + "attn_output.bias")
            x2 = x + o
            h = self._rms(x2, self.w[p + "ffn_norm.weight"])
            gt = self._lin(h, p + "ffn_gate.weight", p + "ffn_gate.bias")
            up = self._lin(h, p + "ffn_up.weight", p + "ffn_up.bias")
            act = gt / (1.0 + np.exp(-gt)) * up
            x = x2 + self._lin(act, p + "ffn_down.weight", p + "ffn_down.bias")
        cache.length = n_kv
        return x

    def full(self, ids, ggml_f16: bool = True) -> np.ndarray:
        """Logits for every position of `ids` (fresh cache)."""
        c = self.new_cache(len(ids), 0, self.hp.n_layer)
        return self.logits(self.blocks(self.embed(ids), 0, self.hp.n_layer, 0, c, ggml_f16))


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print(__doc__)
        return 2
    m = Model(argv[1])
    tokens = list(argv[2].encode())
    ids = [1] + [3 + b for b in tokens]  # byte-fallback ids of the tiny vocab
    lg = m.full(ids)[-1]
    top = np.argsort(-lg)[:5]
    for t in top:
        print(int(t), float(lg[t]))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
