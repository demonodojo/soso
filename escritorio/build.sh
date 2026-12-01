#!/bin/sh
# Compila el escritorio para soso.
#
#   ./build.sh [DIR_SALIDA]     por defecto target/soso
#
# Deja en DIR_SALIDA: soso-wm, soso-comp, soso-files, soso-mono, demo-cliente
# y gprim-prueba.
#
# Necesita un checkout de soso con `cargo xtask sal-build` hecho, en $SOSO.
# Por defecto es el directorio padre si es soso, y si no ../soso. De ahí salen:
#   - el compilador de Sal de config/sal-version;
#   - el SDK (target/sal/sdk);
#   - el enlazador (rust-lld del toolchain de soso).
# SAL, SAL_SDK y SAL_LD sustituyen cada uno.
set -e
cd "$(dirname "$0")"
aqui="$(pwd)"
if [ -z "$SOSO" ]; then
    if [ -f ../config/sal-version ]; then SOSO=..; else SOSO=../../soso; fi
fi
SOSO="$(cd "$SOSO" && pwd)"
if [ -z "$SAL" ]; then
    v=$(sed -n 's/^sal=//p' "$SOSO/config/sal-version")
    SAL="$SOSO/target/sal/v$v/sal"
fi
SAL_SDK="${SAL_SDK:-$SOSO/target/sal/sdk}"
SAL_LD="${SAL_LD:-$(cd "$SOSO" && rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld}"
out="${1:-target/soso}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
for f in "$SAL" "$SAL_LD"; do
    [ -x "$f" ] || { echo "build.sh: falta $f (cargo xtask sal-build en soso)" >&2; exit 1; }
done
[ -d "$SAL_SDK" ] || { echo "build.sh: falta el SDK $SAL_SDK (cargo xtask sal-build en soso)" >&2; exit 1; }
for app in soso-wm soso-comp gprim-prueba demo-cliente soso-mono soso-files; do
    SAL_SDK="$SAL_SDK" SAL_LD="$SAL_LD" \
        "$SAL" build "$aqui/src/$app.sal" --target soso -o "$out/$app"
done
