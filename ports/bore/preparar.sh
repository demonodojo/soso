#!/usr/bin/env bash
# Deja en target/ports/src/bore-cli-0.6.0 una copia de bore-cli que compila
# para soso con el tokio parcheado (ports/tokio). Uso: ports/bore/preparar.sh
# y después scripts/port-rust.sh target/ports/src/bore-cli-0.6.0/Cargo.toml
set -euo pipefail
RAIZ="$(cd "$(dirname "$0")/../.." && pwd)"
DESTINO="$RAIZ/target/ports/src"
REGISTRO="${CARGO_HOME:-$HOME/.cargo}/registry/src"
"$RAIZ/ports/tokio/preparar.sh"
DESCARGA="$RAIZ/target/ports/descarga-bore"
mkdir -p "$DESCARGA/src"
cat > "$DESCARGA/Cargo.toml" <<'TOML'
[package]
name = "descarga-bore"
version = "0.0.0"
edition = "2021"
[dependencies]
bore-cli = "=0.6.0"
[workspace]
TOML
echo 'fn main() {}' > "$DESCARGA/src/main.rs"
(cd "$DESCARGA" && cargo fetch -q)
origen=$(ls -d "$REGISTRO"/*/bore-cli-0.6.0 | head -1)
rm -rf "${DESTINO:?}/bore-cli-0.6.0"
cp -r "$origen" "$DESTINO/bore-cli-0.6.0"
# El Cargo.lock publicado (2023) fija tokio 1.28 y un clap que arrastra
# rustix/errno, que no saben de soso: se resuelve de nuevo.
rm -f "$DESTINO/bore-cli-0.6.0/Cargo.lock"
if [[ -s "$RAIZ/ports/bore/soso.patch" ]]; then
  patch -d "$DESTINO/bore-cli-0.6.0" -p1 --quiet < "$RAIZ/ports/bore/soso.patch"
fi
cat >> "$DESTINO/bore-cli-0.6.0/Cargo.toml" <<'TOML'

[workspace]

[patch.crates-io]
mio = { path = "../mio-1.2.5" }
tokio = { path = "../tokio-1.54.1" }
TOML
echo "preparar: bore-cli-0.6.0 → $DESTINO/bore-cli-0.6.0"
