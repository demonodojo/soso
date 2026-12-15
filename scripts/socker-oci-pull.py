#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""Fetch a registry image on the host and convert it into a Socker image tree.

Uses skopeo for registry authentication, TLS and manifest negotiation. This
is a host-side transport helper, not a native guest pull implementation.
"""
import argparse
import importlib.util
import re
import subprocess
import tempfile
from pathlib import Path

_spec = importlib.util.spec_from_file_location(
    "socker_oci_import", Path(__file__).with_name("socker-oci-import.py"))
oci = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(oci)


def registry_reference(reference):
    # Accept a registry reference only, never a skopeo transport or options.
    # Skopeo performs the full Docker reference grammar validation.
    if not isinstance(reference, str) or not re.fullmatch(
            r"[A-Za-z0-9][A-Za-z0-9._:/@-]{0,511}", reference):
        raise ValueError("invalid registry reference")
    if ":/" in reference or any(p in ("", ".", "..")
                                for p in reference.split("/")):
        raise ValueError("invalid registry reference")
    if "@" in reference:
        name, sep, digest = reference.partition("@")
        if not name or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
            raise ValueError("invalid manifest digest")
        return reference, digest
    return reference, None


def pull(reference, destination, *, allow_linux=False, authfile=None,
         verify_key=None):
    reference, digest = registry_reference(reference)
    destination = Path(destination)
    if destination.exists() or destination.is_symlink():
        raise ValueError("destination already exists")
    if verify_key is not None:
        # Never verify a mutable tag and subsequently fetch a different
        # manifest. The same pinned reference is passed to both tools.
        if digest is None:
            raise ValueError("signature verification requires a pinned manifest digest")
        key = Path(verify_key).resolve(strict=True)
        if not key.is_file():
            raise ValueError("verification key must be a local regular file")
        # No shell, insecure flags, or fallback on verification failure.
        # cosign uses its own registry authentication environment; the
        # skopeo authfile is deliberately not copied or exposed to it.
        subprocess.run(["cosign", "verify", "--key", str(key), reference],
                       check=True, timeout=120, stdout=subprocess.DEVNULL)
    # Keep temporary downloads away from the destination. The importer
    # publishes the converted tree only after all content checks succeed.
    with tempfile.TemporaryDirectory(prefix=".oci-pull-", dir=destination.parent) as tmp:
        layout = Path(tmp) / "layout"
        platform = "linux" if allow_linux else "soso"
        command = ["skopeo", "--override-os", platform,
                   "--override-arch", "amd64", "copy", "--src-tls-verify=true",
                   "--format", "oci"]
        if authfile is not None:
            command.extend(["--src-authfile", str(authfile)])
        # A requested digest must not change during registry-to-OCI
        # conversion. If conversion or index selection changes it, fail
        # rather than claiming the original digest was verified.
        if digest is not None:
            command.append("--preserve-digests")
        command.extend(["docker://" + reference, "oci:" + str(layout) + ":socker"])
        subprocess.run(command, check=True, timeout=600)
        return oci.convert(layout, destination, tag="socker",
                           allow_linux=allow_linux, expected_digest=digest)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference")
    parser.add_argument("destination", type=Path)
    parser.add_argument("--allow-linux", action="store_true",
                        help="select experimental linux/amd64 instead of soso/amd64")
    parser.add_argument("--authfile", type=Path,
                        help="read registry credentials from an existing skopeo auth file")
    parser.add_argument("--verify-key", type=Path,
                        help="require cosign signature with this local public key; requires @sha256")
    args = parser.parse_args()
    try:
        digest = pull(args.reference, args.destination, allow_linux=args.allow_linux,
                      authfile=args.authfile, verify_key=args.verify_key)
        print(digest)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError,
            oci.tarfile.TarError, EOFError) as exc:
        parser.exit(1, f"OCI registry pull: {exc}\n")


if __name__ == "__main__":
    main()
