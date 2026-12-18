#!/usr/bin/env python3
"""Mirror published SAL packages and compile the upstream concurrency fixtures."""
import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import sys
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[2]
VERSION = (ROOT / "config/sal-version").read_text().strip().split("=", 1)[1]
SOURCE = pathlib.Path(sys.argv[1]).resolve()
OUT = ROOT / "target/sal/validation"
RELEASE = f"https://github.com/demonodojo/sal/releases/download/v{VERSION}"
CATALOG = "https://raw.githubusercontent.com/demonodojo/sal/main/paquetes"

def fetch(url, dest):
    dest.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(["curl", "-fsSL", "--retry", "3", "-o", str(dest), url], check=True)

def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

def entry(index, name, version):
    fields = [line.split() for line in index.read_text().splitlines()
              if line.startswith(f"p {name} {version} ")]
    if len(fields) != 1 or len(fields[0]) != 7:
        raise RuntimeError(f"missing or invalid catalog entry: {name} {version}")
    return fields[0]

def check_package(directory, row):
    for filename, digest, size in (("paquete.txt", row[3], row[4]),
                                    ("paquete.pack", row[5], row[6])):
        path = directory / filename
        if path.stat().st_size != int(size) or sha(path) != digest:
            raise RuntimeError(f"catalog checksum mismatch: {path}")

def main():
    shutil.rmtree(OUT, ignore_errors=True)
    catalog = OUT / "catalog/sal"
    index = catalog / "indice.txt"
    fetch(CATALOG + "/indice.txt", index)
    row = entry(index, "sal", VERSION)
    package = catalog / "sal" / VERSION
    for filename in ("paquete.txt", "paquete.pack"):
        fetch(f"{CATALOG}/sal/{VERSION}/{filename}", package / filename)
    check_package(package, row)
    # The catalog and release must identify precisely the same bytes.
    meta_path = OUT / "release.json"
    fetch(f"https://api.github.com/repos/demonodojo/sal/releases/tags/v{VERSION}", meta_path)
    assets = {asset["name"]: asset for asset in json.loads(meta_path.read_text())["assets"]}
    for ext, digest in (("txt", row[3]), ("pack", row[5])):
        asset = assets[f"sal-{VERSION}-soso-x86_64.{ext}"]
        if asset.get("digest") != "sha256:" + digest:
            raise RuntimeError(f"release/catalog mismatch for {ext}")
    standard = OUT / "standard"
    name = f"standard-{VERSION}-soso-x86_64"
    fetch(f"{RELEASE}/{name}", standard)
    if assets[name].get("digest") != "sha256:" + sha(standard):
        raise RuntimeError("Standard release checksum mismatch")
    subprocess.run(["python3", str(ROOT / "scripts/sal-elf.py"), str(standard)], check=True)
    # Use the real published dependency from this checkout, not a fabricated registration.
    local = ROOT / "rootfs/share/paquetes"
    dep_index = local / "indice.txt"
    versions = [line.split()[2] for line in dep_index.read_text().splitlines()
                if line.startswith("p soso-pkg ")]
    dep = max(versions, key=lambda version: tuple(map(int, version.split("."))))
    dep_row = entry(dep_index, "soso-pkg", dep)
    mirror = OUT / "catalog/soso"
    dest = mirror / "soso-pkg" / dep
    shutil.copytree(local / "soso-pkg" / dep, dest)
    check_package(dest, dep_row)
    (mirror / "indice.txt").write_text("SOSOPKG indice v1\n" + " ".join(dep_row) + "\n")
    # Keep only the pinned SAL entry so soso-pkg cannot select a newer release.
    index.write_text("SOSOPKG indice v1\n" + " ".join(row) + "\n")
    env = os.environ.copy()
    env["SAL_SDK"] = str(ROOT / "target/sal/sdk")
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], cwd=ROOT, text=True).strip()
    env["SAL_LD"] = str(pathlib.Path(sysroot) / "lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld")
    compiler = ROOT / "target/sal" / f"v{VERSION}" / "sal"
    threads = OUT / "threads"
    threads.mkdir()
    for name in ("spawn_join_sum", "mutex_counter", "semaphore_workers", "channel_producer",
                 "parallel_sum_halves", "parallel_moves_strings"):
        src = SOURCE / "tests/lang/threads" / (name + ".sal")
        subprocess.run([str(compiler), "build", str(src), "--target", "soso",
                        "-o", str(threads / name)], cwd=SOURCE, env=env, check=True)
        if name in ("spawn_join_sum", "parallel_moves_strings"):
            shutil.copy2(src, threads / src.name)
    subprocess.run(["python3", str(ROOT / "scripts/sal-elf.py"),
                    *[str(p) for p in threads.iterdir() if p.suffix != ".sal"]], check=True)

if __name__ == "__main__":
    main()
