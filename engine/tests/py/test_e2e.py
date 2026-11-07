"""End-to-end tests: the real cs-engine binary over pipes, checked against the
NumPy reference (tools/reference.py) and the protocol document."""

from __future__ import annotations

import os
import platform
import struct
import subprocess
import sys

import numpy as np
import pytest

import engine_client as ec
import reference
import slice_gguf

RNG = np.random.default_rng(7)
SID = bytes(range(16))

# Tolerance for F32 models against the float64 NumPy reference. The KV cache is
# F16. On ARM CPUs with fp16 support (Apple silicon), ggml's F16 dot products
# add partial sums in F16, which costs about 1e-3 relative accuracy. llama.cpp
# does the same, and test_oracle checks that the engine matches llama.cpp
# bit for bit there, so the looser bound here only covers ggml's rounding.
_ARM = (os.environ.get("CS_TEST_ARCH") or platform.machine()).lower() in ("arm64", "aarch64")
F32_TOL = 2e-3 if _ARM else 2e-4


def rel(a: np.ndarray, b: np.ndarray) -> float:
    return float(np.max(np.abs(np.asarray(a, np.float64) - b)) / max(1e-12, np.max(np.abs(b))))


def blocks_engine(spawn, path, start, end, *args, **kw):
    e = spawn(*args)
    e.hello()
    info = e.load(str(path), 1, start, end, **kw)
    return e, info


# ---------------------------------------------------------------- basics --

def test_hello_and_load(spawn, models):
    e = spawn()
    h = e.hello()
    assert h["protocol"] == 1
    assert "CPU" in h["backends"]
    assert h["llama"].startswith("b")
    info = e.load(str(models / "tiny-f32.gguf"), 0)
    assert (info.arch, info.n_layer, info.n_embd, info.n_vocab) == ("llama", 4, 64, 448)
    assert (info.n_head, info.n_head_kv, info.n_ff) == (4, 2, 128)
    assert info.bos == 1 and info.eos == 2 and info.weights_bytes > 0
    assert e.shutdown() == 0


@pytest.mark.parametrize("name,tol", [
    ("tiny-f32", F32_TOL), ("tiny-mha-f32", F32_TOL), ("tiny-llama3-f32", F32_TOL),
    ("tiny-yarn-f32", F32_TOL), ("tiny-qwen2-f32", F32_TOL), ("tiny-f16", 5e-3),
    ("tiny-q8_0", 5e-2),
])
def test_blocks_match_reference(spawn, models, name, tol):
    ref = reference.Model(str(models / f"{name}.gguf"))
    e, _ = blocks_engine(spawn, models / f"{name}.gguf", 1, 3)
    e.open_session(SID, 64)
    cache = ref.new_cache(64, 1, 3)
    x = RNG.standard_normal((9, 64)).astype(np.float32)
    assert rel(e.forward(SID, 0, x), ref.blocks(x, 1, 3, 0, cache)) <= tol
    # Incremental rows on top of the cached prefix.
    for pos in range(9, 12):
        r = RNG.standard_normal((1, 64)).astype(np.float32)
        assert rel(e.forward(SID, pos, r), ref.blocks(r, 1, 3, pos, cache)) <= tol


def pipeline(spawn, models, name, n_layer, slices):
    base = models / name
    head = spawn()
    head.hello()
    head.load(str(base) + (".head.gguf" if slices else ".gguf"), 0)
    half = n_layer // 2
    stages = []
    for a, b in ((0, half), (half, n_layer)):
        s = spawn()
        s.hello()
        s.load(str(base) + (f".blk{a}-{b}.gguf" if slices else ".gguf"), 1, a, b)
        s.open_session(SID, 128)
        stages.append(s)

    def run(ids, pos, only_last=False):
        x = head.embed(ids)
        for s in stages:
            x = s.forward(SID, pos, x)
        return head.logits(x, only_last=only_last)

    return head, run


@pytest.mark.parametrize("name,slices", [("tiny-f32", True), ("tiny-qwen2-f32", True),
                                         ("tiny-llama3-f32", False)])
def test_pipeline_logits_match_reference(spawn, models, name, slices):
    ref = reference.Model(str(models / f"{name}.gguf"))
    _, run = pipeline(spawn, models, name, 4, slices)
    ids = [1] + list(RNG.integers(3, 448, 15))
    assert rel(run(ids, 0), ref.full(ids)) <= F32_TOL


