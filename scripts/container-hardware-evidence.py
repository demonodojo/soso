#!/usr/bin/env python3
"""Bind operator-supplied disposable hardware test evidence to one revision.

No device access, power operation, or test execution. A bundle records
provenance and validates expected markers; it does not attest physical
hardware, authenticity of logs, or complete isolation.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess

ROOT = Path(__file__).resolve().parents[1]
MAX_ARTIFACT = 64 * 1024 * 1024
REQUIRED = {"boot.log", "isolation.log", "smp.log", "prepared.json", "verified.json"}
MARKERS = {"SEC_SYSCALL_OK", "SEC_RAIZ_OK", "SEC_LINK_OK", "SEC_PROC_OK",
           "SEC_SHM_OK", "SEC_RED_OK", "SEC_CUOTA_OK", "SEC_DEV_OK"}


def read_regular(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_ARTIFACT:
            raise ValueError(f"not a bounded regular artifact: {path}")
        data = stream.read(MAX_ARTIFACT + 1)
        if not data or len(data) > MAX_ARTIFACT:
            raise ValueError(f"empty or oversized artifact: {path}")
        return data


def revision():
    git = lambda *args: subprocess.check_output(
        ["git", "-C", str(ROOT), *args], text=True).strip()
    if git("status", "--porcelain", "--untracked-files=no"):
        raise ValueError("tracked working tree is dirty")
    return git("rev-parse", "HEAD")


def collect(directory, expected_revision, machine, storage, cpus):
    if not re.fullmatch(r"[0-9a-f]{40,64}", expected_revision):
        raise ValueError("invalid revision")
    if not machine.strip() or len(machine) > 200 or storage not in ("nvme", "sata", "usb"):
        raise ValueError("explicit test machine and storage type required")
    if not 2 <= cpus <= 256:
        raise ValueError("SMP evidence requires at least two CPUs")
    data = {name: read_regular(directory / name) for name in sorted(REQUIRED)}
    prepared = json.loads(data["prepared.json"])
    verified = json.loads(data["verified.json"])
    for report in (prepared, verified):
        if report["machine"]["git"] != expected_revision or report["machine"]["git_status"] != "":
            raise ValueError("migration evidence revision mismatch")
    if verified.get("reboot_observed") is not True:
        raise ValueError("migration report lacks independent reboot")
    original = prepared["source_sha256"]
    if not re.fullmatch(r"[0-9a-f]{64}", original) or verified["original_sha256"] != original:
        raise ValueError("migration original hash mismatch")
    for field in (prepared["candidate_sha256"], verified["recovered_sha256"]):
        if not re.fullmatch(r"[0-9a-f]{64}", field):
            raise ValueError("invalid migration image hash")
    if prepared["legacy_check"] != verified["legacy_check"]:
        raise ValueError("migration rollback generation mismatch")
    isolation = set(data["isolation.log"].decode("utf-8").splitlines())
    if not MARKERS <= {line.strip() for line in isolation}:
        raise ValueError("missing isolation success markers")
    smp = {line.strip() for line in data["smp.log"].decode("utf-8").splitlines()}
    if f"SEC_SMP_OK cpus={cpus} workers=4 rounds=32" not in smp:
        raise ValueError("missing matching SMP success marker")
    # Boot log is retained for human review, never interpreted as an
    # attestation. Do not mark the release gate passed automatically.
    return {"schema": 1, "revision": expected_revision, "machine": machine,
            "storage": storage, "cpus": cpus, "status": "operator_evidence_needs_review",
            "artifacts": {name: {"sha256": hashlib.sha256(raw).hexdigest(),
                                 "bytes": len(raw)} for name, raw in data.items()}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--machine", required=True)
    parser.add_argument("--storage", choices=["nvme", "sata", "usb"], required=True)
    parser.add_argument("--cpus", type=int, required=True)
    args = parser.parse_args()
    rev = revision()
    result = collect(args.directory, rev, args.machine, args.storage, args.cpus)
    if revision() != rev:
        raise ValueError("revision changed while collecting")
    with (args.directory / "container-evidence.json").open("x", encoding="utf-8") as out:
        json.dump(result, out, sort_keys=True, indent=2)
        out.write("\n")


if __name__ == "__main__":
    main()
