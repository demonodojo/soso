# Self-hosting de soso — ruta A

El port de **Sal** tiene su propio [plan y guía](PLAN-SAL.md): compilador Rust,
LLVM y SDK para compilar utilidades Sal dentro de soso sin Forja ni red.

## Hito 0 — Bucle remoto ✓

Tres caminos distintos (no mezclarlos):

| Comando | Qué hace |
|---------|----------|
| `soso-forja local` | Planifica unidades por hash (`/var/forja-cache`); **no** compila. |
| `soso-forja build-local` / `all-local` | Copia artefactos ya hechos en `/var/forja-out` y opcionalmente `soso-update`. |
| `soso-forja sync\|build\|all --host IP` | Sube fuentes al servidor host (`soso-forja-server`); el build corre en un árbol aislado (`target/forja-work`). Un HTTP 4xx/5xx no se anuncia como éxito; un fallo de `aplicar` no hace `halt`. |
| `soso-forja pull\|bucle --host IP` | Baja la release **ya construida en el host** a staging y, `bucle`, la arma y reinicia. |

`soso-forja all --host 10.0.2.2 --token …` + revert del shim. Token: `SOSO_FORJA_TOKEN` (Bearer en POST y GET); obligatorio si `SOSO_FORJA_BIND` no es loopback (`127.0.0.1`/`::1`/`localhost`). Cliente: `--token`. `SOSO_FORJA_RELEASE=hola-std` compila solo ese binario y entrega el ELF como pack con `X-Forja-Build-Id`. Demo B3: `soso-forja write-hola --msg …` + `all --host 10.0.2.2 --token …` aplica `/bin/hola-std` sin halt (`cargo xtask test -- --guest sys --only forja`).

### Bucle por red (sin USB ni imagen)

Cuando el cambio está en el kernel y el host ya sabe compilarlo, el viaje no
tiene por qué pasar por `cargo xtask mkfs` ni por flashear un USB:

```bash
# host
cargo xtask lx-build && cargo xtask release      # deja target/release-soso/v<VER>/
cd target/release-soso/v<VER> && python3 -m http.server 8000 --bind 0.0.0.0

# placa (SSH)
soso-forja pull  --host 192.168.68.119 --port 8000          # primera vez, con --pack
soso-forja bucle --host 192.168.68.119 --port 8000          # cada vuelta
```

`pull` escribe `/manifest.txt` y `/kernel-x86_64` en `/var/actualiza-prueba` y,
sólo la primera vez o con `--pack`, el `rootfs.pack`: son cientos de MB y en un
bucle de kernel cambia como mucho una entrada pequeña. Por eso el cuerpo se
vuelca a disco según llega —no se carga en un `Vec`— y `pull` avisa cada 8 MiB.

`bucle` es `pull` + `soso-update aplicar --local --forzar` + reinicio. Tiene que
**reiniciar**: `aplicar` sólo arma la pareja y la aplica el kernel en el arranque
siguiente, así que un `halt` dejaría la placa apagada hasta que alguien pulsara
el botón. `--forzar` es por el bucle mismo: sin cambio de día ni de versión,
`decidir` no puede saber cuál de los dos builds es más nuevo. Lo que no cambia
no se reescribe — los pendientes salen de comparar tamaños y sha256 con lo
instalado, no de `--forzar`.

El primer `soso-forja` con `pull` tiene que llegar por OTA normal (una release
publicada), porque la placa no lo tiene todavía.

### El recibo: qué liga las fuentes con el artefacto

`manifest.txt` **es un recibo versionado** (T36), no una etiqueta. El servidor
lo emite junto a los artefactos y el cliente lo verifica **antes** de escribir
nada en `/var/actualiza-prueba`, porque de ahí se aplica.

```
forja-recibo=2
build-id=<16 hex del sha256 del manifiesto de fuentes>
source-manifest-sha256=<sha256 completo del manifiesto aceptado en /sync>
source-files=<cuántos ficheros>
perfil=<cargo-xtask-release|hola-std|fake-ok|fake-fail>
comando=<el comando literal del build>
herramienta=rustc <lo que responde `rustc --version`>
herramienta=cargo <lo que responde `cargo --version`>
artefacto=rootfs.pack sha256=<hex> bytes=<n>
artefacto=kernel-x86_64 sha256=<hex> bytes=<n>
```

`comando` y `herramienta` **describen, no acreditan**: el cliente no tiene
contra qué compararlos, así que no los verifica. Están para que una diagnosis
posterior sepa con qué se construyó — es el límite que T36 se dejó escrito y
T38 cerró. Los perfiles de prueba dicen `comando=(ninguno: perfil de prueba)`
en vez de inventarse uno plausible.

