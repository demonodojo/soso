# L5c — Bring-up en placa (on-box)

Arranque **live desde USB** sin modificar el Linux del disco interno, o **dual-boot**
con un segundo disco dedicado.

## Resumen

| Componente | Estado |
|------------|--------|
| Imagen live GPT (`soso-live.img`) | `cargo xtask package-usb-live` |
| USB live + instalador (`install-soso.sh`) | `sudo env "PATH=$PATH" "HOME=$HOME" cargo xtask flash-usb-live /dev/sdX --yes` |
| Instalación desde soso live | `soso-install` (lista discos y pide cuál) / `soso-install <id|nombre> --yes` |
| Reparticionado del destino | `crates/gptdisk` — respaldo al final, p3 llena el disco, GUID nuevos |
| Entrada de arranque UEFI | La registra el shim en el arranque siguiente (`SOSOBOOT.TXT` → `Boot####`) |
| GRUB tras install live | Opcional: `install-soso.sh --grub-only /dev/nvmeXn1` desde Linux |
| Validación end-to-end del instalador | `cargo xtask test-install` (3 arranques OVMF) |
| Montaje part2/3 vía GPT (USB / NVMe) | `live_disk` en kernel |
| Validación QEMU | `SOSO_QEMU_LIVE=1 cargo xtask run` |
| USB BOT (mismo stick en placa) | Implementado — `live: GPT backend=Usb` |
| NVMe dedicado (dual-boot) | Implementado — `live: GPT backend=Nvme(0)` |
| NVMe interno con Linux | **No tocar** — usar otro disco o USB live |

## Dual-boot desde el propio soso (sin Linux)

El camino normal: se instala desde el live y la placa se queda con una entrada
de arranque propia. No se escribe un solo sector en el disco de Linux.

```bash
# arrancado desde el pendrive live:
soso-install             # enseña discos, uso y pide en cuál instalar
soso-install nvme1 --yes # o elige por nombre / id

# reiniciar CON el USB puesto → el shim registra Boot#### «soso»
# apagar, quitar el USB → «soso» en el menú de arranque de la placa
```

Detalles del reparticionado y de la petición de arranque en
`MANUAL-USUARIO.md` → «Instalar soso en un disco».

## Dual-boot desde Linux (segundo disco + GRUB)

Alternativa si prefieres que sea GRUB quien elija: instala con `soso-install`
desde el live y añade después la entrada desde Linux. Copiar el live al disco
desde Linux ya no sirve (su raíz v12 es sólo del pendrive).

```bash
lsblk   # identificar el disco, p. ej. /dev/nvme1n1 — NO /dev/nvme0n1

sudo env "PATH=$PATH" "HOME=$HOME" cargo xtask flash-usb-live /dev/sdX --yes   # flashear pendrive
# … Linux en marcha, USB conectado …
sudo /media/$USER/SOSOINSTALL/install-soso.sh --grub-only /dev/nvme1n1

# reiniciar → menú GRUB → "soso"
```

Layout del disco (igual que USB live):

1. **ESP** — kernel UEFI
2. **sosofs** — rootfs
3. **sosomfs** — modelos

GRUB de Linux hace chainload a `/EFI/BOOT/BOOTX64.EFI` en la ESP de ese disco.
El disco con Linux **no se modifica** (salvo el snippet `/etc/grub.d/41_soso`).

Desinstalar la entrada GRUB:

```bash
sudo rm /etc/grub.d/41_soso && sudo update-grub
```

Ver también [`MANUAL-USUARIO.md`](../MANUAL-USUARIO.md) (sección dual-boot).

## Modo live (recomendado para pruebas sin tocar discos)

Un solo pendrive con cuatro particiones:

1. **ESP** — kernel UEFI (~22 MiB)
2. **sosofs** — rootfs (~64 MiB)
4. **SOSOINSTALL** — FAT con `install-soso.sh` (64 MiB, tras el rootfs)
3. **sosomfs** — modelos (**TinyLlama 1.1B Chat** + `tiny` sintético, ~2 GiB por defecto)

