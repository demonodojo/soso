# Diagnóstico ROG 2026-12-07 — el GR_CLASS_ERROR era el clear 3D

Placa: ROG con GA107 (`10de:249c`), soso 0.3.73 (`296ddf7fe`), arranque desde
disco instalado. Compute `0xc7c0`, 3D `0xc797`, los dos sobre el canal
`0xf1f00001` (chid 2).

## Qué se vio

- Al arrancar no se lanza compute, pero sí la autoprueba 3D:
  `3D — semáforo no llegó a 1 en 5000 ms (vale 0)` y
  `3D clear falló en autoprueba (compute sigue)`. El PBDMA leyó el pushbuffer
  entero (`USERD GPGet=1`, `Get=Put=0x200282a0`) y no hubo RC.
- `ask di solo hola` por SSH → `probe matvec sin GPU`. En el log:
  `matvec-res — el QMD no señalizó en 2000 ms`, NOCAT `GR_STATUS` y
  `GEN EXCP / PBDMA_HANG_DURING_HTE`, y luego
  `rc: engn=1 chid=2 type=69 (GR_CLASS_ERROR) scope=1 part=233`.

## Los registros del RC

| Registro | Valor | Lectura |
|---|---|---|
| `0x400100` | `0x00100000` | bit 20: DATA_ERROR (`gf100_gr_intr`) |
| `0x400704` | `0x000019d0` | método `0x19d0`, **subcanal 0** |
| `0x400708` | `0x0000003c` | dato: R+G+B+A |
| `0x400110` | `0x0000000f` | código del error (la tabla `nv50_data_error_names` no vale para Ampere) |

`0x19d0` es `NVC797_CLEAR_SURFACE` (`clc797.h`, 570.144). El subcanal 0 es el
objeto 3D; el compute va en el 1. **El error es del clear de la autoprueba 3D**,
no del QMD. GR se quedó parado desde el arranque y el matvec, en el mismo
canal, sólo destapó el RC.

Consecuencia: los cambios del preámbulo de compute del 2026-12-05/07 (quitar
`INVALIDATE_SKED_CACHES` y las ventanas de shader) se decidieron sobre pruebas
que no medían el compute.

## Causa probable del DATA_ERROR

Con `SET_COLOR_TARGET_MEMORY` en layout PITCH, `SET_COLOR_TARGET_WIDTH` es el
**pitch en bytes** (Mesa `nvc0_validate_fb`, rama lineal). `gsp_3d.c` ponía el
ancho en píxeles (64 en vez de 256) y el pitch en `ARRAY_PITCH`. Además no
apagaba la zeta (`SET_ZT_SELECT`) ni ponía `SET_CLEAR_RECT_*`, que
`nvidia-3d` sí programa antes de un clear.

## Cambios (0.3.74)

1. La autoprueba 3D ya no corre en el arranque: se lanza con el primer clear
   que se pida (`GCLR3`, `soso-gfx-demo`). Si falla, el 3D se desactiva.
2. Clear 3D: `WIDTH` = pitch en bytes, `ARRAY_PITCH` = 0, `SET_ZT_SELECT` = 0
   y `SET_CLEAR_RECT_HORIZONTAL/VERTICAL`. El hostcheck lo comprueba.
3. Comentario de `gsp_compute.c` corregido.

## Qué mirar en la siguiente prueba de placa

1. Tras arrancar, `ask di solo hola`. Si el compute funciona, sale sin
   `probe matvec sin GPU`; si no, el RC que llegue ya es del compute de
   verdad: decodificar `0x400704` (mthd = `& 0x3ffc`, subc = bits 18:16).
2. Después, `soso-gfx-demo`: tiene que salir `3D clear verificado (H1 GO)`.
   Si sale el fallo, el 3D queda desactivado y el compute probablemente parado
   hasta reiniciar.

## Prueba con 0.3.74 y cambio de 0.3.75

Con 0.3.74 el arranque sale limpio (`3D listo sin autoprueba de arranque`, sin
RC) y `ask di solo hola` ya no dice `probe matvec sin GPU`: el matvec f32 de la
sonda **señaliza en la GPU** (las dos primeras entradas del canal se completan).

Lo que cuelga ahora es el primer matvec cuantizado: `diag matvec_q4k 8x5120 —
pesos en sysmem: CUELGA (kernel/QMD)`, con `rc: type=13 (GR_EXCEPTION)
part=233` y `0x400704=0x80000000` (ningún método). Tras tres fallos el camino
de GPU se desactiva y `ask` contesta por CPU.

`matvec_q4k`/`q80`/`q4_0`/`iq`/`gemma_capa` usan memoria compartida (`xs`) y
convierten punteros genéricos sumando la ventana compartida. `f86cfc351` había
quitado `SET_SHADER_SHARED/LOCAL_MEMORY_WINDOW` del preámbulo Ampere creyendo
que ningún SASS los necesitaba. **0.3.75 las vuelve a poner** (pushbuffer de
48 B, el hostcheck lo exige); `INVALIDATE_SKED_CACHES` sigue fuera.

Siguiente prueba: `ask di solo hola` tiene que dar `diag matvec_q4k … pesos en
sysmem: OK` y `… pesos en VRAM … OK`, y no `camino de GPU desactivado`. Después,
`soso-gfx-demo` (sigue sin probar el clear 3D corregido).

## Prueba con 0.3.75

