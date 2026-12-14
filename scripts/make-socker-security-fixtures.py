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

# Linux ABI positive control plus denied host operations. Arguments are
# deliberately zero and this fixture runs only in the disposable guest.
data = seed(True)
code = bytearray()
fixes = []
def emit(hex_code):
    code.extend(bytes.fromhex(hex_code))
def imm(op, value):
    emit(op)
    code.extend(struct.pack("<I", value))
def fail_if(op):
    emit(op)
    fixes.append(len(code))
    code.extend(bytes(4))

for nr in (102, 104, 107, 108):
    imm("b8", nr)
    emit("0f054885c0")  # namespace-local root is still uid/gid zero
    fail_if("0f85")

imm("b8", 39)     # getpid
emit("0f054883f801")
fail_if("0f85")
for nr in (105, 106, 113, 114, 117, 119, 169, 165, 101, 172, 173, 272, 308, 166, 155, 175, 176, 246, 298, 321, 323, 425, 435, 0xffffffff):
    emit("31ff31f631d24531d24531c04531c9")
    imm("b8", nr)
    emit("0f054883f8da")    # ENOSYS (-38)
    fail_if("0f85")
# A host-only file must not be visible in the confined Linux namespace.
imm("b8", 2)
emit("48bf")
code.extend(struct.pack("<Q", 0x400800))
emit("31f631d20f054885c0")
fail_if("0f89")     # fail on nonnegative descriptor
imm("b8", 231)
emit("31ff0f050f0b")
failure = len(code)
imm("b8", 231)
imm("bf", 1)
emit("0f050f0b")
for pos in fixes:
    struct.pack_into("<i", code, pos, failure - pos - 4)
data[0x200:0x200 + len(code)] = code
data[0x800:0x800 + len(b"/tmp/sec-host-marker\x00")] = b"/tmp/sec-host-marker\x00"
(out / "linux-security").write_bytes(data)
