#!/usr/bin/env bash
# Isolated Nehalem freestanding SDK. Never install or overwrite the normal SDK.
set -euo pipefail
export LC_ALL=C
repo=$(cd "$(dirname "$0")/.." && pwd -P)
if [[ $# != 1 || ! "$1" =~ ^[a-zA-Z0-9_-]{1,64}$ ]]; then
    echo "uso: scripts/sal-sdk-legacy.sh NAME (fresh target/sal-legacy/NAME)" >&2
    exit 2
fi
sal=$(cd "${SOSO_SAL_SOURCE:-$repo/../sal}" && pwd -P)
for part in sal_runtime.c kernels.c soso/format.c soso/memory.c sal_runtime.h; do
    test -f "$sal/runtime/$part"
done
# No aliases into the modern SDK or its cargo target.
base="$repo/target/sal-legacy"
for dir in "$repo/target" "$base"; do
    if [[ -L "$dir" ]]; then
        echo "legacy SDK: refusing symlink output parent: $dir" >&2
        exit 2
    fi
    mkdir -p -- "$dir"
done
out="$base/$1"
umask 077
mkdir -- "$out" # must be new; no reuse even after failed builds
mkdir -- "$out/sdk"
sdk="$out/sdk"
cc="${SAL_HOST_CC:-clang}"
lld=$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld
test -x "$lld"
# A private target-dir and explicit Rust flags prevent inheriting -cpu native.
(
    cd "$repo/user"
    unset RUSTFLAGS CARGO_BUILD_RUSTFLAGS CARGO_TARGET_X86_64_SOSO_USER_LEGACY_RUSTFLAGS
    export CARGO_ENCODED_RUSTFLAGS=$'-C\x1flink-arg=-Tlink.ld\x1f-C\x1frelocation-model=static'
    cargo build --release --locked -p sal-runtime \
        --target "$repo/user/x86_64-soso-user-legacy.json" --target-dir "$out/cargo"
)
flags=(--target=x86_64-unknown-none-elf -DSAL_SOSO -ffreestanding -fno-builtin
       -fno-stack-protector -mno-red-zone -ffunction-sections -fdata-sections -O2
       -march=nehalem -mno-avx -mno-avx2 -mno-fma -mno-f16c -mno-rdrnd -mno-rdseed
       -mno-bmi -mno-bmi2 -mno-avx512f -mno-aes)
for part in sal_runtime kernels soso/format soso/memory; do
    "$cc" "${flags[@]}" -c "$sal/runtime/$part.c" -o "$sdk/${part##*/}.o"
done
"$lld" -flavor gnu -r "$sdk/sal_runtime.o" "$sdk/format.o" "$sdk/memory.o" -o "$sdk/runtime.o"
cp "$out/cargo/x86_64-soso-user-legacy/release/libsal_runtime.a" "$sdk/libsal-soso.a"
cp "$repo/user/link.ld" "$sdk/link.ld"
cp "$sal/runtime/sal_runtime.h" "$sdk/sal_runtime.h"
cp "$repo/user/x86_64-soso-user-legacy.json" "$sdk/cpu-target.json"
# Check the actual object format before declaring the isolated SDK built.
for obj in runtime.o kernels.o; do
    readelf -h "$sdk/$obj" | grep -Eq 'Machine:.*Advanced Micro Devices X86-64'
    readelf -h "$sdk/$obj" | grep -Eq 'Type:.*REL'
done
# Verify archive members have the same object format, not a host library.
readelf -h "$sdk/libsal-soso.a" > "$out/archive-headers.txt"
grep -Eq 'Machine:.*Advanced Micro Devices X86-64' "$out/archive-headers.txt"
if grep 'Machine:' "$out/archive-headers.txt" | grep -qv 'Advanced Micro Devices X86-64'; then
    echo "legacy SDK: unexpected archive member architecture" >&2
    exit 1
fi
(
    cd "$sdk"
    echo 'sal-soso-sdk=1'
    echo 'cpu-profile=legacy-nehalem'
    echo 'status=build-only-not-boot-certified'
    if [ -f "$sal/ORIGEN-SAL" ]; then
        cat "$sal/ORIGEN-SAL"
    else
        git -C "$sal" rev-parse HEAD
    fi
    sha256sum runtime.o kernels.o libsal-soso.a link.ld sal_runtime.h cpu-target.json
) > "$out/manifest.tmp"
mv "$out/manifest.tmp" "$sdk/manifest.txt"
(cd "$sdk" && grep -E '^[0-9a-f]{64}  ' manifest.txt | sha256sum --strict -c -)
printf 'legacy SDK built (not installable/certified): %s\n' "$sdk"