Tras `cargo xtask flash-usb-live`, si el pendrive es más grande que la imagen,
**p4 `SOSOINSTALL`** (FAT, instalador Linux) va en la imagen tras el rootfs;
**p3 se estira** al sobrante del stick; al arrancar,
sosomfs hace **grow** del superbloque para usar ese espacio (import HF con
`soso-hf pull`).

El disco NVMe/SSD con Linux **no se toca**.

### Host — generar imagen

```bash
# Firmware Ampere (ga107 + ga102 fallback)
./scripts/l6-pack-firmware.sh

# Imagen live con perfil live-usb (nouveau + drv-gpu-nvidia + firmware Ampere y Blackwell)
cargo xtask package-usb-live          # qwen27-iq3 (Qwen3.6-27B UD-IQ3_XXS; sin medir pendrive)
# flashear (por defecto qwen27-iq3; p3 se estira al tamaño del stick):
sudo env "PATH=$PATH" "HOME=$HOME" cargo xtask flash-usb-live /dev/sdX --yes

ls -lh target/usb-live/
#   soso-live.img
#   FLASH-LIVE.txt
```

`package-usb-live` y `flash-usb-live` usan el perfil **`live-usb`** por defecto
(lxdde **nouveau + iwlwifi** + firmware ga107/ga102 y gb205). Override: `SOSO_DRIVERS=…`.

Para la **Steam Deck OLED** hay un perfil propio, `deck`: lxdde **ath11k**, sin
NVIDIA ni Intel WiFi (su firmware sólo engordaría la imagen) y con el de
WCN6855 empaquetado antes por `./scripts/l6-pack-ath11k-fw.sh`:

```bash
./scripts/l6-pack-ath11k-fw.sh
SOSO_DRIVERS=deck cargo xtask package-usb-live
```

**WiFi en placa:** el live arranca nouveau (GPU) e iwlwifi (AX211) a la vez.
Credenciales en `SOSOWIFI.TXT` (ESP, 4 KiB) o `/etc/wifi.conf`. Tras asociación,
DHCP y SSH en **:22** (no el 2222 de QEMU slirp).

```bash
# VFIO passthrough del AX211 a QEMU (requiere IOMMU + root):
sudo ./scripts/l6-wifi-vfio-test.sh
# Criterio GO: «firmware ALIVE (UCODE_ALIVE_NTFY)» — no «ALIVE degradado»
```

**Modelo demo** (descarga/convierte Q4_K_M si falta):

| Comando | Modelo |
|---------|--------|
| `package-usb-live` / `flash-usb-live` (default) | `qwen27-iq3` (Qwen3.6-27B UD-IQ3_XXS) |
| `SOSO_LIVE_AUTO_MODEL=1 flash-usb-live …` | escalera por tamaño del stick |
| `SOSO_LIVE_CAPACITY=32G …` | el mejor que quepa (p. ej. `qwen3.8-27b`) |

Con `SOSO_LIVE_AUTO_MODEL=1`, pendrive ≥32 GB → `qwen3.8-27b`; 16 GB → `mistral-7b`; 8 GB → `qwen2.5-coder-3b`.
Simular tamaño sin stick: `SOSO_LIVE_CAPACITY=16G cargo xtask package-usb-live`.
Sin descargas HF: `SOSO_LIVE_OFFLINE=1` — elige el mayor modelo ya en `target/*-model/` que quepa (al flashear mide el stick).
Override: `SOSO_MODELS_DIR=…`. En placa, `ask` o `soso-llm run <modelo> --prompt "hola" --max 32 --chat`.

**El modelo empaquetado tiene que ser v5 o `ask` contestará como si continuara un
texto**: la plantilla de chat va en el manifiesto, y los `.som` convertidos antes
del 2026-08-17 no la llevan. Se arregla reconvirtiendo desde el GGUF cacheado,
sin volver a descargar:

```bash
cargo run --release -p convert-gguf -- target/tinyllama-q4km.gguf target/tinyllama-model --name tinyllama
```

