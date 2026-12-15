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
    target = directory/"alpine-l12"
    # Exercise the actual registry helper in the existing networked CI job.
    result = subprocess.run(
        [sys.executable, str(Path(__file__).with_name("socker-oci-pull.py")),
         IMAGE, str(target), "--allow-linux"],
        check=True, stdout=subprocess.PIPE, text=True, timeout=660)
    # Skopeo also emits progress on stdout; the helper prints its digest last.
    lines = result.stdout.strip().splitlines()
    digest = lines[-1] if lines else ""
    provenance = json.loads((target/"socker-oci-provenance.json").read_text())
    if (provenance["manifest_digest"] != digest or
            not digest.startswith("sha256:") or len(digest) != 71 or
            any(c not in "0123456789abcdef" for c in digest[7:]) or
            provenance["platform"] != {"os": "linux", "architecture": "amd64"} or
            not provenance["linux_elf_marked"]):
        raise ValueError("registry import provenance mismatch")
    if list(directory.glob(".oci-pull-*")):
        raise ValueError("registry pull left a staging directory")
    print("Alpine OCI manifest:", digest, flush=True)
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
