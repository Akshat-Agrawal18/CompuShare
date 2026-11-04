"""Minimal host-side client for the cs-engine pipe protocol (docs/engine-ipc.md).

Independent of the C++ code on purpose: it is a second implementation of the
wire format, so the e2e tests check the engine against the document.
"""

from __future__ import annotations

import os
import struct
import subprocess
from dataclasses import dataclass

import numpy as np

MAGIC = 0x31455343
VERSION = 1
HDR = struct.Struct("<IHHQII")

HELLO, HELLO_OK, LOAD, LOAD_OK = 1, 2, 3, 4
TOKENIZE, TOKENS, DETOKENIZE, TEXT = 5, 6, 7, 8
EMBED, TENSOR, OPEN_SESSION, OK, FORWARD = 9, 10, 11, 12, 13
LOGITS, LOGITS_OK, CLOSE_SESSION, STATS, STATS_OK, SHUTDOWN, ERROR = 15, 16, 17, 19, 20, 21, 255

BAD_FRAME, BAD_STATE, BAD_ARG, NOT_SUPPORTED, BUDGET, INTERNAL, IO = 1, 2, 3, 4, 5, 6, 7


class EngineError(Exception):
    def __init__(self, code: int, message: str):
        super().__init__(f"engine error {code}: {message}")
        self.code = code
        self.message = message


def s(b: bytes | str) -> bytes:
    if isinstance(b, str):
        b = b.encode()
    return struct.pack("<I", len(b)) + b


def tensor_bytes(x: np.ndarray, dtype: int = 0) -> bytes:
    x = np.asarray(x)
    n_tokens, n_embd = x.shape
    data = x.astype("<f4" if dtype == 0 else "<f2").tobytes()
    return struct.pack("<B3xII", dtype, n_tokens, n_embd) + data


def parse_tensor(p: bytes) -> np.ndarray:
    dtype, n_tokens, n_embd = struct.unpack_from("<B3xII", p, 0)
    dt = "<f4" if dtype == 0 else "<f2"
    arr = np.frombuffer(p, dtype=dt, offset=12, count=n_tokens * n_embd)
    assert len(p) == 12 + arr.nbytes, "tensor payload size mismatch"
    return arr.reshape(n_tokens, n_embd).astype(np.float32 if dtype == 0 else np.float16)


@dataclass
class LoadInfo:
    arch: str
    n_layer: int
    n_embd: int
    n_head: int
    n_head_kv: int
    n_ff: int
    n_vocab: int
    n_ctx_train: int
    bos: int
    eos: int
    weights_bytes: int


