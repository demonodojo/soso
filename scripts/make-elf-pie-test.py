#!/usr/bin/env python3
"""Generate minimal ELF64 Soso ABI fixtures (no compiler dependency)."""
import pathlib
import struct
import sys

out = pathlib.Path(sys.argv[1])
out.mkdir(parents=True, exist_ok=True)

def fixture(kind):
    data = bytearray(0x1100)
    ident = b"\x7fELF\x02\x01\x01" + bytes(9)
    struct.pack_into("<16sHHIQQQIHHHHHH", data, 0, ident, 3, 62, 1,
                     0x200, 64, 0, 0, 64, 56, 3, 0, 0, 0)
    def ph(i, typ, flags, off, va, size, align):
        struct.pack_into("<IIQQQQQQ", data, 64+i*56, typ, flags, off, va,
                         va, size, size, align)
    ph(0, 1, 5, 0, 0, 0x1000, 4096)
    ph(1, 1, 6, 0x1000, 0x1000, 0x100, 4096)
    ph(2, 2, 6, 0x1010, 0x1010, 64, 8)
    # mov rsi,[rip+disp32]; write(1, relocated_pointer, 7); exit(0).
    code = bytes.fromhex("488b35") + struct.pack("<i", 0x1000-0x207)
    code += bytes.fromhex("b802000000bf01000000ba070000004531d20f0531c031ff0f050f0b")
    data[0x200:0x200+len(code)] = code
    data[0x300:0x307] = b"PIE_OK\n"
    tags = [(7, 0x1050), (8, 24), (9, 24), (0, 0)]
    if kind == "needed":
        tags[0] = (1, 1)
    for i, (tag, val) in enumerate(tags):
        struct.pack_into("<QQ", data, 0x1010+i*16, tag, val)
    struct.pack_into("<QQq", data, 0x1050,
                     0x200 if kind == "textrel" else 0x1000,
                     1 if kind == "symbol" else 8, 0x300)
    if kind == "large":
        data.extend(bytes(70000))
    return data

for kind in ("ok", "large", "needed", "textrel", "symbol"):
    (out / ("pie-" + kind)).write_bytes(fixture(kind))
