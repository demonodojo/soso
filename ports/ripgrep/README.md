# ripgrep para soso

ripgrep 14.1.1 compila con la std de soso; sólo hace falta `soso.patch`
(heurística de stdin: en soso, «no es terminal» basta para leerlo).

```sh
git clone --depth 1 --branch 14.1.1 https://github.com/BurntSushi/ripgrep.git target/ports/ripgrep
git -C target/ports/ripgrep apply "$PWD/ports/ripgrep/soso.patch"
scripts/port-rust.sh target/ports/ripgrep/Cargo.toml
cp target/ports/out/ripgrep/x86_64-unknown-soso/release/rg rootfs/bin/rg
```

No pases `strip` al binario: mueve las cabeceras de sección fuera de lo
cargado y `rg` muere al arrancar (ver `scripts/port-rust.sh`).

Comprobado en QEMU (2026-12-02): mismos resultados que `rg` del host en
`-c`, `--files`, `-t rust -w`, `-i`, `-U`, `-j1`/`-j8`, y lectura por tubería.
