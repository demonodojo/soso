#!/usr/bin/env bash
# Copia mio y tokio del registro de cargo a target/ports/src/ y les aplica los
# parches de soso. Las pruebas (ports/pruebas/tokio-net) los usan con
# [patch.crates-io]. Uso: ports/tokio/preparar.sh
set -euo pipefail
RAIZ="$(cd "$(dirname "$0")/../.." && pwd)"
DESTINO="$RAIZ/target/ports/src"
REGISTRO="${CARGO_HOME:-$HOME/.cargo}/registry/src"
mkdir -p "$DESTINO"
# Que cargo descargue las fuentes si aún no están: desde un manifiesto aparte,
# porque el de la prueba apunta (con [patch]) a las copias que aún no existen.
DESCARGA="$RAIZ/target/ports/descarga-tokio"
mkdir -p "$DESCARGA/src"
cat > "$DESCARGA/Cargo.toml" <<'TOML'
[package]
name = "descarga-tokio"
version = "0.0.0"
edition = "2021"
[dependencies]
mio = { version = "=1.2.5", features = ["os-poll", "net"] }
tokio = { version = "=1.54.1", features = ["full"] }
[workspace]
TOML
echo 'fn main() {}' > "$DESCARGA/src/main.rs"
(cd "$DESCARGA" && cargo fetch -q)
for crate in mio-1.2.5 tokio-1.54.1; do
  origen=$(ls -d "$REGISTRO"/*/"$crate" | head -1)
  rm -rf "${DESTINO:?}/$crate"
  cp -r "$origen" "$DESTINO/$crate"
  nombre=${crate%-*}
  parche="$RAIZ/ports/tokio/$nombre.patch"
  if [[ -s "$parche" ]]; then
    patch -d "$DESTINO/$crate" -p1 --quiet < "$parche"
  fi
  echo "preparar: $crate → $DESTINO/$crate"
done
