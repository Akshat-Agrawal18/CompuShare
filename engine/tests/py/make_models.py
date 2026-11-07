#!/usr/bin/env python3
"""Build every model file the engine tests use into one directory.

    make_models.py --out DIR --quantize PATH/TO/cs-test-quantize
"""

from __future__ import annotations

import argparse
import pathlib
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
TOOLS = HERE.parents[2] / "tools"
sys.path.insert(0, str(TOOLS))

import gguf  # noqa: E402

import gen_tiny_model  # noqa: E402
import slice_gguf  # noqa: E402


def rewrite(src: pathlib.Path, dst: pathlib.Path, overrides: dict) -> None:
    """Copy src with some metadata values replaced (same value type)."""
    reader = gguf.GGUFReader(str(src))
    arch = overrides.get("general.architecture", reader.fields["general.architecture"].contents())
    w = gguf.GGUFWriter(str(dst), arch)
    for f in reader.fields.values():
        if f.name == "general.architecture" or f.name.startswith("GGUF."):
            continue
        vtype = f.types[0]
        sub = f.types[-1] if vtype == gguf.GGUFValueType.ARRAY else None
        w.add_key_value(f.name, overrides.get(f.name, f.contents()), vtype, sub_type=sub)
    for t in reader.tensors:
        w.add_tensor_info(t.name, t.data.shape, t.data.dtype, t.data.nbytes, t.tensor_type)
    w.write_header_to_file()
    w.write_kv_data_to_file()
    w.write_ti_data_to_file()
    for t in reader.tensors:
        w.write_tensor_data(t.data)
    w.close()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True, type=pathlib.Path)
    ap.add_argument("--quantize", required=True)
    args = ap.parse_args()
    out: pathlib.Path = args.out
    out.mkdir(parents=True, exist_ok=True)

    gen_tiny_model.main(["--out-dir", str(out)])

    q = args.quantize
    subprocess.run([q, out / "tiny-f32.gguf", out / "tiny-q4_0.gguf", "q4_0"], check=True)
    subprocess.run([q, out / "wide-f32.gguf", out / "wide-q4_k.gguf", "q4_K"], check=True)
    subprocess.run([q, out / "wide-f32.gguf", out / "wide-q6_k.gguf", "q6_K"], check=True)

    for name in ("tiny-f32", "tiny-q8_0", "tiny-llama3-f32", "tiny-qwen2-f32", "wide-q4_k"):
        src = out / f"{name}.gguf"
        n_layer = 2 if name.startswith("wide") else 4
        half = n_layer // 2
        slice_gguf.slice_gguf(str(src), str(out / f"{name}.blk0-{half}.gguf"), False, 0, half)
        slice_gguf.slice_gguf(str(src), str(out / f"{name}.blk{half}-{n_layer}.gguf"), False, half, n_layer)
        slice_gguf.slice_gguf(str(src), str(out / f"{name}.head.gguf"), True)

    rewrite(out / "tiny-f32.blk0-2.gguf", out / "bad-arch.gguf", {"general.architecture": "falcon"})
    rewrite(out / "tiny-f32.blk0-2.gguf", out / "bad-shape.gguf", {"llama.feed_forward_length": 96})
    (out / ".stamp").write_text("ok\n")
    print(f"models in {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