def test_greedy_decode(spawn, models):
    ref = reference.Model(str(models / "tiny-f32.gguf"))
    head, run = pipeline(spawn, models, "tiny-f32", 4, True)
    ids = head.tokenize("hello world", add_bos=True)
    assert ids[0] == 1
    out = list(ids)
    lg = run(ids, 0, only_last=True)
    assert lg.shape == (1, 448)
    for _ in range(12):
        nxt = int(np.argmax(lg[0]))
        out.append(nxt)
        lg = run([nxt], len(out) - 1, only_last=True)
    # Every greedy choice is the reference's argmax (or within rounding of it).
    full = ref.full(out[:-1])
    for i in range(len(ids) - 1, len(out) - 1):
        chosen = out[i + 1]
        assert full[i][chosen] >= full[i].max() - 1e-3
    text = head.detokenize(out[len(ids):])
    assert isinstance(text, bytes)


def test_tokenizer_round_trip(spawn, models):
    e = spawn()
    e.hello()
    e.load(str(models / "tiny-f32.head.gguf"), 0)
    for text in ["hello world", "héllo wörld ✓", "a\nb\tc", ""]:
        ids = e.tokenize(text, add_bos=False)
        assert e.detokenize(ids).decode() == (" " + text if text else "")
    assert e.tokenize("hi", add_bos=True)[0] == 1
    assert 1 not in e.tokenize("hi", add_bos=False)


def test_f16_io(spawn, models):
    e, _ = blocks_engine(spawn, models / "tiny-f32.gguf", 0, 4)
    e.open_session(SID, 32)
    e.open_session(SID[::-1], 32)
    x = RNG.standard_normal((5, 64)).astype(np.float16)
    y16 = e.forward(SID, 0, x, dtype=1)
    assert y16.dtype == np.float16 and y16.shape == (5, 64)
    y32 = e.forward(SID[::-1], 0, x.astype(np.float32))
    assert rel(y16.astype(np.float32), y32) <= 2e-3


def test_slice_tool_and_slices(spawn, models, tmp_path):
    dst = tmp_path / "s.gguf"
    names = slice_gguf.slice_gguf(str(models / "tiny-llama3-f32.gguf"), str(dst), False, 1, 3)
    assert "rope_freqs.weight" in names
    assert all(n == "rope_freqs.weight" or n.startswith(("blk.1.", "blk.2.")) for n in names)
    rc = subprocess.run([sys.executable, slice_gguf.__file__, str(models / "tiny-f32.gguf"),
                         str(tmp_path / "h.gguf"), "--head"], capture_output=True)
    assert rc.returncode == 0, rc.stderr
    x = RNG.standard_normal((4, 64)).astype(np.float32)
    full, _ = blocks_engine(spawn, models / "tiny-llama3-f32.gguf", 1, 3)
    part, _ = blocks_engine(spawn, dst, 1, 3)
    for e in (full, part):
        e.open_session(SID, 16)
    assert np.array_equal(full.forward(SID, 0, x), part.forward(SID, 0, x))
    # The slice does not hold layer 0, and a head slice has no blocks.
    e = spawn()
    e.hello()
    with pytest.raises(ec.EngineError) as ei:
        e.load(str(dst), 1, 0, 2)
    assert ei.value.code == ec.IO
    e.load(str(tmp_path / "h.gguf"), 0)


# ----------------------------------------------------- errors and frames --

def test_errors_are_recoverable(spawn, models):
    e, _ = blocks_engine(spawn, models / "tiny-f32.gguf", 0, 2, max_sessions=1, n_ctx_max=64)
    x = RNG.standard_normal((2, 64)).astype(np.float32)
    cases = [
        (lambda: e.forward(SID, 0, x), ec.BAD_STATE),                     # unknown session
        (lambda: e.call(ec.TOKENIZE, b"\0\0\0\0" + ec.s("x")), ec.NOT_SUPPORTED),
        (lambda: e.open_session(SID, 65), ec.BAD_ARG),
        (lambda: e.load(str(models / "tiny-f32.gguf"), 1, 0, 1), ec.BAD_STATE),
        (lambda: e.call(99), ec.NOT_SUPPORTED),
        (lambda: e.call(ec.OPEN_SESSION, SID), ec.BAD_ARG),               # short payload
    ]
    for fn, code in cases:
        with pytest.raises(ec.EngineError) as ei:
            fn()
        assert ei.value.code == code
    e.open_session(SID, 8)
    with pytest.raises(ec.EngineError) as ei:
        e.open_session(SID[::-1], 8)
    assert ei.value.code == ec.BUDGET
    bad = x.copy()
    bad[1, 3] = np.nan
    for fn, code in [(lambda: e.forward(SID, 0, bad), ec.BAD_ARG),
                     (lambda: e.forward(SID, 1, x), ec.BAD_ARG),       # pos > len
                     (lambda: e.forward(SID, 0, np.zeros((9, 64), np.float32)), ec.BUDGET),
                     (lambda: e.forward(SID, 0, np.zeros((1, 32), np.float32)), ec.BAD_ARG)]:
        with pytest.raises(ec.EngineError) as ei:
            fn()
        assert ei.value.code == code
    assert e.forward(SID, 0, x).shape == (2, 64)
    st = e.stats()
    assert st["sessions"] == 1 and 0 < st["kv_used"] <= st["kv_budget"]
    assert e.shutdown() == 0