La versión **1 sigue valiendo** para el cliente: lo que verifica no cambió, y
rechazar un recibo conocido sólo por ser más viejo dejaría fuera a un servidor
que dice lo mismo de lo que sí se comprueba.

`sync` guarda en `/var/forja-cache/ultimo-sync.txt` el `build-id` y el hash de
las fuentes **que envió**, y `build` rechaza el pack si el recibo habla de otro
build o de otras fuentes, si falta un campo, o si los bytes descargados no
tienen el sha256 que el recibo declara. Un rechazo no deja nada escrito.

Dos cosas que el cliente ya no acepta: construir sin un `sync` previo en esa
máquina (no hay contra qué comparar), y un servidor que no emita recibo — se
dice con un error, no se interpreta a medias.

Del lado del servidor, `POST /build` devuelve **409** si no hubo `sync`, y
**500** si el build no dejó un recibo con el `build-id` de esa petición: lo que
quedara en el directorio de release es de otra, y servirlo sería entregar un
artefacto viejo como si fuera el pedido.

## Hito 1 — ABI ✓

Syscalls 70–82, `SpawnIo` argv/envp, ELF perezoso + PT_TLS, `SOSOFS11`.

## Hito 2 — soso-std

- [`crates/soso-std`](../crates/soso-std): `fs`, `io`, `net`, `pipe`, `process`, `sync`, `thread`, `time`, `env`
- [`user/hola-std`](../user/hola-std), [`user/soso-std-test`](../user/soso-std-test)
- `init test` ejecuta humo de `hola-std`, `soso-std-test`, `soso-forja local`, `soso-rustc --version`
- PAL: [`config/rust-soso/`](../config/rust-soso/) + [`scripts/soso-rust-bootstrap.sh`](../scripts/soso-rust-bootstrap.sh)
- **`cargo xtask rust-bootstrap`** / **`rust-build-std`**: parches + `./x.py build library/std`
- **`crates/soso-rt`**: ABI syscalls para libstd
- **`cargo xtask sync-src`**: copia fuentes editables a `/src/soso` en la imagen (PACK_SKIP)
- Pendiente: fork real de `rust-lang/rust`, `mkfs-soso` nativo en guest
- **`/bin/soso-test-sosofs`**: tests rename/truncate/O_EXCL vía VFS (equivalente guest de `cargo test -p sosofs rename`)

## Hito 3 — Toolchain

- **`soso-forja local`**: cache incremental por hash (`/var/forja-cache`)
- **`soso-forja build-local`**: copia `/var/forja-out/*` → staging OTA
- **`soso-forja all-local`**: build-local + `soso-update aplicar --local`
- **`cargo xtask forja-out`**: host → `rootfs/var/forja-out/` tras `release`
- **`soso-update --channel dev`**: URL canal desarrollo (`UPD_CHANNEL_DEV`)
- **`SYS_GETENV` (83)**: entorno por proceso; herencia en spawn; `PATH`/`HOME` en init
- **`spawn_io_ex`**: argv/envp desde userspace (libsoso)
- [`tools/sosoas`](../tools/sosoas): GAS `.byte` → ELF64 ET_REL
- Carga dinámica (el stub `dl.rs` se retiró en T69; libstd no lo declara)
- [`tools/wild-soso`](../tools/wild-soso): passthrough a `wild`
- **`/bin/soso-rustc`**: stub guest (`--version`, comprueba sysroot)
- Canal OTA **`dev`**: `UPD_CHANNEL_DEV` en `soso-update-core`
- Pendiente: rustc cruzado, relocations en dlopen, iced-x86 completo, sysroot en `/usr/lib/rustlib/`

## Hito 4 — Cierre

- **`soso-git status|log|diff|commit`**: hashes de `/src/soso` (puente hasta gix)
- **`soso-forja build-local` + `install`**: bucle OTA local
- Pendiente: gix + push HTTPS, tests host nativos completos en guest

## Verificación

```sh
cargo test -p sosoas
cargo test -p sosofs --features std
cargo test -p soso-forja-server
cd user && cargo build --release
cargo xtask build
cargo xtask sync-src
cargo xtask release && cargo xtask forja-out && cargo xtask mkfs
# imagen de datos: 32 GiB por defecto (`SOSO_ROOTFS_SIZE=64G` para más espacio)
# guest: /bin/init test
# bucle local: soso-forja all-local  (tras forja-out en imagen)
```