- **Compute: GO.** `diag matvec_q4k 8x5120 — pesos en sysmem: OK` y `… pesos en
  VRAM (VA 0x8080000000): OK`, sin RC ni `camino de GPU desactivado`. Las
  ventanas de shader eran lo que faltaba. Pero es lento: `4000 lanzamientos:
  media 22488 us, max 260011 us, 1332 pasaron de 2000 us`; `ask` con
  qwen27-iq3 no acaba 128 tokens en 500 s.
- **3D: el clear ya no para GR** (el semáforo llega, sin RC), pero no escribe:
  `3D autoprueba — pixel0=0x00017a02 esperaba 0xff00ff00` (basura de VRAM sin
  tocar; con el color mal codificado habría salido 0). Dos fallos:
  1. `SET_COLOR_CLEAR_VALUE` lleva un float por componente (Mesa, nvkms:
     15/255 → `0x3d70f0f1`) y se mandaba el entero empaquetado.
  2. Faltaba el estado que nvidia-3d/nvk fijan antes de un clear:
     `SET_RENDER_ENABLE_OVERRIDE`=ALWAYS, `SET_WINDOW_CLIP_ENABLE`=0,
     `SET_WINDOW_OFFSET`=0, `SET_VIEWPORT_CLIP(0)` al tamaño del destino,
     `SET_SINGLE_CT_WRITE_CONTROL` + `SET_CT_WRITE(0)`=RGBA y
     `SET_CLEAR_SURFACE_CONTROL`=sólo CLEAR_RECT. El candidato principal es el
     viewport clip: sin él el clear queda recortado a nada.
  El hostcheck comprueba los floats y los métodos nuevos.

## Por qué el compute iba tan lento (batería `soso-gpu-prueba`)

`soso-gpu-prueba` (Sal, `user/sal/`) en la ROG con 0.3.75: todos los matvec
salen **exactos**, pero el tiempo no sigue a los bytes de W sino a filas×cols:

| Forma | f32 | q80 | q4k |
|---|---|---|---|
| 8×256 | 0,15 ms | 0,18 ms | 0,18 ms |
| 8×5120 | 1,7 ms | 1,9 ms | 1,9 ms |
| 4096×4096 | 9,7 ms (64 MB) | 8,7 ms (18 MB) | 8,7 ms (9 MB) |
| 17408×5120 | — | 201 ms | 141 ms (350 MB/s) |

`x` vivía en el staging `G6_RES`, en sysmem con PTE `VOL` (sin L2): cada CTA lo
releía entero por PCIe. Un q4k 17408×5120 son 2176 CTAs × 20 KB = 43 MB de
PCIe por matvec. 0.3.76: antes de lanzar, el CE copia `x` a un búfer de VRAM
(`x_vram_va`, 128 KiB, reservado al primer lanzamiento; el kernel lo dice con
`compute — x en VRAM sí`) y el kernel lo lee de ahí. Afecta a matvec residente
f32/cuantizado, sus variantes en cola y matmul.

La batería también destapó que `SYS_GPU_READ` sobre un búfer de VRAM era
ENOSYS: ahora baja por el CE (`gsp_buf_download_at`).

### Con 0.3.77 (x en VRAM): 18/18 OK, también el clear 3D

| Forma | 0.3.75 | 0.3.77 |
|---|---|---|
| q4k 17408×5120 | 141 ms | 25 ms |
| q80 17408×5120 | 201 ms | 26 ms |
| q4k 5120×17408 | 214 ms | 19 ms |
| q4k 5120×5120 | 34 ms | 10 ms |
| 8×5120 (cualquiera) | 1,9 ms | 2,2 ms |

`clear-3d` pinta los 4096 píxeles con los dos colores. Lo que queda: el coste
sigue a los bytes de `x` (8×256 0,2 ms, 8×5120 2,2 ms ≈ 100 ns/byte). El staging
`G6_RES` es memoria UC y `memcpy`/`memset` del shim iban **byte a byte**: una
transacción sin caché por byte. 0.3.78: `rep movsq`/`rep stosq`.

## `ask` lento: los i-quants no iban a la GPU (0.3.79)

Con 0.3.78 y `qwen27-iq3`, `ask` iba a ~1,3 tok/s: el camino nativo sólo ofrecía
F32/Q8_0/Q4_K/MXFP4, el planificador contaba los IQ como f32 («modelo 90210 MiB»)
y sólo 18 de 64 capas iban a la GPU; el resto, y todo el prefill (token a token,
~0,75 s cada uno), en CPU.

0.3.79 añade `matvec_iq<id>` al driver nativo (Ampere), lo anuncia en
`GpuInfo::quant_caps`, sube los tensores IQ en crudo y el prefill de esos tensores
hace un matvec por token sobre la matriz ya residente. También arregla que la VA del
clear 3D pisara el SASS de `matvec_q80`.

Qué mirar en placa (todo lo comprueba `scripts/placa-gpu-suite.sh`):

- Arranque: `matvec_iq (i-quants, Q5_K) disponible` y `tablas de i-quants en VRAM sí`;
  el primer uso de cada tipo deja `diag matvec_iqNN … OK`.
- `soso-gpu-prueba`: las pruebas `matvec-iq3xxs-*` y `matvec-iq3s-*` (exactas, con
  referencia entera) en vez de `SALTA`.
- `/var/log/aplicaciones.log`: `capa N/64 … on_gpu=1` y los tok/s de `askd`.
- Si `ask` se cuelga: `ssh soso ps` y las líneas `ps: cpu=` en `/var/log/kernel.log`.

