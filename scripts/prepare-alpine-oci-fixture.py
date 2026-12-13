#!/usr/bin/env python3
"""Pull a real Alpine OCI image and convert it without Docker or host mounts."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys

IMAGE = "docker.io/library/alpine:3.22"

def main(directory):
    directory.mkdir(parents=True, exist_ok=True)
    layout = directory/"alpine-layout"
    target = directory/"alpine-l12"
    subprocess.run(["skopeo", "--override-os", "linux", "--override-arch", "amd64",
                    "copy", "--format", "oci", "docker://"+IMAGE,
                    "oci:"+str(layout)+":alpine"], check=True)
    index = json.loads((layout/"index.json").read_text())
    manifest = index["manifests"][0]["digest"]
    print("Alpine OCI manifest:", manifest, flush=True)
    subprocess.run([sys.executable, str(Path(__file__).with_name("socker-oci-import.py")),
                    str(layout), str(target), "--tag", "alpine", "--allow-linux"], check=True)
    # Verify this is the distribution image and not a synthetic ELF fixture.
    root = target/"rootfs"
    if not (root/"etc/alpine-release").read_text().strip().startswith("3.22."):
        raise ValueError("unexpected Alpine release")
    if not (target/"socker-links.txt").is_file():
        raise ValueError("Alpine symlink metadata missing")
    if not (root/"bin/busybox").is_file():
        raise ValueError("Alpine BusyBox missing")
    if (root/"bin/busybox").read_bytes()[:8] != b"\x7fELF\x02\x01\x01\x03":
        raise ValueError("Alpine BusyBox ABI not marked")
    if any(p.is_symlink() for p in target.rglob("*")):
        raise ValueError("host transport contains a symbolic link")
    print("Alpine BusyBox sha256:", hashlib.sha256((root/"bin/busybox").read_bytes()).hexdigest())

if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
