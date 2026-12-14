#!/usr/bin/env python3
"""Build standalone Linux ABI regressions for the QEMU guest."""
from pathlib import Path
import subprocess
import sys
dest=Path(sys.argv[1])
dest.mkdir(parents=True,exist_ok=True)
for source in sorted(Path(__file__).with_name("linux-tests").glob("*.c")):
    target=dest/("pie-"+source.stem)
    subprocess.run(["gcc","-O2","-ffreestanding","-fno-pie","-no-pie","-nostdlib",
                    "-static","-fno-stack-protector","-fno-asynchronous-unwind-tables",
                    "-Wl,--build-id=none",str(source),"-o",str(target)],check=True)
    data=bytearray(target.read_bytes())
    if data[:7]!=b"\x7fELF\x02\x01\x01" or data[18:20]!=b"\x3e\x00":
        raise ValueError(f"invalid Linux fixture {source}")
    data[7]=3
    target.write_bytes(data)
