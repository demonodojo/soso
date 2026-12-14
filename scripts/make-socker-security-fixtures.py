#!/usr/bin/env python3
"""Generate a small deterministic malformed ELF corpus for disposable QEMU."""
import pathlib
import struct
import sys

out = pathlib.Path(sys.argv[1])
out.mkdir(parents=True, exist_ok=True)

def seed(linux):
    data = bytearray(4096)
    ident = b"\x7fELF\x02\x01\x01" + bytes([3 if linux else 0]) + bytes(8)
    struct.pack_into("<16sHHIQQQIHHHHHH", data, 0, ident, 2, 62, 1,
                     0x400200, 64, 0, 0, 64, 56, 1, 0, 0, 0)
    struct.pack_into("<IIQQQQQQ", data, 64, 1, 5, 0, 0x400000,
                     0x400000, 4096, 4096, 4096)
    code = bytes.fromhex("b83c00000031ff0f050f0b" if linux else
                         "31c031ff31f60f050f0b")
    data[0x200:0x200 + len(code)] = code
    return data

# All mutations violate an explicit ELF loader contract. No valid code
# mutation or resource-intensive arbitrary machine code is executed.
mutations = [
    (18, "<H", 0),          # unsupported machine
    (32, "<Q", 0xffffffffffffffff),  # program headers outside file
    (54, "<H", 1),          # invalid program-header size
    (56, "<H", 1025),       # excessive program-header count
    (68, "<I", 7),          # W+X segment
    (96, "<Q", 8192),       # file size exceeds memory size
    (24, "<Q", 0x500000),   # entry outside executable segment
]
for linux in (False, True):
    name = "linux" if linux else "native"
    data = seed(linux)
    (out / (name + "-good")).write_bytes(data)
    for i, (offset, fmt, value) in enumerate(mutations):
        bad = bytearray(data)
        struct.pack_into(fmt, bad, offset, value)
        (out / f"{name}-bad-{i}").write_bytes(bad)
    (out / f"{name}-bad-7").write_bytes(data[:48])