### Prueba GPU en placa (mismo stick, Ampere o Blackwell)

Tras arrancar desde USB (sin VFIO, sin tocar el NVMe de Linux):

1. Consola / `SOSOLOG.TXT` en ESP part1: `nvidia: GPU 10de:…`.
2. Criterio G1: `NV_PMC_BOOT_0` distinto de `0xffffffff`.
   - ROG / RTX 3050 Mobile (`249c`): `nouveau-lx: familia=ga107` (fw ga107 o fallback ga102).
   - RTX 5070 Ti Mobile (`2f18`): `nouveau-lx: familia=Blackwell` (fw gb205).
3. SSH → `hwscan` (debe listar `gpu-nvidia` / `lx-nouveau`).

Verde mínimo: BAR0 vivo + firmware de esa familia. Amarillo aceptable en primera
tanda Ampere: ACR soft-fail o `GSP booted (soft)` si BAR0 ya responde.

**En Ampere el offload depende del booter.** La cadena RM → VMM → canal/CE →
pool de VRAM corre tras el FMC (Blackwell) y, desde 2026-09-02, tras
`booter_load` en SEC2 (Ampere): WPR2 lo calcula el driver (`tu102_gsp_oneinit`),
libos + `SET_SYSTEM_INFO` van **antes** de arrancar, y el pool se monta igual
que en GB205. Si el booter no deja el RISC-V vivo, el bring-up cae al kick/poll
de siempre (`GSP booted (hw poll ok)`) **sin** pool. Se reconoce por:

- Arranque con pool: `gpu: NVIDIA detectada (… GSP=rm_ce, pool VRAM=sí)` y
  `nouveau-lx: GSP booted (hw, booter_load Ampere, …)`.
- Arranque sin pool: `GSP=booted, pool VRAM=no` y
  `soso-llm: GPU presente sin pool de VRAM (fase=booted) — inferencia en CPU`.

Si en vez de eso sale `offload GPU desactivado — subida de pesos`, es otra cosa:
el camino de subida falló con pool disponible (2026-08-17 era el techo de 16 MiB
de la syscall, ya quitado).

### Planificador GPU/CPU por operación (OpSched)

Desde la fase L6c, ASR y LLM eligen CPU o GPU **por operación**, no con reglas
fijas:

- **`OpSched`** (`crates/soso-llm-core/src/sched.rs`): estima coste GPU vs CPU
  (`gpu_fixed_ns`, `gpu_ns_per_mac`, `cpu_ns_per_mac`) con histéresis 0.8 y
  exploración 1/64. Calibración inicial en `SysGpu::calibrar()` al arrancar
  `soso-voz` / `soso-llm` con GPU.
- **ASR**: conv1/conv2, cross-K/V y proyecciones del encoder usan **matmul
  batched** (`MATMF` en kernel) en lugar de un matvec por frame (~34k → ~30
  lanzamientos GSP). Perfil en `soso-voz --perfil` / `AsrProfile::format_phase_summary`.
- **LLM**: `choose_dest` en `plan.rs` compara EWMA `layer_ms_cpu` vs
  `layer_ms_gpu` en lugar de `vram_free > 0 → Gpu`.
- **Nuevas ops GPU**: `MATMF` (matmul), `SOFTM`, `LNORM`, `BATCH` (lote matvec),
  `SYS_GPU_WAIT` (fence async). Pushbuffer ampliado a 64 KiB.

```bash
# Perfil ASR en host
cargo run --release -p soso-llm-core --features std --example asrrun -- \
  target/tiny-asr-model /ruta/voz.wav 3
# stderr: asr encode gpu_ns=… cpu_ns=… cross_kv …
```

```bash
# SOSO_MODELS_DIR=/ruta/al/modelo SOSO_MODELS_SIZE=32G cargo xtask package-usb-live

cargo xtask package-usb-live
ls -lh target/usb-live/
#   soso-live.img
#   FLASH-LIVE.txt
```

