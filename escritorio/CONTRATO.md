# Escritorio de soso: frontera con el sistema

El escritorio es el gestor de ventanas (`soso-wm`), el compositor
(`soso-comp`) y sus aplicaciones Sal (`soso-files`, `soso-mono`,
`demo-cliente`, `gprim-prueba`). Comparten `proto.sal`, `superficie.sal` y
`soso.sal`, así que son una sola unidad.

Vive en `escritorio/` con forma de repositorio propio, para poder separarlo
cuando su ritmo lo pida (ver «Separarlo»). Este documento dice qué toma de soso
y qué le da, y qué prueba vigila cada cosa.

```text
escritorio/
  CONTRATO.md   este documento
  build.sh      compila los binarios para soso
  src/          fuentes Sal
  tests/        pruebas de host (*.sal) y probar_host.py
```

## Compilar y probar

```sh
escritorio/build.sh [DIR]                   # binarios para soso en DIR (target/soso)
python3 escritorio/tests/probar_host.py     # pruebas de host (Linux)
cargo test -p soso-wm-proto                 # contrato con soso (desde soso)
```

Las dos primeras necesitan un checkout de soso con `cargo xtask sal-build`
hecho, en `$SOSO`. Por defecto es el directorio padre si es soso, y si no
`../soso`. De ahí salen:
- el compilador de Sal fijado en `config/sal-version`;
- el SDK `target/sal/sdk`;
- el enlazador;
- las fuentes de letra que leen las pruebas.

Dentro de soso, `cargo xtask sal-build` llama a `build.sh` con su compilador y
deja los binarios en `target/sal/` (de ahí a `rootfs/bin/`). `cargo xtask check`
pasa las pruebas de host.

## Lo que el escritorio toma de soso

| Qué | Lado del escritorio | Lado de soso | Lo vigila |
|---|---|---|---|
| Syscalls | `fn sys_*` de `src/soso.sal` | `crates/soso-abi` | `contrato_escritorio.rs::syscalls`: además, una syscall nueva en `soso.sal` sin pareja falla |
| Comandos de GPU (`GSCEN`, `GPRIM`, `GFRAM`, `GPRES`/`GNVD`, `GUPRC`) | `src/comp_*_layout.sal`, `src/escena.sal` | `crates/soso-wm-proto/src/{gscen,gprim,gfram,gpres,guprc,nvdisp}.rs`, que lee `kernel/src/drivers/gpu.rs` | `contrato_escritorio.rs::comandos_gpu_del_kernel` |
| Cobertura de las esquinas en GPU | `rr_cov16` en `src/superficie.sal` | `lxdde/ports/nouveau/gprim.cu` | `tools/gpu-prim/validar.py` (0 píxeles distintos); luego `tools/gpu-prim/cubin.py` regenera el SASS |
| Letra | `/lib/fonts/DejaVuSans{,Mono}.ttf`, `spleen-*.psf2` | `rootfs/lib/fonts/` (también las usa `soso-web`) | `tests/ttf.sal` |
| Programas que lanza | `/bin/sosh`, `/bin/fondo`, `/bin/bateria`, `/var/paquetes/soso-web/…` | userspace Rust de soso y paquete `soso-web` | `cargo xtask test` |
| Comportamiento del kernel | dueño del framebuffer, `fb_keepalive` (5 s), Ctrl-C sólo al dueño (`FB_SIGINT`), Ctrl+Alt+Retroceso, `SYS_ESPERAR` (sin él, vuelve al tick fijo) | `kernel/` | `cargo xtask test` (fases `soso-wm`) |

Los números de syscall y la `ABI_VERSION` son de soso. El escritorio no puede
subirlos ni renumerarlos. Una syscall nueva entra primero en soso, y el
escritorio la usa cuando la versión de soso que la trae está publicada.

## Lo que soso toma del escritorio

| Qué | Lado del escritorio | Lado de soso | Lo vigila |
|---|---|---|---|
| Protocolo cliente ↔ WM (TCP `127.0.0.1:7430`, mensajes de 32 B) | `src/proto.sal` | `crates/soso-wm-proto` (`op`, `WM_PORT`, `VERSION`) y `user/libsoso/src/ventana.rs` (cliente de `soso-web`) | `contrato_escritorio.rs::{protocolo_cliente_wm, cliente_libsoso}` y `cargo test -p soso-wm-proto` (offsets) |
| Protocolo WM ↔ compositor (`:7432`) | `src/comp_proto.sal` | `soso_wm_proto::comp` | `contrato_escritorio.rs::protocolo_wm_compositor` |
| Binarios en la imagen | `build.sh` | `cargo xtask sal-build` → `rootfs/bin/` | `cargo xtask check` |
| Paquete `soso-wm` (`soso-wm` + `soso-mono`, `destino=sistema`) | — | `xtask/src/pkg_pack.rs` | compilación |
| Pruebas en QEMU (`soso-wm --prueba`, `--prueba-layout`, `--prueba-web`, `--fotograma`, `--prueba-mono`, `--prueba-lanzar`) | `src/soso-wm.sal` | `xtask/src/test.rs` | `cargo xtask test` |
| Fuentes en la imagen (`/usr/share/sal/escritorio`) | `src/*.sal` | `xtask/src/sal.rs` | — |

### Versión del protocolo

`HOLA` lleva la versión en el offset 4: `proto_version()` en Sal y
`soso_wm_proto::VERSION` en Rust. Hoy es 1.

- **Sólo sube con un cambio incompatible**: un campo que cambia de sitio o de
  significado, o un op que desaparece.
- **Añadir no la sube.** Se puede añadir un op o un campo en bytes que antes
  iban a 0. Los dos lados ignoran los ops que no conocen, y un 0 en un campo
  nuevo quiere decir «como antes».
- **El WM cierra a un cliente de otra versión** y lo anota en el registro
  (`soso-wm: cliente con otra versión del protocolo`). Así un cliente viejo
  no se queda leyendo basura.

Subir la versión obliga a sacar a la vez el WM y los clientes: `soso-web`
(libsoso) y las aplicaciones Sal de aquí.

## Separarlo

Cuando un cambio típico del escritorio deje de tocar el kernel o
`soso-wm-proto`:

1. `git subtree split --prefix=escritorio -b escritorio` y empujar esa rama
   como repositorio nuevo, que conserva la historia de `escritorio/`. La
   historia anterior al movimiento a `escritorio/` sigue en soso, en
   `user/sal/escritorio` y `tests/sal/escritorio`.
2. En el repositorio nuevo, un workflow como el de salvi:
   - saca soso al lado;
   - ejecuta `cargo xtask sal-build`, `build.sh` y `probar_host.py`;
   - publica el paquete `soso-wm` en su propio catálogo, que añade a
     `soso-pkg` como un origen más, igual que salvi.
3. En soso:
   - `cargo xtask sal-build` toma el escritorio de un checkout (o de una
     versión publicada, como Sal) en vez de `escritorio/`;
   - `contrato_escritorio.rs` lo encuentra con `SOSO_ESCRITORIO`;
   - `pkg_pack` deja de empaquetar `soso-wm`.