def test_load_errors(spawn, models):
    e = spawn()
    e.hello()
    for path, mode, a, b, code in [
        (models / "missing.gguf", 1, 0, 1, ec.IO),
        (models / "bad-arch.gguf", 1, 0, 1, ec.NOT_SUPPORTED),
        (models / "bad-shape.gguf", 1, 0, 1, ec.IO),
        (models / "tiny-f32.gguf", 1, 2, 5, ec.BAD_ARG),
    ]:
        with pytest.raises(ec.EngineError) as ei:
            e.load(str(path), mode, a, b)
        assert ei.value.code == code, path
    e.load(str(models / "tiny-f32.gguf"), 1, 0, 1)
    with pytest.raises(ec.EngineError) as ei:
        e.load(str(models / "tiny-f32.gguf"), 1, 0, 1)
    assert ei.value.code == ec.BAD_STATE


def _expect_bad_frame(e: ec.Engine, data: bytes, close: bool = False) -> None:
    e.send_raw(data)
    if close:
        e.proc.stdin.close()
    mtype, _, p = e.read_frame()
    assert mtype == ec.ERROR and struct.unpack_from("<I", p)[0] == ec.BAD_FRAME
    assert e.proc.wait(timeout=30) == 2


def test_bad_frames_exit_2(spawn):
    e = spawn()
    good = e.frame(ec.HELLO)
    _expect_bad_frame(e, b"XXXX" + good[4:])
    e = spawn()
    _expect_bad_frame(e, ec.HDR.pack(ec.MAGIC, 2, ec.HELLO, 1, 0, 0))
    e = spawn()
    _expect_bad_frame(e, ec.HDR.pack(ec.MAGIC, 1, ec.HELLO, 1, 0, 1))
    e = spawn("--max-frame", "4096")
    e.hello()
    _expect_bad_frame(e, ec.HDR.pack(ec.MAGIC, 1, ec.TOKENIZE, 2, 4097, 0))
    e = spawn()
    _expect_bad_frame(e, good[:10], close=True)
    e = spawn()
    _expect_bad_frame(e, ec.HDR.pack(ec.MAGIC, 1, ec.HELLO, 1, 8, 0) + b"abc", close=True)


def test_eof_exits_0(spawn):
    e = spawn()
    e.hello()
    e.proc.stdin.close()
    assert e.proc.wait(timeout=30) == 0


@pytest.mark.parametrize("args", [["--bogus"], ["--max-frame", "100"], ["--max-frame", "-1"],
                                  ["--log-level", "loud"], ["--max-frame"]])
def test_bad_cli_exits_64(engine_bin, args):
    r = subprocess.run([engine_bin, *args], stdin=subprocess.DEVNULL, capture_output=True,
                       timeout=30)
    assert r.returncode == 64
    assert b"usage" in r.stderr


# --------------------------------------------------------------- sandbox --

@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="Linux lockdown only")
def test_sandbox_lockdown(spawn, models):
    x = RNG.standard_normal((3, 64)).astype(np.float32)
    plain, _ = blocks_engine(spawn, models / "tiny-f32.gguf", 0, 4)
    plain.open_session(SID, 16)
    want = plain.forward(SID, 0, x)

    # LeakSanitizer (sanitizer builds only) needs ptrace-style clone at exit,
    # which the sandbox refuses.
    env = dict(os.environ)
    env["ASAN_OPTIONS"] = env.get("ASAN_OPTIONS", "") + ":detect_leaks=0"
    e = spawn("--sandbox", env=env)
    e.hello()
    e.load(str(models / "tiny-f32.gguf"), 1, 0, 4)
    status = open(f"/proc/{e.proc.pid}/status").read()
    fields = dict(line.split(":\t", 1) for line in status.splitlines() if ":\t" in line)
    assert fields["Seccomp"].strip() == "2"
    assert fields["NoNewPrivs"].strip() == "1"
    e.open_session(SID, 16)
    assert np.array_equal(e.forward(SID, 0, x), want)
    assert e.shutdown() == 0
