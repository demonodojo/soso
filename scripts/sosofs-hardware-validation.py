#!/usr/bin/env python3
"""Offline physical-storage validation using disposable regular images only.

No raw device writes, formatting, automatic reboot or power cut.
Run on the actual test machine and retain the independent original.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BLOCK = 4096
COMMAND = ["cargo", "run", "-p", "sosofs", "--features", "std", "--example", "migrate", "--"]


def regular_image(path):
    path = Path(path).absolute()
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_size < 4 * BLOCK or info.st_size % BLOCK:
        raise ValueError(f"not a block-aligned regular image: {path}")
    return path


def digest(path):
    with regular_image(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def copy_exclusive(source, target):
    source = regular_image(source)
    target = Path(target)
    with source.open("rb") as inp, target.open("xb") as out:
        shutil.copyfileobj(inp, out, length=1024 * 1024)
        out.flush()
        os.fsync(out.fileno())
    sync_dir(target.parent)
    if digest(source) != digest(target):
        raise RuntimeError("copied image does not match source")


def command(args):
    result = subprocess.run(COMMAND + [str(a) for a in args], cwd=ROOT, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
    if result.returncode:
        raise RuntimeError(f"migration command failed: {args[0]}\n{result.stdout}\n{result.stderr}")
    return result.stdout.strip()


def machine(directory):
    def optional(args):
        try:
            return subprocess.check_output(args, text=True, stderr=subprocess.STDOUT).strip()
        except (OSError, subprocess.CalledProcessError):
            return None
    boot_id = Path("/proc/sys/kernel/random/boot_id")
    return {"platform": platform.platform(),
            "boot_id": boot_id.read_text().strip() if boot_id.is_file() else None,
            "mount": optional(["findmnt", "--json", "--target", str(directory),
                               "--output", "SOURCE,FSTYPE,TARGET"]),
            "storage": optional(["lsblk", "--json", "--output",
                                 "NAME,TYPE,TRAN,ROTA,SIZE,MODEL,RO,MOUNTPOINTS"]),
            "git": optional(["git", "-C", str(ROOT), "rev-parse", "HEAD"]),
            "git_status": optional(["git", "-C", str(ROOT), "status", "--porcelain",
                                    "--untracked-files=no"])}


def checked_revision(info):
    revision = info.get("git")
    if not revision or info.get("git_status") != "":
        raise ValueError("hardware evidence requires a known Git revision and clean tracked files")
    return revision


def report_write(path, data):
    path = Path(path)
    with path.open("x", encoding="utf-8") as out:
        json.dump(data, out, indent=2, sort_keys=True)
        out.write("\n")
        out.flush()
        os.fsync(out.fileno())
    sync_dir(path.parent)


def prepare(source, workdir):
    source = regular_image(source).resolve(strict=True)
    workdir = Path(workdir).resolve(strict=True)
    if not workdir.is_dir():
        raise ValueError("workdir must be an existing dedicated test directory")
    if shutil.disk_usage(workdir).free < source.stat().st_size * 3:
        raise ValueError("insufficient free space for independent disposable images")
    revision = checked_revision(machine(workdir))
    run = Path(tempfile.mkdtemp(prefix="sosofs-hw-", dir=workdir))
    original_hash = digest(source)
    backup, target = run / "backup.img", run / "target.img"
    copy_exclusive(source, backup)
    copy_exclusive(source, target)
    if digest(backup) != original_hash or digest(target) != original_hash:
        raise RuntimeError("source changed while preparing test images")
    check = command(["--check", backup])
    dry = command(["--dry-run", backup, "--locked-policy"])
    migrated = command(["--in-place", target, backup, "--locked-policy", "--offline"])
    verified = command(["--verify", backup, target])
    if digest(source) != original_hash or digest(backup) != original_hash:
        raise RuntimeError("source or backup changed")
    evidence = machine(run)
    if checked_revision(evidence) != revision:
        raise RuntimeError("Git revision changed during preparation")
    result = {"source": str(source), "source_sha256": original_hash,
              "candidate_sha256": digest(target), "legacy_check": check,
              "dry_run": dry, "migration": migrated, "verification": verified,
              "machine": evidence}
    report_write(run / "prepared.json", result)
    return run


def verify(run, require_reboot=False):
    run = Path(run).resolve(strict=True)
    prepared = json.loads((run / "prepared.json").read_text())
    if (run / "verified.json").exists():
        raise ValueError("this run was already verified and rolled back")
    backup = regular_image(run / "backup.img")
    target = regular_image(run / "target.img")
    source = regular_image(prepared["source"])
    if len({(p.stat().st_dev, p.stat().st_ino) for p in (source, backup, target)}) != 3:
        raise ValueError("images alias each other")
    current = machine(run)
    if checked_revision(prepared["machine"]) != checked_revision(current):
        raise ValueError("Git revision differs from the prepared run")
    old_boot, new_boot = prepared["machine"]["boot_id"], current["boot_id"]
    reboot_observed = bool(old_boot and new_boot and old_boot != new_boot)
    if require_reboot and not reboot_observed:
        raise ValueError("no independent reboot observed")
    if digest(source) != prepared["source_sha256"] or digest(backup) != prepared["source_sha256"]:
        raise RuntimeError("original or backup changed")
    if digest(target) != prepared["candidate_sha256"]:
        raise RuntimeError("candidate bytes changed since durable preparation")
    verified = command(["--verify", backup, target])
    recovered = command(["--recover", target, backup, "--offline"])
    legacy = command(["--check", target])
    if legacy != prepared["legacy_check"]:
        raise RuntimeError("recovered legacy generation or geometry differs")
    if digest(source) != prepared["source_sha256"] or digest(backup) != prepared["source_sha256"]:
        raise RuntimeError("original or backup changed during rollback")
    final_machine = machine(run)
    if checked_revision(final_machine) != checked_revision(current):
        raise RuntimeError("Git revision changed during verification; no verified evidence published")
    report_write(run / "verified.json", {"machine": final_machine, "reboot_observed": reboot_observed,
        "verification": verified, "recovery": recovered, "legacy_check": legacy,
        "original_sha256": prepared["source_sha256"], "recovered_sha256": digest(target),
        "note": "Logical rollback preserves allocated blocks; free-block bytes can differ."})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    prep = sub.add_parser("prepare")
    prep.add_argument("--source", required=True)
    prep.add_argument("--workdir", required=True)
    prep.add_argument("--offline", action="store_true", required=True)
    check = sub.add_parser("verify")
    check.add_argument("--run", required=True)
    check.add_argument("--require-reboot", action="store_true")
    check.add_argument("--offline", action="store_true", required=True)
    args = parser.parse_args()
    if args.action == "prepare":
        print(prepare(args.source, args.workdir))
    else:
        verify(args.run, args.require_reboot)
        print(Path(args.run) / "verified.json")


if __name__ == "__main__":
    main()
