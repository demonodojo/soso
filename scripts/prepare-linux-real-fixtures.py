#!/usr/bin/env python3
"""Build and validate real Linux userland fixtures before marking for Soso."""
import pathlib
import shutil
import subprocess
import sys
import tempfile

SOURCE = r"""
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc != 2 || strcmp(argv[1], "soso") || getpid() <= 0) return 2;
    char *p = malloc(8192);
    if (!p) return 3;
    memset(p, 'x', 8192);
    if (p[8191] != 'x') return 4;
    free(p);
    const char msg[] = "L8_MUSL_OK\n";
    return write(1, msg, sizeof(msg)-1) == sizeof(msg)-1 ? 0 : 5;
}
"""

def checked_binary(path, args, marker):
    result = subprocess.run([str(path), *args], check=True, capture_output=True)
    if result.stdout != marker:
        raise ValueError(f"unexpected host fixture output: {result.stdout!r}")
    data = bytearray(path.read_bytes())
    if (data[:7] != b"\x7fELF\x02\x01\x01" or data[7] not in (0, 3)
            or data[18:20] != b"\x3e\x00"):
        raise ValueError("not a supported x86-64 ELF")
    # Reject PT_INTERP: this milestone explicitly tests static real programs.
    import struct
    phoff, = struct.unpack_from("<Q", data, 32)
    entsize, count = struct.unpack_from("<HH", data, 54)
    if any(struct.unpack_from("<I", data, phoff+i*entsize)[0] == 3
           for i in range(count)):
        raise ValueError("fixture is dynamically linked")
    data[7] = 3
    path.write_bytes(data)

def main(dest):
    dest.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        source = pathlib.Path(tmp)/"fixture.c"
        source.write_text(SOURCE)
        musl = dest/"real-musl"
        subprocess.run(["musl-gcc", "-static", "-O2", str(source), "-o", str(musl)], check=True)
    checked_binary(musl, ["soso"], b"L8_MUSL_OK\n")
    busybox = dest/"busybox"
    shutil.copyfile(shutil.which("busybox") or "/bin/busybox", busybox)
    busybox.chmod(0o755)
    checked_binary(busybox, ["echo", "L8_BUSYBOX_OK"], b"L8_BUSYBOX_OK\n")

if __name__ == "__main__":
    main(pathlib.Path(sys.argv[1]).resolve())
