---
name: soso-dev
description: >-
  Build, run, test and debug the soso bare-metal OS in QEMU — cargo xtask,
  mkfs, SSH access, serial console, gdb and integration tests. Use when
  starting soso, compiling the kernel or userspace, running QEMU, connecting
  by SSH, troubleshooting boot/network, reading SOSOLOG.TXT or the hwscan
  report SOSODRV.TXT from the live USB (udisksctl on ESP p1; `cargo xtask sosolog` needs sudo/TTY),
  `cargo xtask check`, `cargo xtask hw-matrix`, running cargo xtask test, or
  tracking soso plan tasks that are not automejora. OpenCode / Txx / SI-*:
  skill soso-self-improvement.
---

# soso — Development workflow

Minimalist Rust OS (x86_64 bare-metal) running in QEMU q35. Monousuario.

## SosoFS v12 A1: estabilización (2026-12-19)

El alcance A1 está congelado en el PR #246. El objetivo es usar la raíz
instalada v12 en la ROG conservando su uso habitual, no completar todas las
funcionalidades de v12. A partir de ahora sólo se admiten correcciones de
regresión, seguridad, arranque, compatibilidad imprescindible, durabilidad,
migración/recuperación y pruebas de aceptación. No ampliar GPU, reclaim de
modelos, OTA (A2), contenedores (B), instalador directo ni resize por iniciativa
propia. OTA permanece deshabilitada en A1. No activar v12 por defecto.

Ejecutar el CI completo sin [skip ci] ni ocultar fallos; registrar la revisión,
resultados y logs. A1 exige arranque UEFI instalado, shell/SSH, lectura/escritura
y persistencia, DAC, aplicaciones habituales, escritorio básico si se utiliza,
modelos existentes y aislamiento de otras particiones. QEMU no certifica
hardware: antes de migrar, comprobar la geometría real, copia completa
verificada (GPT/ESP/root/modelos), restauración en medio desechable y arranque
de la release frontera. Nunca escribir el disco activo ni aceptar un fallo
como autorización para formatear. Plan: docs/PLAN-SOSOFS-V12-ROG.md.

## Ejecutar y seguir tareas de un plan

Para planes, subplanes Txx y peticiones de estado, leer el procedimiento común
de [identificación y seguimiento](../soso-architecture/references/planes.md).
Antes de ejecutar comandos de una ficha, comprobar sus dependencias, entradas
y que el comando ya existe o se crea en esa entrega.

Registrar plan/ID, base, perfil, comandos, exit codes y evidencia. Actualizar
catálogo, ficha e índice cuando cambia el estado; mantener resumen durable y
próximo paso, además de logs en `target/`. Una prueba host o QEMU no cierra una
validación física. Al terminar una sesión con trabajo pendiente, dejar el
punto exacto de reanudación; no volver a ejecutar pruebas vigentes sin motivo.

Automejora (Txx, SI-*, OpenCode, `soso-improve`): skill
**[`soso-self-improvement`](../soso-self-improvement/SKILL.md)**. No arrancar
esa ruta desde aquí.

Escritorio: skill **`soso-wm`** (WM Sal, `:7430`) y **`soso-comp`** (compositor, `:7432`).
`cargo xtask sal-build` (`soso-wm`, `soso-comp`, `demo-cliente`); pruebas guest
`soso-wm --prueba` / `--prueba-web` / `--prueba-layout` (sin `&` en sosh; `--prueba` debe imprimir `soso-wm: prueba OK`; `--prueba-layout` debe imprimir `soso-wm: prueba-layout OK`). Host:
`cargo xtask check` (incluye `escritorio/tests/probar_host.py`).

Guía operativa: [`docs/GUIA-OPERATIVA.md`](../../docs/GUIA-OPERATIVA.md).
Estado y matriz hardware: [`docs/ESTADO.md`](../../docs/ESTADO.md), [`docs/HW-MATRIX.md`](../../docs/HW-MATRIX.md).

## Requirements

- **rustup** with nightly from `rust-toolchain.toml` (bootloader 0.11 needs `-Zbuild-std`)
- **qemu-system-x86_64** (`sudo apt install qemu-system-x86`)
- **OpenSSH client** + **ssh-keygen** (for SSH tests and access)

## Commands (from repo root)