class Engine:
    def __init__(self, binary: str, *args: str, env: dict | None = None):
        self.proc = subprocess.Popen(
            [binary, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, env=env or os.environ.copy())
        self.next_id = 1

    # -- framing ----------------------------------------------------------
    def send_raw(self, data: bytes) -> None:
        self.proc.stdin.write(data)
        self.proc.stdin.flush()

    def frame(self, mtype: int, payload: bytes = b"", rid: int | None = None) -> bytes:
        if rid is None:
            rid = self.next_id
            self.next_id += 1
        return HDR.pack(MAGIC, VERSION, mtype, rid, len(payload), 0) + payload

    def read_frame(self) -> tuple[int, int, bytes]:
        hdr = self.proc.stdout.read(HDR.size)
        if len(hdr) < HDR.size:
            raise EOFError("engine closed stdout")
        magic, ver, mtype, rid, plen, res = HDR.unpack(hdr)
        assert magic == MAGIC and ver == VERSION and res == 0, "bad response header"
        payload = self.proc.stdout.read(plen)
        assert len(payload) == plen
        return mtype, rid, payload

    def call(self, mtype: int, payload: bytes = b"", expect: int | None = None) -> bytes:
        rid = self.next_id
        self.send_raw(self.frame(mtype, payload))
        rtype, rrid, rp = self.read_frame()
        assert rrid == rid, f"request id mismatch {rrid} != {rid}"
        if rtype == ERROR:
            code, n = struct.unpack_from("<II", rp, 0)
            raise EngineError(code, rp[8:8 + n].decode())
        if expect is not None:
            assert rtype == expect, f"expected type {expect}, got {rtype}"
        return rp

    # -- messages ---------------------------------------------------------
    def hello(self) -> dict:
        p = self.call(HELLO, expect=HELLO_OK)
        (ver,) = struct.unpack_from("<H", p, 0)
        off = 2
        out = []
        for _ in range(2):
            (n,) = struct.unpack_from("<I", p, off)
            out.append(p[off + 4: off + 4 + n].decode())
            off += 4 + n
        (nb,) = struct.unpack_from("<I", p, off)
        off += 4
        backends = []
        for _ in range(nb):
            (n,) = struct.unpack_from("<I", p, off)
            backends.append(p[off + 4: off + 4 + n].decode())
            off += 4 + n
        assert off == len(p)
        return {"protocol": ver, "engine": out[0], "llama": out[1], "backends": backends}

    def load(self, path: str, mode: int, layer_start: int = 0, layer_end: int = 0,
             n_ctx_max: int = 256, n_threads: int = 2, max_sessions: int = 8,
             kv_budget: int = 1 << 30) -> LoadInfo:
        payload = struct.pack("<B3xIIIIIQ", mode, layer_start, layer_end, n_ctx_max, n_threads,
                              max_sessions, kv_budget) + s(path)
        p = self.call(LOAD, payload, expect=LOAD_OK)
        (n,) = struct.unpack_from("<I", p, 0)
        arch = p[4:4 + n].decode()
        vals = struct.unpack_from("<IIIIIIIiiQ", p, 4 + n)
        assert 4 + n + struct.calcsize("<IIIIIIIiiQ") == len(p)
        return LoadInfo(arch, *vals)

    def tokenize(self, text: str | bytes, add_bos: bool = True, parse_special: bool = False) -> list[int]:
        p = self.call(TOKENIZE, struct.pack("<BB2x", add_bos, parse_special) + s(text), expect=TOKENS)
        (n,) = struct.unpack_from("<I", p, 0)
        assert len(p) == 4 + 4 * n
        return list(struct.unpack_from(f"<{n}i", p, 4))

    def detokenize(self, ids: list[int]) -> bytes:
        p = self.call(DETOKENIZE, struct.pack(f"<I{len(ids)}i", len(ids), *ids), expect=TEXT)
        (n,) = struct.unpack_from("<I", p, 0)
        assert len(p) == 4 + n
        return p[4:]

    def embed(self, ids: list[int]) -> np.ndarray:
        return parse_tensor(self.call(EMBED, struct.pack(f"<I{len(ids)}i", len(ids), *ids), expect=TENSOR))

    def logits(self, x: np.ndarray, only_last: bool = False, dtype: int = 0) -> np.ndarray:
        p = self.call(LOGITS, struct.pack("<B3x", only_last) + tensor_bytes(x, dtype), expect=LOGITS_OK)
        n_rows, n_vocab = struct.unpack_from("<II", p, 0)
        assert len(p) == 8 + 4 * n_rows * n_vocab
        return np.frombuffer(p, "<f4", offset=8).reshape(n_rows, n_vocab).copy()

    def open_session(self, sid: bytes, n_ctx: int) -> None:
        assert len(sid) == 16
        self.call(OPEN_SESSION, sid + struct.pack("<I", n_ctx), expect=OK)

    def close_session(self, sid: bytes) -> None:
        self.call(CLOSE_SESSION, sid, expect=OK)

    def forward(self, sid: bytes, pos: int, x: np.ndarray, dtype: int = 0) -> np.ndarray:
        return parse_tensor(self.call(FORWARD, sid + struct.pack("<I", pos) + tensor_bytes(x, dtype), expect=TENSOR))

    def stats(self) -> dict:
        p = self.call(STATS, expect=STATS_OK)
        sessions, used, budget, served = struct.unpack("<IQQQ", p)
        return {"sessions": sessions, "kv_used": used, "kv_budget": budget, "served": served}

    def shutdown(self) -> int:
        self.call(SHUTDOWN, expect=OK)
        return self.proc.wait(timeout=30)

    def close(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait()
        for f in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
            try:
                f.close()
            except Exception:
                pass