### Host — flashear USB

```bash
lsblk   # identificar el stick, p. ej. /dev/sde — NO /dev/nvme0n1
sudo dd if=target/usb-live/soso-live.img of=/dev/sdX bs=4M status=progress conv=fsync
sudo sgdisk -e /dev/sdX   # sin esto el kernel v12 no monta la raíz (V12_GPT_GEOMETRY_REJECTED)
```

### Placa — arranque

1. UEFI → Boot once desde USB (F12 / menú de arranque).
2. Consola serie o GOP: buscar líneas:
   - `live: GPT backend=… root LBA …`
   - `V12_LIVE_ROOT_MOUNTED`
   - `fs: sosomfs live`
   - `net: dhcp …`
3. Desde el host: `ssh -i target/soso_test_key soso@<ip>`
4. Probar: `soso-llm run tiny --prompt hola --max 8`
5. Apagar, quitar USB, arrancar disco habitual → Linux intacto.

### Requisitos del pendrive (placa real)

Tras arrancar desde USB, el kernel lee las particiones 2/3 **del mismo stick** vía **USB mass storage (BOT)**. Requisitos:

- Interfaz **BOT** (`8/6/0x50`); **UAS** (`8/6/0x62`) no soportado.
- Bloques de **512 B**; nativos 4K se descartan.
- El pendrive puede estar en un **puerto root** o **detrás de un hub USB** (enumeración unificada HID + BOT).
- Tras HCRST el kernel espera a que vuelvan **todos** los puertos root que UEFI tenía conectados (no basta con que reaparezca solo el teclado interno).

Si falla el montaje, busca en serie/`SOSOLOG.TXT`:

- `usb: mass storage …` + `live: GPT backend=Usb` + `V12_LIVE_ROOT_MOUNTED` → OK
- `usb: … teclado HID (sin mass storage)` + `live: sin GPT sosofs` → BOT no atado (hub, recovery, UAS, etc.)
- `live: GPT backend=Usb` + `fs: live sosofs falló` → imagen/partición 2 corrupta
- `xhci: bulk … Stall Error` con `CSW inválido sig=0` → transferencia mayor de la que
  admite un Normal TRB (longitud de 17 bits). El troceo a 64 KiB está en
  `mass_storage::MAX_XFER`; si vuelve a aparecer, es que algún camino lo saltó.
- `lxdde-fw: cargado …/ga102/…` cuando la GPU es un **ga107** → **no es un fallo,
  es el diseño**. Los cuatro blobs GSP de `ga107` y `ga102` en linux-firmware son
  **byte a byte idénticos** (mismo md5) y `ga107/acr/*` son symlinks a
  `ga102/acr/*`, así que el fallback carga exactamente los mismos bytes. Se
  decidió **no empaquetar `ga107`** (2026-08-16): duplicaría el
  `gsp-570.144.bin` de 63 MiB y sumaría ~64 MiB a la imagen live para nada.
  `lx_request_firmware` ya no imprime los intentos fallidos (llenaban el
  arranque de «no encontrado» que parecían averías); el fallo de verdad lo canta
  el llamante: `nouveau-lx: GSP … incompleto (n/m blobs)` o
  `iwl_ax211: firmware no encontrado`.

**Validación sin placa:** QEMU simula el disco live con virtio o USB:

```bash
SOSO_QEMU_LIVE=1 cargo xtask run
# Log esperado: live: GPT … | V12_LIVE_ROOT_MOUNTED | sosh —

SOSO_QEMU_LIVE=1 SOSO_QEMU_LIVE_USB=1 cargo xtask run
# BOT en puerto root xHCI

cargo xtask test-usb
# Incluye escenario «BOT hub + teclado HID» (storage detrás de usb-hub)

cargo xtask test-install
# Instalación nativa completa: instalar por SSH, comprobar la GPT del destino
# desde el host, registrar Boot#### con el shim y arrancar solo del NVMe.
```

## Modo clásico (segundo disco, manual)

Si prefieres copiar las imágenes a mano en lugar de `flash-usb-live`:

```bash
cargo xtask package-usb
# dd soso-uefi.img → USB
# dd soso-data.img → NVMe dedicado
# dd soso-models.img → segundo NVMe
```

Ver `target/usb-package/FLASH.txt`.

## Checklist bring-up

| # | Paso | Criterio |
|---|------|----------|
| 1 | `package-usb-live` | `soso-live.img` generado |
| 2 | `dd` → USB | Solo `/dev/sdX` del stick |
| 3 | Boot UEFI USB | Log kernel `soso 0.1` |
| 4 | ACPI/PCI | MCFG, ECAM, NIC PCI ID |
| 5 | Live mount | `V12_LIVE_ROOT_MOUNTED` + modelos listados |
| 6 | Red | WiFi: `iwl_ax211: probe` → `firmware ALIVE (UCODE_ALIVE_NTFY)` → `net: dhcp …` → `ssh -i target/soso_test_key soso@<ip>` (**puerto 22**, no 2222) |
| 6b | WiFi config | Editar `SOSOWIFI.TXT` en ESP p1 (`ssid=`, `psk=`) antes de arrancar, o `/etc/wifi.conf` en rootfs |
| 7 | Inferencia | `ask hola` contesta **como asistente** (la plantilla de chat sale del modelo); `soso-llm run tinyllama --prompt hola --max 32 --chat` para lo mismo con diagnóstico |
| 7b | GPU (Ampere o Blackwell) | `10de:249c` → `familia=ga107`; `10de:2f18` → `familia=Blackwell`; `NV_PMC_BOOT_0 ≠ ffffffff` |
| 7c | Offload: dice la verdad | Línea de arranque `pool VRAM=sí/no`; con `no`, `ask` dice `GPU presente sin pool de VRAM (fase=…)` y **nunca** `subida de pesos` |
| 8 | Reboot sin USB | Linux host intacto |
| 9 | `soso-install` / `list` | Lista discos y uso; Linux sale como `Linux (…)` ocupado, vacío como `vacío` |
| 10 | `soso-install <id> --yes` | `instalación terminada: … raíz v12, verificada` |
| 11 | Reboot con USB puesto | `soso-shim: DONE Boot#### soso` (y en `SOSOBOOT.TXT`) |
| 12 | Reboot sin USB | «soso» en el menú de la placa; `fs: sosofs live` desde el NVMe |

## Variables útiles

| Variable | Efecto |
|----------|--------|
| `SOSO_MODELS_DIR` | Árbol `.som` al empaquetar (override del catálogo live) |
| `SOSO_MODELS_SIZE` | Tamaño imagen modelos (si no, se calcula del árbol) |
| `SOSO_LIVE_CAPACITY` | Simula tamaño de pendrive al empaquetar (`64G`, `32G`, …) |
| `SOSO_LIVE_OFFLINE=1` | No descarga HF; el mayor modelo ya en `target/*-model/` que quepa |
| `SOSO_QEMU_LIVE=1` | QEMU con `soso-live.img` |
| `SOSO_QEMU_LIVE_USB=1` | Mismo disco vía xHCI + `usb-storage` (BOT) |
| `SOSO_QEMU_USB_HUB=1` | Storage/kbd detrás de `usb-hub` (prueba placa) |
| `SOSO_FIRMWARE=uefi` | Arranque OVMF en QEMU |
| `SOSO_QEMU_NIC=e1000e` | NIC física en QEMU |
| `SOSO_QEMU_NIC=vfio:BB:DD.F` | Passthrough WiFi AX211 (sin virtio-net/slirp) |

## Siguiente hito

Ejecutar el checklist de arriba **en la placa real**, incluido el camino de
instalación nativa (`soso-install` → reinicio con el USB → entrada UEFI →
arranque sin pendrive). En QEMU con OVMF pasa entero (`cargo xtask
test-install`); lo que falta es confirmar que el firmware de la placa acepta el
`SetVariable` del shim, o si hay que caer al menú de arranque manual.
