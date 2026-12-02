#!/usr/bin/env bash
# Compila en cruzado, desde el host, un proyecto cargo cualquiera para soso con
# la std de soso (misma receta que sal-native.sh). Uso:
#   scripts/port-rust.sh RUTA/Cargo.toml [argumentos de cargo build…]
# Deja los ELF en target/ports/out/<target-dir>/x86_64-unknown-soso/release/.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
manifest=$(realpath "$1"); shift
vendor=${SOSO_RUST_VENDOR:-"$HOME/.cache/soso-rust-vendor"}
host="$vendor/build-soso/x86_64-unknown-linux-gnu"
rustc="$host/ci-rustc-sysroot/bin/rustc"
syslib="$host/stage2/lib/rustlib/x86_64-unknown-soso"
out="$repo/target/ports/out"
nombre=$(basename "$(dirname "$manifest")")
mkdir -p "$out/sysroot/lib/rustlib"
ln -sfn "$syslib" "$out/sysroot/lib/rustlib/x86_64-unknown-soso"
[ -x "$rustc" ] && ls "$syslib"/lib/libstd-*.rlib >/dev/null 2>&1 || {
    echo 'Falta la toolchain Rust de soso: docs/SELF-HOSTING.md' >&2; exit 1; }
[ -f "$out/unwind-abort.o" ] ||
    clang -ffreestanding -c "$repo/tools/sal-llc/unwind-abort.c" -o "$out/unwind-abort.o"
export RUST_TARGET_PATH="$vendor"
# Las proc macros y los build.rs se compilan para Linux; el resto, para soso.
# Sin debuginfo desde el principio: NO uses `strip` después. La std de soso lee
# las cabeceras de sección desde la imagen cargada (wild las deja tras las de
# programa); strip/objcopy las mueven al final del fichero, fuera de lo que se
# carga, y el binario muere con un page fault en `soso_entry_from_kernel`.
CARGO_PROFILE_RELEASE_DEBUG=0 RUSTC="$rustc" CARGO_TARGET_DIR="$out/$nombre" \
 CARGO_TARGET_X86_64_UNKNOWN_SOSO_RUSTFLAGS="-Zunstable-options --sysroot=$out/sysroot -C linker=$repo/scripts/sal-rust-linker.sh -C panic=abort -C link-arg=-static -C link-arg=$out/unwind-abort.o ${SOSO_PORT_RUSTFLAGS:-}" \
 cargo build --manifest-path "$manifest" --target x86_64-unknown-soso --release "$@"
# Comprueba que cada ELF producido conserva las cabeceras de sección dentro del
# primer segmento cargable.
for elf in $(find "$out/$nombre/x86_64-unknown-soso/release" -maxdepth 1 -type f -perm -u+x); do
    shoff=$(readelf -hW "$elf" | awk -F: '/(Start of section headers|encabezados de sección)/{print $2+0}')
    fin=$(readelf -lW "$elf" | awk '$1=="LOAD"{print strtonum($5); exit}')
    if [ "$shoff" -ge "$fin" ]; then
        echo "ERROR: $elf tiene las cabeceras de sección fuera de lo cargado ($shoff ≥ $fin)" >&2
        exit 1
    fi
    printf '%s: %s bytes\n' "$elf" "$(stat -c %s "$elf")"
done
