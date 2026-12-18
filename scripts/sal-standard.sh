#!/usr/bin/env bash
# Build the actual SAL linter, not the Linux Rust launcher.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
source_dir=$(realpath "${SOSO_SAL_SOURCE:-$repo/../sal}")
out=$(realpath -m "${SOSO_SAL_OUT:-$repo/target/sal}")
host=$(realpath "${1:?host sal compiler}")
lld=$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld
mkdir -p "$out/native"
test -s "$out/sdk/manifest.txt"
(cd "$source_dir" && SAL_LD="$lld" SAL_SDK="$out/sdk" "$host" build standard/main.sal --target soso -o "$out/native/standard")
python3 "$repo/scripts/sal-elf.py" "$out/native/standard"