| Command | Action |
|---------|--------|
| `cargo xtask build` | Compile kernel → `target/soso-bios.img` |
| `cargo xtask build-legacy-jitter-probe target/DIRECTORIO_NUEVO` | Genera sonda BIOS aislada de Jitter RNG; no habilita entropía del kernel ni monta discos. Estado y validación: `docs/PLAN-LEGACY-HARDWARE.md` |
| `cargo xtask test-legacy-jitter-boot target/DIRECTORIO_NUEVO` | Prueba el kernel legacy con semilla Jitter solo en QEMU, incluyendo rechazo con fallo inyectado; no habilita hardware físico. |
| `cargo xtask check` | Pre-commit/CI: host tests, builds, iwl/GSP hostchecks, hw-matrix parser |
| `cargo xtask memcheck [pkg…]` | Mismos tests de host que `check` con ASan+LSan (`x86_64-unknown-linux-gnuasan`); sin args incluye `-p xtask`. Opt-in, no CI |
| `SOSO_HEAP_DEBUG=1 cargo xtask build` | Kernel: sonda `talc` al arranque y `heap audit` en kshell; userspace: redzones en el allocator + `libsoso::heap_audit()` en `init test`. Opt-in, no CI |
| `cargo xtask build --drivers qemu` | Kernel mínimo (virtio-blk + virtio-net) |
| `cargo xtask fit-drivers target/SOSODRV.TXT` | Reempaqueta kernel según informe hwscan |
| `cargo xtask driver-add <git-url>` | Clona port lxdde externo a `lxdde/ports-extern/` |
| `cargo xtask run` | Build + launch QEMU (serial on stdio) |
| `cargo xtask gdb` | Frozen at boot; `gdb -ex 'target remote :1234'` |
| `cargo xtask mkfs` | Force-regenerate sosofs data image from `rootfs/` |
| `cargo xtask test` | Full integration: sosofs, boot, TCP, SSH, soso-llm, halt |
| `cargo xtask sal-build` | Compila el escritorio y las utilidades Sal con la **versión publicada** de `config/sal-version` (la baja a `target/sal/v<X.Y.Z>/`: compilador Linux, `runtime/`+`std/` de la etiqueta, compilador nativo del paquete `sal`). Nunca usa `../sal`; `SOSO_SAL_SOURCE=<checkout>` es el modo desarrollo de Sal. Subir de versión = cambiar `config/sal-version` |
| `cargo xtask test -- --guest sys --only socker` | Pruebas de contenedores en QEMU. El paso `socker: ciclo de vida de red` comprueba la retirada y reutilización de alias y subredes. |
| `python3 scripts/test-socker-udp-forward.py` | C9: host→QEMU/slirp→`--publicar-udp`; usa las imágenes generadas por la suite guest de socker. |
| `cargo xtask test -- --guest sys --only 'socker: compose'` | C11–C17. Volúmenes, ejemplo instalado, reconexión SSH, reinicio, salud, DNS y aislamiento, variables y ejecución en el contenedor. |
| `socker compose -f /share/socker/socker-compose.yml config` (en sosh) | C12. Muestra los servicios del [ejemplo de Compose](../../../MANUAL-USUARIO.md#socker-compose-c12) sin arrancarlos. |
| `cargo xtask test-sal` | Banco offline Sal en QEMU aislado: compilar desde fuentes, ejecutar y recompilar. Guía y estado en `docs/PLAN-SAL.md` |
| `cargo xtask bench-llm` | Medir tok/s decode (modelo `bench`, SMP configurable) |
| `cargo xtask package-usb` | Artefactos clásicos (UEFI + data + models separados) |
| `cargo xtask package-usb-live` | Imagen live GPT única (`soso-live.img`, modelo demo **qwen27-iq3**, Qwen3.6-27B UD-IQ3_XXS; ver `docs/L5c-on-box.md`) |
| `cargo xtask flash-usb-live /dev/sdX --yes` | Mide el stick, empaqueta **qwen27-iq3** (Qwen3.6-27B UD-IQ3_XXS), graba live y estira p3. p4 `SOSOINSTALL` (FAT) va en la imagen tras el rootfs para que Linux la monte. `SOSO_LIVE_OFFLINE=1`: sin HF; ese modelo ya convertido. `SOSO_LIVE_AUTO_MODEL=1`: escalera por tamaño del stick. **`--skip-models`**: solo ESP+rootfs (bucle diario); **`--only kernel|rootfs`**. **El agente no puede ejecutarlo:** sudo pide contraseña y no hay TTY; deja el comando al usuario (skill **soso-live**). |
| `cargo xtask sosolog [/dev/sdX]` | Monta la ESP, imprime `SOSOLOG.TXT` y desmonta. **Pide sudo/TTY:** el agente no lo lanza; usa `udisksctl` (skill **soso-live**) |
| `cargo xtask sosolog --drv [/dev/sdX]` | Igual con `SOSODRV.TXT` (hwscan). Mismo límite de sudo; el agente lee el fichero montando p1 con udisks |
| `cargo xtask test-install` | Instalación nativa de punta a punta: 3 arranques OVMF (instalar por SSH → GPT del destino → `Boot####` del shim → arrancar solo del NVMe). Necesita `ovmf` y `sgdisk`; `SOSO_MODELS_SIZE=256M` para que sea rápido |
| `cargo xtask test-update` | OTA E2E OVMF: apply, corte simulado + recovery, manifiesto inválido |
| `cargo xtask test-resize` | B1: host + grow/recovery QEMU live (`drv-live-disk`, tiny 256 MiB; no uses el preset `qemu`) |
| `cargo xtask hw-matrix show` | Matriz validación hardware (A8); `init`, `collect`, `record-boot` |
| `./scripts/l6-a8-collect.sh` | Recoger boot/bench en placa → `docs/hw-matrix.json`. Tras SOSOLOG de placa: `parse-logs` a `gb205-dgpu` y `ax211-wifi`; no `--boot-ok` ni etapas `ok` sin sosh / `UCODE_ALIVE_NTFY` / GSP RPC. |
| `cargo xtask release [--bump [patch|minor|major]] [--publish]` | Empaqueta en `target/release-soso/v<VERSION>/`. `--bump` sube y commitea `VERSION` (patch por defecto). `--publish` empuja `HEAD` y crea la GitHub Release en ese commit. El agente lo lanza con la skill **`soso-release`** o `/publicar-release` |
| `cargo xtask fetch-hf` | Descargar GGUF de Hugging Face, convertir a `.som` y preparar `SOSO_MODELS_DIR` |
| `cargo xtask fetch-whisper` | Descargar `ggml-tiny.bin` (curl reanudable) y convertir a `target/whisper-tiny-model` |
| `cargo xtask convert-gguf` | Convert GGUF → `.som` layout (denso o MoE Mixtral, host tool) |
| `cargo run -p mkmodel-soso -- --moe target/tiny-moe-model` | Generar modelo sintético MoE (4 expertos, top-2) |
| `cargo run -p mkfs-sosomfs -- dir1 dir2 imagen.img --size 8G` | Empaquetar varios modelos en una imagen sosomfs |
| `cargo xtask lx-build` | Compilar `liblxdde.a` (drivers Linux portados) |
| `cargo xtask lx-build nouveau` | Compilar solo el port nouveau/nvkm (GPU, L6/G5 GO en GB205) |
| `cargo xtask lx-build iwlwifi` | Compilar driver Intel AX211/AX200 (WiFi + mac80211 mínimo) |
| `./scripts/l6-iwl-fw-hostcheck.sh` | Parser TLV iwlwifi vs ucode del rootfs (sin NIC) |
| `./scripts/l6-rog-red-watch.sh` | Vigía ping/SSH al ROG (estabilidad WiFi + GPU) |
| `./scripts/l6-rog-red-hw-run.sh` | Recoger SOSOLOG/kernel.log tras campaña ROG |
| `./scripts/l6-wifi-vfio-test.sh` | Passthrough VFIO WiFi AX211 a QEMU (prueba ALIVE) |
| `cargo xtask test-distributed-llm` | Humo LLM repartido (2–3 QEMU multicast); `-auto` `--splits auto`; `-serve` `serve --cluster` + HTTP (health, models, chat) |
| `cargo xtask install-disk /dev/nvmeXn1 --yes` | Dual-boot desde Linux: escribe live + entrada GRUB |
| `cargo xtask sosomfs-check` | Comprobar imagen/árbol sosomfs en host |
| `cargo xtask g1-check` | Checklist host G1 (IOMMU/VFIO, firmware, BAR0) |
| `cargo xtask g3-check` | Checklist bring-up GSP (firmware, módulos, fases) |
| `./scripts/l6-pack-firmware.sh` | Empaquetar firmware GSP gb205 (.zst→.bin) en rootfs |
| `./scripts/l6-g3-gsp-hostcheck.sh` | GSP hostcheck (~1 s, G4d–G4f encoders, sin GPU) |
| `./scripts/l6-g1-vfio-test.sh` | Ciclo VFIO completo (cap PCIe Gen3 antes; ver soso-gpu) |
| `./scripts/l6-h-start-cuda.sh` | L6-H nativo (requiere `llama-server` en PATH) |

**Exit QEMU:** `Ctrl-A X` (not Ctrl-C).

**Ventana gráfica (soso-wm):** por defecto `-display none`. Con sesión gráfica en el host:
`SOSO_QEMU_DISPLAY=gtk SOSO_QEMU_USB_TABLET=1 cargo xtask run` (paquete `qemu-system-gui`; alternativa `sdl`).
Debe imprimir `xtask: QEMU -display gtk`. El teclado del escritorio va a la ventana QEMU, no al SSH.
**F4** en sosh dispara dictado (`error mic 7` sin `SOSO_QEMU_AUDIO=1`).

> **GPU / L6 (NVIDIA nouveau/GSP):** G1→G5 **GO** en GB205 — skill **`soso-gpu`**.
> **WiFi Intel:** AX211/AX200, hostcheck y VFIO — skill **`soso-wifi`**.
> **Live USB / install / OTA:** particiones, ESP, shim — skill **`soso-live`**.
> **L6-H (CUDA en host):** `docs/L6-H-cuda-hybrid.md` — `--cuda-host 10.0.2.2:11400`.

## Daily dev (GPU stays on host NVIDIA driver)

No VFIO needed for hostcheck, build, QEMU boot, or L6-H:

```sh
./scripts/l6-g3-gsp-hostcheck.sh
SOSO_LXDDE=1 SOSO_LXDDE_MODE=nouveau cargo xtask lx-build nouveau
SOSO_LXDDE=1 SOSO_LXDDE_MODE=nouveau cargo xtask build
SOSO_LXDDE=1 SOSO_LXDDE_MODE=nouveau cargo xtask run
# L6-H: see docs/L6-H-cuda-hybrid.md (Docker llama-server + cuda-proxy)
```

QEMU without passthrough shows `nvidia: sin GPU NVIDIA en PCI` — expected.

## WiFi (Intel AX211/AX200, hardware real)

```sh
# Live USB ya incluye nouveau+iwlwifi; el usuario flashea (el agente no:
# sudo pide contraseña y no hay TTY). Compila y deja este comando:
cargo xtask flash-usb-live /dev/sdX --yes --only kernel
# Primer flash completo / sin tocar modelos:
# cargo xtask flash-usb-live /dev/sdX --yes --skip-models
# WiFi: edita SOSOWIFI.TXT en ESP p1 o /etc/wifi.conf antes de flashear
# SSH en placa: ssh -i target/soso_test_key soso@<ip>  (puerto 22)
TMPDIR=target/iwl-hostcheck ./scripts/l6-iwl-fw-hostcheck.sh   # si /tmp lleno
./scripts/l6-iwl-fw-hostcheck.sh          # parser TLV, sin hardware
sudo ./scripts/l6-wifi-vfio-test.sh       # VFIO AX211 en QEMU
# ROG AX200: ./scripts/l6-rog-red-watch.sh <IP> target/rog-red-YYYY-MM-DD
```

Config: `SOSOWIFI.TXT` (ESP) o `/etc/wifi.conf` (`ssid=`, `psk=`). Firmware en `rootfs/lib/firmware/iwlwifi-so-a0-gf-a0-*` (AX211) y `iwlwifi-cc-a0-*.ucode` (AX200).
sosh: `wifi scan`, `wifi status`, `wifi connect <ssid> [psk]`.
Kshell: `wifi scan`, `wifi status`, `wifi connect <ssid> [psk]`, `hwscan` (informe PCI completo → serie y `SOSODRV.TXT` en live; lee la foto cacheada del bus, no lo reenumera).

## Perfiles de drivers (`SOSO_DRIVERS` / `--drivers`)

| Preset | Features kernel | Uso |
|--------|-----------------|-----|
| `all` (default) | `drv-all` | Desarrollo y `cargo xtask test` |
| `qemu` | virtio-blk, virtio-net | Imagen mínima QEMU |
| `live-usb` | virtio + **e1000e** + **rtl8169** + nvme + usb + live-disk + nouveau + iwlwifi | Pendrive live (ethernet Intel/Realtek + GPU + WiFi) |

Tras arrancar en hardware, `hwscan` lista **todos** los dispositivos PCI —con
driver o sin él— y destaca al final los controladores de red que nadie reclama:

```
hwscan: 8 dispositivos PCI, 3 con driver conocido
drv: 00:04.0 1af4:1000 virtio-net compilado clase 02:00:00 ethernet
drv: 00:1f.0 8086:2918 sin-driver desconocido clase 06:01:00 puente
hwscan: RED SIN DRIVER 00:1f.6 8086:15fc (ethernet)
```

Sale por serie en cada arranque y, en live, a `SOSODRV.TXT` (el agente lo lee
montando p1 con `udisksctl`; skill **soso-live**). En host: `cargo xtask fit-drivers
/media/.../SOSODRV.TXT` (o `--esp /dev/sdX1`) regenera el kernel con los drivers
necesarios. Si tu NIC sale como `sin-driver`, ese `VVVV:DDDD` es lo que decide si
basta con ampliar la lista de IDs de `drivers/registry.rs` (el `e1000e` nativo
sólo cubre `8086:10d3/100e/10f5/10a4`, las tarjetas de QEMU; `rtl8169` cubre
Realtek `10ec:8168/8161/8162/8167/8136`) o hay que portar uno.

Ports lxdde externos: repo con `source.list` (+ opcional `driver.toml`,
`firmware/`). `cargo xtask driver-add <url>` los registra en
`drivers-extern.toml` y `lx-build all` los incluye.

## Log del USB live (ESP p1)

`SOSOLOG.TXT` / `SOSODRV.TXT` están en la **ESP (partición 1, FAT)**. Linux no
la monta sola (oculta las EFI); el volumen que sí aparece es p4 `SOSOINSTALL`,
que **no** tiene el log.

**Agente:** no lances `cargo xtask sosolog` (pide `sudo mount`, no hay TTY).
Monta p1 con udisks, lee, desmonta — receta completa en skill **soso-live**
(sección *ESP en el host*):

```sh
lsblk -o NAME,SIZE,TYPE,FSTYPE,LABEL,PARTTYPENAME,RM   # p1 vfat/EFI, RM=1; no p4
findmnt -n -o TARGET /dev/sda1                          # ¿ya montada?
udisksctl mount -b /dev/sda1 --no-user-interaction
ESP=$(findmnt -n -o TARGET /dev/sda1)
cat "$ESP/SOSOLOG.TXT"
cat "$ESP/SOSODRV.TXT"
udisksctl unmount -b /dev/sda1 --no-user-interaction
```

**Usuario** (tiene TTY): `cargo xtask sosolog [--drv] [/dev/sdX]`. Pide sudo
solo para `mount`/`umount`; no `sudo cargo` (root no tiene rustup).
Implementación: `xtask/src/sosolog.rs`. El kernel vuelca el ring cada ~2 s
(`drivers/fatlog.rs`) sobre el hueco pre-creado en `package-usb-live`.

## What `run` does

1. Compiles userspace (`user/`) and copies ELFs to `rootfs/bin/`
2. Runs `mkfs-soso` on `rootfs/` → data disk image (empaquetado compacto; QEMU
   amplía sparse a `SOSO_ROOTFS_SIZE`, default 32 GiB, y sosofs crece al montar)
3. Generates models disk (`target/soso-models.img`) with synthetic **tiny** (denso) and **tiny-moe** (MoE Mixtral-style) models
4. Injects SSH keys into the image:
   - Authorized key: `~/.ssh/id_ed25519.pub` if present, else `target/soso_test_key`
   - Host key: persistent seed in `rootfs/etc/ssh_host_key`
5. Launches QEMU: q35, `-cpu max` (RDRAND for sunset crypto), **2 GiB RAM**,
   virtio-blk×2 + virtio-net

## Access while running

```sh
# Serial console: same terminal as cargo xtask run (sosh prompt $)

# SSH (another terminal) — -tt for tty interactiva
ssh -tt -i target/soso_test_key -p 2222 soso@localhost

# TCP echo test
nc localhost 7777
```

Port forwards (host → guest): **2222→22** (SSH), **7777→7** (echo).

Guest IP: **10.0.2.15** (DHCP; fallback estático en QEMU slirp). En el guest: `ip`.

## Bancos de QEMU: filtros, inyección y trampas

- `cargo xtask test-update [filtro]` corre **una sola fase** (10 en total:
  `aplicar version vuelta ajeno recuperacion cadena confirmacion respaldo roto
  manifiesto`). Un ciclo completo son ~40 min; depurar a esa vuelta no es
  depurar. Detalle en la skill [`soso-update`](../soso-update/SKILL.md).
- **Inyectar averías**: `xtask/src/sosofs_img.rs` monta y escribe el **sosofs
  dentro de una imagen** (estropear un respaldo, forzar un estado del diario);
  `xtask/src/fat32_write.rs` hace lo propio con la ESP (crear, borrar,
  sobrescribir huecos). No son utilidades de usuario: existen para fabricar
  estados que en la vida real produce un corte de corriente.
- **Cada arranque de QEMU, en su bloque**: el guardián `Matar` del anterior
  tiene que caer antes de lanzar el siguiente, o los dos QEMU se pelean por la
  imagen y el segundo muere **sin escribir un byte** en su log de serie. El
  síntoma («no apareció "sosh —"») parece regresión del arranque.
- **`test-install` fija `bootindex`**: con el destino ya instalado y su
  `Boot####` en la NVRAM, el firmware arranca de él. Como las imágenes son
  clones, sus GUID coinciden y el despiste no se ve en el log.
- **Marcadores de fin de sesión SSH**: esperar «apagando» es flaky (lo imprime
  el kernel por la serie). Usar algo que imprima la propia sesión.
- **`cargo xtask build` no compila el userspace entero** (`soso-update` se le
  escapa): para verificar userspace hay que empaquetar (`package-usb-live`).
- **Artefactos del banco dentro de `rootfs/`**: `test-update` fabrica releases
  en `rootfs/var/actualiza-*`; se limpian al terminar, y el pack las excluye por
  prefijo. Si vuelven a colarse, inflan cualquier imagen posterior.

## Testing

```sh
# Host: automejora (T01 base reproducible, T02 banco de casos).
# `cargo xtask check` ya las ejecuta con el resto de tests host.
cargo test -p soso-improve-core -p soso-improve

# Host-only sosofs crash-safety
cargo test -q -p sosofs --features std

# Host: sosomfs import atómico (grow, crash sin commit, catálogo)
cargo test -q -p sosomfs --features std

# Host: soso-http (Range header; sin red real)
cargo test -q -p soso-http

# Host: parser HTML/reflow de soso-web (sin red)
cargo test -q -p soso-web-core

# Host: Forja (HTTP fragmentado, cuerpo >4 KiB, binario, 400/401/500/503, timeout)
cargo test -q -p soso-forja-server -- --test-threads=1

# Host: parser hw-matrix (fixtures negativos B5)
cargo test -q -p xtask hw_matrix::

# Host: resize + caché GPT (B1/B6; lookup no relee la tabla)
cargo test -q -p soso-resize-core

# Host: soso-llm-core (planificador, kv KIVI/H2O, attn sparse, PLD, MoE, Qwen Gated/GDN), sosomodel, convert-gguf
cargo test -q -p soso-llm-core --features std -p sosomodel -p convert-gguf
# Subconjuntos útiles tras tocar inferencia:
#   cargo test -p soso-llm-core --features std -- plan:: kv:: attn:: moe::
#   cargo test -p soso-llm-core --features std --test arch_ext
#   cargo test -p soso-llm-core --features std --test asr
#   cargo test -p soso-audio --features std
#   cargo test -p gguf2som --features std -- convierte_gguf_qwen35 convierte_gguf_qwen3 convierte_gguf_qwen2
# Hostrun MoE sintético:
#   cargo run -q --release -p mkmodel-soso -- --moe target/tiny-moe-model
#   cargo run --release -p soso-llm-core --features std --example hostrun -- target/tiny-moe-model @bos 4

# End-to-end (host tests ∥ build user/kernel, luego 4 shards QEMU en paralelo)
cargo xtask test
# La suite debe quedar en verde (stdin/SSH aislado por sesión desde A1).
# Shard sys incluye «fd 3: redirección y comando log» (`3>`, `log`, sello pid=)
# y `echo … | grep askd` (stdin sin `-`; VEOF tty = Ctrl-D, `tty_tomar`).
# Ante regresiones: target/test-{llm-dense,llm-moe,sys,reclaim}-serial.log

# Pre-commit / CI equivalente:
cargo xtask check
# CI: host-and-build + qemu-sys (init) + qemu-shards (4 shards TCG) en cada PR/push. e2e-live: workflow_dispatch o cron lunes.

# QEMU: auto `-accel kvm` si /dev/kvm legible; forzar TCG para comparar:
SOSO_QEMU_ACCEL=tcg cargo xtask test

# Paralelismo QEMU (default 4 con KVM, 2 en TCG; 1 = secuencial para depurar)
SOSO_TEST_JOBS=1 cargo xtask test

# LLM distribuido (serial temprano, OVMF por instancia, copias *-uefi.img):
pkill -f qemu-system-x86_64 2>/dev/null || true
cargo xtask test-distributed-llm
cargo xtask test-distributed-llm-3
cargo xtask test-distributed-llm-auto
cargo xtask test-distributed-llm-serve   # slirp; host :9901 → nodo worker

# USB/xHCI: 4 escenarios en paralelo (mismo SOSO_TEST_JOBS, imágenes copiadas)
cargo xtask test-usb

# OTA recovery (host, sin QEMU):
cargo test -p soso-update-core --features std --tests
cargo test -p soso-log-core --features std   # rings, rotación y fallos de FS (U1)
cargo test -p espfat-core --features std     # localizar y borrar en la ESP (U2)

# Firmware de la suite: UEFI por defecto desde 2026-09-16 (SOSO_FIRMWARE=bios
# para el camino viejo). La imagen BIOS deja de arrancar por encima de ~31 MB
# de kernel y el síntoma es el log de serie a CERO bytes, que parece una
# regresión del arranque: comprueba el tamaño del kernel antes de bisecar.

# Matriz hardware A8 (tras arranque en placa con SOSOLOG/SOSODRV):
# El agente SÍ actualiza docs/hw-matrix.json (no pide sudo). No marques
# etapas `ok` a mano ni uses --boot-ok si no llegó a sosh.
# Esta placa: GPU gb205-dgpu 10de:2f18, WiFi ax211-wifi 8086:7f70.
cargo xtask hw-matrix parse-logs --id gb205-dgpu --sosolog SOSOLOG.TXT --sosodrv SOSODRV.TXT
cargo xtask hw-matrix parse-logs --id ax211-wifi --sosolog SOSOLOG.TXT --sosodrv SOSODRV.TXT
# ./scripts/l6-a8-collect.sh --id gb205-dgpu --pci 10de:2f18   # collect + parse si hay USB
# cargo xtask hw-matrix record-boot --id gb205-dgpu            # solo si sosh; 3 seguidos = aceptación
cargo xtask hw-matrix show
# ALIVE `ok` solo con UCODE_ALIVE_NTFY. `timeout ALIVE` / GSP=fallo → fail, no ok.

# Logs por shard: target/test-{llm-dense,llm-moe,sys,reclaim}-serial.log
# Imágenes copiadas: target/test-{shard}-{bios,data,models}.img
# `cargo xtask run` y `bench-llm` siguen en puertos 2222/7777

# Los shards NO son intercambiables: cada uno existe por su configuración.
#   llm-dense  -smp 2   único sitio donde `ThreadPool` crea workers (`ncpu-1`);
#                       con 1 core ese código no se ejecuta. Incluye el paso
#                       «sigue viva tras dos pools de hilos».
#   reclaim    -m 96M   presión de memoria (`RECLAIM_MEM` en xtask/src/test.rs).
#                       Súbela si el bootloader falla con FrameAllocationFailed
#                       —el kernel ha crecido—, pero lo justo: con 72M la
#                       inferencia muere a media generación de forma inestable.
#   llm-dense             ask residente (carga una vez, reconexión SSH sin recargar)
#   sys                 syscalls, pipes, SSH, `ask` (texto literal) y halt.

# Decode tok/s con modelo sintético bench (default SMP=1,4 mem=8G)
cargo xtask bench-llm
SOSO_BENCH_SMP=1,8 SOSO_BENCH_MAX=8 cargo xtask bench-llm

# L6-H: cuda-proxy (host; tests mockean HTTP)
cargo test -p cuda-proxy
cargo build -p cuda-proxy --release --target-dir target
```

User rule for this project: **mock HTTP and Celery calls in tests** (soso has no Celery; applies if adding HTTP client tests).

## Modelos en la GPU del host (CUDA, `SOSO_CUDA=1`)

Backend CUDA **del host** (no el del guest): `crates/soso-llm-api/src/cuda.rs` y `cuda/capa/`, vía libcuda por `dlopen` (sin SDK en el host). Pesos residentes en VRAM (losas de 256 MiB: `cuMemAlloc` redondea a 2 MiB), capa entera en GPU con KV residente para **Gemma 4** (`gemma_capa`) y **MoE tipo Qwen3/Mellum** (`moe_capa`, `crates/soso-llm-core/src/moe_gpu.rs`: gate/up Q4_K, down Q8_0, sin bias ni expertos compartidos; si no encaja vuelve a CPU).

```sh
scripts/build-cuda-ptx.sh                      # OBLIGATORIO tras tocar lxdde/ports/nouveau/*.cu (usa Docker nvcc; el host no tiene nvcc)
SOSO_CUDA=1 HILOS=16 serve_host --model-dir DIR --profile perfil.json --port N   # SOSO_LLM_API_KEY en el entorno
cargo test -p soso-llm-api --features std --release --test cuda_matvec --test cuda_capa   # paridad de kernels (se saltan sin GPU)
# paridad y velocidad con el modelo real (mismos ids en CPU y GPU, y N pasos de decode):
DECODIFICAR=300 HILOS=16 SOSO_CUDA=1 target/release/examples/logits_ids DIR 1,2,3,… --top 3
```

- Perfil por etapas: `SOSO_CUDA_PERFIL=1` (eventos sin sync; resta dos longitudes de `DECODIFICAR` para aislar el decode). Desactivar grafos: `SOSO_CUDA_GRAFOS=0`; atención antigua: `SOSO_CUDA_ATT_VIEJA=1`; expertos sin agrupar: `SOSO_CUDA_SIN_GRUPOS=1`.
- **Si recompilas el `.cu` y no el PTX, el binario lleva los kernels viejos** y los grafos reutilizados dan logits erróneos que parecen un fallo de captura.
- Un solo proceso con la GPU (~9–10 GB para Mellum en 12 GB): no cargues el modelo en una prueba mientras corre un servidor de campaña (OOM o `error CUDA 2`).
- **No ejecutes `cargo fmt`** sobre estos crates: el repo no está formateado (edición 2024) y toca decenas de archivos ajenos.
- Gemma en GPU: prefill por bloques de 32 con **tensor cores** (`gemm_q4_0_tc`, `SOSO_CUDA_SIN_TC=1` lo apaga) y atención por trozos de KV (`ga_split_*`); sin ellos el prefill de Gemma era ~49 tok/s, con ellos ~350–390. El decode de Gemma (~31 tok/s) es de ancho de banda y no cambió.
- Medido (RTX 5070 Ti Laptop, ~470 GB/s reales): Mellum decode ~170 tok/s y prefill ~435 tok/s; CPU 10,7 y 13. Gemma: decode ~31, prefill ~350. Los decodes varían ±20 % entre ejecuciones: compara A/B en la misma ventana.
- **Modelos MoE que no caben en VRAM (flujo de expertos):** el plan decide cuántas capas llevan los expertos residentes y el resto los trae a un pool con LRU (`cuda: plan MoE: …` en el log). `SOSO_CUDA_RESIDENTES=N` fuerza el número (para probar el flujo con un modelo que sí cabe). Va tan rápido como lea el modelo de la caché de páginas: **necesita ≥ ~14 GB de RAM libre** para el 30B; con el escritorio cargado cae a ~1 GB/s. **Un servidor así junto a Chrome/Cursor llegó a provocar que el OOM killer matara Cursor: ciérralos antes.**
- La referencia en CPU de Gemma sólo es viable con contextos cortos (12–40 tokens) si hay poca RAM libre. Detalle y qué optimizaciones sí/no sirvieron: memoria `soso-mellum-gpu-capa-moe`.

## Debugging

- Serial output is the primary console.
- `cargo xtask gdb` + remote GDB on `:1234`.
- Kernel-shell (`soso>`) is emergency fallback when userspace exits cleanly.
- QEMU uses `-no-reboot`; page faults in ring 3 kill the process, not the kernel.

### Se ha colgado: ¿dónde? (monitor de QEMU)

Lo primero ante un cuelgue, antes de teorizar. Lanza QEMU con un monitor Unix y
pregúntale dónde está cada core:

```sh
# OJO: ruta corta, el socket UNIX tiene tope de 108 bytes (el scratchpad no cabe)
qemu-system-x86_64 … -monitor unix:/tmp/soso-mon.sock,server,nowait
```

```python
# info registers -a → un RIP por vCPU
s = socket.socket(socket.AF_UNIX); s.connect("/tmp/soso-mon.sock")
s.sendall(b"info registers -a\n")
```

| RIP | Dónde | Cómo resolverlo |
|-----|-------|-----------------|
| `0x4xxxxx` | userspace (ELF en 0x400000) | `objdump -d target/user/x86_64-soso-user/release/<bin>` |
| `0x100000xxxxx` | kernel (PIE en 0x10000000000) | `addr2line -f -C -e target/kernel/x86_64-soso/debug/kernel <rip - 0x10000000000>` |

Sano en reposo = todos en `enable_and_hlt`. Todos en el mismo RIP de usuario =
bucle de spin (así se cazó la fuga de workers de `ThreadPool`, 2026-08-16).

### Teclado PS/2 de verdad, sin pantalla

El banco entra siempre por SSH, así que **el camino teclado→tty no se ejercita
nunca** y ahí se escondieron dos cuelgues de placa. Se puede inyectar scancodes
reales (con su IRQ 1) por el mismo monitor:

```
sendkey a          # y spc, ret, minus, slash, dot…
```

Mapa por defecto **es** (ISO español); en QEMU con teclado US usa `kbd us` en la
kernel-shell. La consola GOP decodifica UTF-8 (una celda por carácter).

Para reproducir el arranque live entero (rootfs por USB BOT, que es donde hay
contención de `HOSTS`), levanta QEMU a mano con la imagen live como
`usb-storage` sobre `qemu-xhci` y `-smp 8`; el `-drive` de `soso-bios.img` sigue
siendo el de arranque. Ver `xtask/src/test_install.rs` para el patrón de
argumentos.

## Skills layout

El directorio real es `.claude/skills/`; `.cursor/skills` y `.agents/skills` son
**enlaces simbólicos** a él, y así están guardados en git (modo `120000`). No
hay nada que sincronizar: se edita una vez. Lo que sí hay que cuidar es **no
romper los enlaces** escribiendo un directorio encima; `file .cursor/skills` lo
dice en un segundo. (En otro checkout donde fueran copias de verdad, comparar y
sincronizar sólo lo cambiado.)

Tras cada etapa de un `/loop`: actualizar seguimiento del plan y el skill de
dominio (`soso-architecture`, `soso-gpu`, `soso-wifi`, `soso-live`,
`soso-update`, `soso-self-improvement`), este skill si hay tests/comandos nuevos, y `MANUAL-USUARIO.md`
si el usuario ve strings o comportamiento distinto (skill `soso-user-manual`).

## Common issues

| Symptom | Fix |
|---------|-----|
| SSH permission denied | Use `-i target/soso_test_key` or ensure `~/.ssh/id_ed25519.pub` existed before build |
| Connection refused :2222 | Wait for `sosh — escribe 'help'`; or prior QEMU still running → `pkill qemu-system-x86` |
| Teclado muerto tras la primera tecla (placa) | Algo del camino IRQ 1 toma un `lock()` o imprime; ver «Candados y contexto de interrupción» en `soso-architecture` |
| Teclas no coinciden (QWERTY vs ñ/¿) | Mapa por defecto **es**; `kbd us` en kernel-shell para teclado americano/QEMU |
| La máquina se arrastra tras usar `soso-llm`/`ask` | En askd el `ThreadPool` se suelta tras cada respuesta (`drop_pool`); si giran al 100 %, revisar `pool.rs` (deben dormir en futex entre matvecs) |
| `ask` no arranca / imprime usage de `soso-llm` | El crt0 debe pasar a `main()` solo `argv[1..]` del blob SOSA; si llega `/bin/soso-llm askd`, askd no reconoce el subcomando. Ver `user/libsoso/src/lib.rs` |
| Fecha 1970 / `soso-hf` «reloj no utilizable» | RTC CMOS: Status B bit 2 = BCD vs binario (no siglo); century en reg `0x32`. Ver `kernel/src/arch/rtc.rs`; test `cargo test -p xtask rtc_decode` |
| `voz` / `soso-voz dictar` falla | Comprobar `tiny-asr` en `/models`; `soso-voz vozd` en `:7421`; test host: `cargo test -p soso-llm-core --features std --test asr` |
| Micrófono en QEMU | `SOSO_QEMU_AUDIO=1 cargo xtask run` (Intel HDA); sin flag el shard `sys` usa `--wav` determinista |
| `ask hola` con Mixtral se queda en puntos | Sin pool de VRAM (`pool VRAM=no`) Mixtral va a CPU. No está colgado; minutos/token. `ask :modelo tiny` o esperar. Tras reflashear, un punto por capa (el texto llega después; trazas en `log`) |
| Trazas de `ask` mezcladas con la respuesta | Deben ir por fd 3 (`logln!`). En pantalla: `ask: modelo …`, puntos de espera, texto. Diagnóstico: `log`, `log \| grep askd` o `/var/log/aplicaciones.log` |
| `cat`/`grep`/`hexdump` piden `-` o se cuelgan en stdin | Kernel VEOF (`tty_tomar`, Ctrl-D = `0x04`, no llega a userspace). Coreutils leen stdin sin args. Live: kernel **y** rootfs, no `--only kernel` |
| `rm` deja el directorio («directorio no vacío») | Hace falta `-r` (también `-R` / `--recursive`). No borra `/` ni `..` si resuelve a la raíz. El `rm` de `soso>` no tiene `-r` |
| `Could not set up host forwarding rule tcp::2222` | Puerto ocupado; `pkill qemu-system-x86` y relanzar |
| SSH output desalineada | Kernel debe enviar CRLF en `ssh::tx_push` (tty cruda) |
| SSH no reconecta tras cerrar sesión | Kernel debe hacer `reset_socket` en CloseWait/TimeWait; Ctrl-C interrumpe comandos, no cierra la sesión con `ssh -tt` |
| Kernel GPF al conectar SSH | Revisar alineación de pila en `timer_isr` antes de `net::poll` |
| Redirección `> file` no crea fichero | `vfs::create_file` debe delegar a sosofs (no stub) |
| RDRAND / crypto errors | QEMU must use `-cpu max` (xtask sets this) |
| Stale disk content | `cargo xtask mkfs` then re-run |
| `cuda-proxy`: binary not found | `cargo build -p cuda-proxy --release --target-dir target` |
| L6-H: connection refused :11400 | Start cuda-proxy; llama-server must answer `/health` on :8080 |
| L6-H: no tok/s from soso | Host is `10.0.2.2` from QEMU guest; model name must match loaded GGUF |
| `soso-llm`: shapes del index no casan (`ffn_norm: falta`, etc.) | Modelo `.som` obsoleto: `cargo run -p convert-gguf -- --check <dir>`; `cargo xtask fetch-hf …` reconvierte si falla; borrar el dir y reconvertir desde caché HF |
| `GSP=fallo` / `pool VRAM=no` en GA107 | Bring-up Ampere: FWSEC-FRTS (VBIOS PROM 0x300000) + booter_load + `GSP_INIT_DONE`; `./scripts/l6-fwsec-hostcheck.sh` en host; ver **`soso-gpu`**. Reflashear o `soso-update aplicar --local` tras Ethernet vivo |
| WiFi sin ALIVE / «ALIVE degradado» | Hostcheck `./scripts/l6-iwl-fw-hostcheck.sh`; VFIO exige `UCODE_ALIVE_NTFY` real — **`soso-wifi`** |
| `SOSOUPD.TXT` / `SOSOKRN.BIN` duplicados en ESP | Pass 1 reserva huecos; pass 2 reutiliza la misma entrada FAT (no duplica). Regenerar con `cargo xtask package-usb-live` |
| OTA kernel atascado tras corte | `SOSOKRN.MET` + backup en `SOSOKRN.BIN`; reflashear si la ESP no tiene `.MET` (live < 0.2.2) — **`soso-live`** |
| No se ve `SOSOLOG.TXT` en el USB | Está en la ESP (p1), no en p4. Agente: `udisksctl mount -b /dev/sdX1` (**soso-live**). Usuario: `cargo xtask sosolog` |
| El live se queda en bucle «no encuentra la red» | `net::poll()` resondeaba el bus entero por vuelta al no haber NIC. Ya está: `try_attach` va limitada a 1/s y las sondas cachean. Si vuelve a pasar, mira qué `println!` se repite antes de teorizar |
| La suite se cuelga (QEMU vivo, log de serie parado hace minutos) | `kill <pid>` de ese QEMU concreto; el arnés recoge y sigue. Suele ser el shard `llm-dense` |
| Un cambio en el arranque cuelga un shard minutos después | ¿Has metido un `pci::enumerate()` post-init? Reescribe los BAR de dispositivos vivos. Usa `pci::devices()` (ver `soso-architecture`) |

## Self-hosting (ruta A)

| Comando | Acción |
|---------|--------|
| `cargo run -p soso-forja-server` | Servidor host en `:8740` (sync/build remoto; `SOSO_FORJA_RELEASE=hola-std` para la demo B3) |
| `soso-forja all --host 10.0.2.2` | Guest: sync + build; ELF (`hola-std`) → `apply` a `/bin/hola-std`; release completo → `soso-update` + halt |
| `soso-forja local` | Plan de unidades en `/src/soso/forja-unit-graph.txt` |
| `cargo test -p sosofs --features std` | sosofs host-first (rename, roundtrip) |
| `docs/SELF-HOSTING.md` | Hitos 0–4 y verificación |

Tras cambiar el formato sosofs (`SOSOFS11`), regenerar imagen: `cargo xtask mkfs`.
