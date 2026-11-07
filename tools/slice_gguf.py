#!/usr/bin/env python3
"""Write a slice GGUF: all metadata of the source, only some tensors.

    slice_gguf.py SRC DST --layers START END   # blk.START .. blk.END-1 (+ rope_freqs)
    slice_gguf.py SRC DST --head               # token_embd, output_norm, output

The slice is what a provider receives: the engine loads only the tensors for
its role and must not need the rest.
"""

from __future__ import annotations

import argparse
import re
import sys

import gguf

HEAD_TENSORS = {"token_embd.weight", "output_norm.weight", "output.weight", "output.bias"}
# Non-layer tensors the blocks stage needs.
BLOCKS_GLOBAL = {"rope_freqs.weight"}
BLK_RE = re.compile(r"^blk\.(\d+)\.")


def wanted(name: str, head: bool, start: int, end: int) -> bool:
    if head:
        return name in HEAD_TENSORS
    if name in BLOCKS_GLOBAL:
        return True
    m = BLK_RE.match(name)
    return m is not None and start <= int(m.group(1)) < end


def slice_gguf(src: str, dst: str, head: bool, start: int = 0, end: int = 0) -> list[str]:
    reader = gguf.GGUFReader(src)
    arch_field = reader.fields[gguf.Keys.General.ARCHITECTURE]
    arch = arch_field.contents()
    writer = gguf.GGUFWriter(dst, arch)
    for field in reader.fields.values():
        if field.name == gguf.Keys.General.ARCHITECTURE or field.name.startswith("GGUF."):
            continue
        vtype = field.types[0]
        sub_type = field.types[-1] if vtype == gguf.GGUFValueType.ARRAY else None
        writer.add_key_value(field.name, field.contents(), vtype, sub_type=sub_type)

    kept = [t for t in reader.tensors if wanted(t.name, head, start, end)]
    if not kept:
        raise SystemExit("slice_gguf: no tensors selected")
    for t in kept:
        writer.add_tensor_info(t.name, t.data.shape, t.data.dtype, t.data.nbytes, t.tensor_type)
    writer.write_header_to_file()
    writer.write_kv_data_to_file()
    writer.write_ti_data_to_file()
    for t in kept:
        writer.write_tensor_data(t.data, tensor_endianess=reader.endianess)
    writer.close()
    return [t.name for t in kept]


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("src")
    ap.add_argument("dst")
    g = ap.add_mutually_exclusive_group(required=True)
    g.add_argument("--layers", nargs=2, type=int, metavar=("START", "END"))
    g.add_argument("--head", action="store_true")
    args = ap.parse_args(argv)
    if args.layers and not (0 <= args.layers[0] < args.layers[1]):
        ap.error("--layers needs 0 <= START < END")
    start, end = args.layers if args.layers else (0, 0)
    names = slice_gguf(args.src, args.dst, args.head, start, end)
    print(f"{args.dst}: {len(names)} tensors")
    return 0


if __name__ == "__main__":
    sys.exit(main())
