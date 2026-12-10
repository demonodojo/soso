---
name: soso-wm
description: >-
  soso window manager (Sal `soso-wm`) — escritorio gráfico, PTYs, ventanas SHM,
  protocolo TCP :7430, `wm.sal`, terminales, lanzador, pruebas host/guest. Usar al
  tocar `escritorio/src/soso-wm.sal`, `wm.sal`, `ventanas.sal`, `proto.sal`,
  `libsoso::ventana`, clientes gráficos (`soso-web`, `demo-cliente`) o
  [PLAN-ESCRITORIO.md](../../docs/PLAN-ESCRITORIO.md). Compositor GPU: skill soso-comp.
---

# soso — Window manager (Sal)

Gestor de ventanas en **Sal** sobre framebuffer GOP: hasta 8 terminales PTY, barra,
ratón, clientes TCP en `127.0.0.1:7430`, superficies en SHM. Plan maestro:
[`docs/PLAN-ESCRITORIO.md`](../../docs/PLAN-ESCRITORIO.md).

Seguimiento de planes: [`../soso-architecture/references/planes.md`](../soso-architecture/references/planes.md).

Build/run general: skill **`soso-dev`**. Compositor GPU (`soso-comp`, puerto 7432):
skill **`soso-comp`**.

## Frontera con soso

El escritorio (WM, compositor y apps Sal) vive en `escritorio/` con forma de repositorio propio:
`src/`, `tests/`, `build.sh` y **[`escritorio/CONTRATO.md`](../../../escritorio/CONTRATO.md)**, que dice qué
toma de soso y qué le da. Reglas:

- **No importes nada de fuera de `escritorio/`** desde sus `.sal`: lo que necesite de soso va por
  syscalls (`soso.sal`), comandos de GPU o ficheros del sistema, y se anota en el contrato.
- Una constante que exista en los dos lados (op, offset, syscall, layout GPU) la vigila
  `crates/soso-wm-proto/tests/contrato_escritorio.rs`: si añades una, añádela allí también.
- `cargo xtask sal-build` compila el escritorio con `escritorio/build.sh`, que también funciona
  fuera de soso con `SOSO=<checkout>`.

## Mapa de fuentes

| Área | Ruta |
|------|------|
| Entrada WM | `escritorio/src/soso-wm.sal` |
| Bucle eventos | `wm.sal`, `ventanas.sal`, `tabla.sal` |
| Terminal | `term.sal`, `superficie.sal`, `fuente.sal` |
| Tema / escala | `tema.sal`, `fuentes.sal`, `zoom.sal` |
| Letra TrueType | `ttf.sal` (tablas, rasterizado, caché), `fuentes.sal` (cachés por nivel), `rootfs/lib/fonts/DejaVuSans{,Mono}.ttf` |
| Protocolo 32 B | `proto.sal` ↔ `crates/soso-wm-proto` |
| Cliente demo | `demo-cliente.sal` |
| Explorador ficheros | `soso-files.sal`, `files_path.sal` → `/bin/soso-files` |
| Lanzador barra | `lanzador.sal` |
| Syscalls Sal | `soso.sal` (`fb_*`, `shm_*`, `tcp_*`, PTY) |
| Rust ventana | `user/libsoso/src/ventana.rs` |
| Instalación binarios | `xtask/src/sal.rs` → `rootfs/bin/soso-wm` |

## Protocolo cliente ↔ WM (TCP 7430)

- Mensajes **32 bytes** little-endian (`MSG_LEN` en `soso-wm-proto`).
- Ops principales: `HOLA`, `CREAR`, `DANIO`, `TITULO`, `CERRAR_CLI`; WM→cliente:
  `VENTANA`, `TECLA`, `RATON`, `FOCO`, `REDIM`, `CERRAR_WM`, `FOTOGRAMA`, `TEMA` (23),
  `ESCALA` (24), `VISIBLE` (25: u32 @4 = 1 se ve / 0 oculto). `HOLA` lleva `app_id` @8 (1 web, 2 archivos). `VENTANA`: tema u32 @24, escala inicial @28.
- Tras `CREAR`, el WM asigna SHM; el cliente pinta y notifica daño con `DANIO(x,y,w,h)`.
- **Versión** en `HOLA` (offset 4): `proto_version()` / `soso_wm_proto::VERSION` (hoy 1). Sólo sube con un
  cambio incompatible; añadir ops o campos que iban a 0 no. El WM cierra a un cliente de otra versión.
  Puerto: `puerto_wm()` / `WM_PORT`.

Tests layout Rust: `cargo test -p soso-wm-proto`.

## Kernel / FB

- Un proceso es **dueño** del modo gráfico (`SYS_FB_SET_MODE`, `fb_present` / rect).
- `Ctrl+Alt+Retroceso` (alias `Ctrl+Alt+Supr`) mata al grupo del dueño y vuelve la consola (PS/2 y USB, Alt izquierdo con cualquier Ctrl). Si el teclado no responde en modo gráfico, `grep diag-entrada /var/log/kernel.log` por SSH dice en qué tramo se pierde la entrada.
- **Vigilante del dueño**: `wm_tick` llama a `fb_keepalive(5000)` (`SYS_FB_KEEPALIVE=104`).
  Si pasan 5 s sin señal, `poll_fb_watchdog` (scheduler) mata con `SIGKILL` **sólo el
  grupo del dueño** y `release_owner_if` devuelve la consola: un WM colgado no se lleva
  la shell. Un tick normal son 10 ms; no subir de ~5 s el plazo sin medirlo.
- **La consola vuelve con cualquier final del dueño**: muerte por señal, `exit` normal,
  falta (255) o pánico (101); `exit_current` también llama a `release_owner_if`. Antes
  sólo se soltaba por señal, y un WM que fallaba dejaba la pantalla congelada con el
  teclado en exclusiva para un proceso muerto. Red de seguridad en el scheduler
  (`soltar_pantalla_sin_dueno`): un dueño que no vive o es zombi se suelta solo.
  `fb_info` marca el modo gráfico con `FB_INFO_GRAFICO` en `_pad` (prueba en `init test`).
- El WM no arranca (rc 5) si `fb_set_mode` falla porque otro tiene la pantalla, y
  devuelve la consola en todos sus caminos de salida (también sin puerto, rc 4).
- **Ctrl-C con la pantalla en exclusiva** va sólo al dueño (`FB_SIGINT` →
  `signal_one(owner, SIGINT)`), no al grupo en primer plano de la consola. El WM lo
  ignora (`senal_ignorar(sig_int())` en `bucle_grafico`) y reenvía a la ventana con foco
  los códigos de control que no son atajos suyos (`wm_ctrl_para_foco`: todo 1–31 salvo
  Ctrl+Tab y Ctrl+Mayús+T). Así Ctrl-C interrumpe en la terminal sin cerrar el
  escritorio ni matar al compositor y las apps de su grupo; un programa a pantalla
  completa que no lo ignore (`soso-web --grafico`) sigue saliendo con Ctrl-C.
- Entrada exclusiva mientras el WM tiene el FB (`fb_input_exclusive`).

## Atajos de teclado (usuario)

| Atajo | Acción |
|-------|--------|
| Alt+Intro | Terminal nueva |
| Alt+Tab | Siguiente ventana |
| Alt+Q | Cerrar pestaña activa (la ventana si es la última) |
| Alt+Mayús+Q | Cerrar ventana con todas sus pestañas |
| Ctrl+Mayús+T | Nueva pestaña con la misma aplicación |
| Arrastrar / doble clic en terminal | Seleccionar (palabra); se copia al soltar (`wm_sel_*`, `Term.sel_*`) |
| Ctrl+Mayús+C / Ctrl+Mayús+V, botón central | Copiar selección / pegar en el foco (`wm_copiar_foco`, `wm_pegar`) |
| Ctrl+Tab / Ctrl+Mayús+Tab | Pestaña siguiente / anterior |
| Alt+1…9 | Ir a la pestaña n |
| Alt+T | Flotante / mosaico |
| Alt+W | `soso-web --grafico` (página de prueba empaquetada) |
| Alt+M | Salvapantallas (mono) |
| Alt+D / menú «Modo claro/oscuro» | Alterna `tema.sal` (repinta + `op TEMA` a clientes) |
| Ctrl+/- | Escala fuente **solo ventana con foco** (`tab_escala`, `op ESCALA`) |
| Ctrl+Mayús+/- | Escala **solo WM** (barra/títulos; `REDIM` a clientes si cambia barra) |
| Menú Aplicaciones → Archivos | `spawn` de `/bin/soso-files` (listado `open`/`getdents`, clic o j/k+Intro) |
| Alt+Mayús+E | Salir a consola |

**Ratón sobre ventanas:** barra de título = arrastrar (clamp para que no se pierda bajo la barra
superior); doble clic = maximizar/restaurar; botones (derecha→izquierda) cerrar, maximizar,
minimizar (`ventana_hit_boton`); bordes derecho/inferior/izquierdo y esquinas inferiores
redimensionan (`ventana_hit_borde`, 5 px; 14 px en esquinas). Una maximizada no se arrastra ni
redimensiona. Las minimizadas siguen en la lista de ventanas de la barra superior: clic =
restaurar (o minimizar si ya tiene el foco). Estado por ventana en `tab_estado()` + geometría
guardada `tab_sx/sy/sw/sh`; la ranura mide 272 B.

**Encaje a media pantalla:** arrastrar por el título con el puntero contra el borde izquierdo o
derecho (≤ 3 px) encaja en esa mitad; contra la barra superior, maximiza (`encaje_zona`,
`encaje_x/w` en `ventanas.sal`). La zona viva va en `st.encaje`; `wm_pintar_encaje` dibuja la
vista previa con el acento **sólo en CPU** (en escena GPU el encaje funciona sin vista previa).
Encajada = `estado_encajada()` (4) con la geometría previa en `sx..sh` (la de **antes** del
arrastre, `drag_ox/oy`); al volver a arrastrarla `wm_desencajar` recupera el tamaño con el
puntero en el mismo sitio relativo y `desencajada` pide `wm_redim_slot` al soltar. No se encaja
en mosaico ni sobre un destino de pestaña (`st.drop`).

**Indicador de red (barra, junto al reloj):** `wm_red_sondear` cada 2 s lee `SYS_NETINFO` (87) y
`SYS_NETCFG`/`NETCFG_ESTADO` (96) y `red_estado` (`iconos.sal`) lo reduce a `medio*10+nivel`
(1 cable / 2 WiFi; 0 sin enlace, 1 esperando DHCP, 2 conectado; 0 = sin adaptador, no se
pinta). `icono_red_escena`: símbolo de red o barras de señal, con punto ámbar/rojo.

**Indicador de composición (barra):** `wm_pintar_modo` pinta «GPU» o «CPU» a la
izquierda de la batería según `wm_comp_gpu_mode` (`comp_fd >= 0` y `comp_gpu_ok`);
en gris cuando es CPU. Todo cambio de modo (`wm_comp_attach_escena`, `wm_comp_bajar`,
los `comp_gpu_ok = 0` de `wm_comp_ensure` y el informe de la GPU) llama a
`wm_danar_barra`. Ojo: `--escena-cpu` dice `gpu_ok=1` al WM, así que en esa prueba
sale «GPU» aunque el compositor componga en CPU.

**Indicador de batería (junto al de red):** `wm_bat_sondear` cada 10 s llama a `SYS_BATERIA` (116)
**en modo sin esperar** (`BATERIA_SIN_ESPERAR`): si el kernel aún no ha cargado las tablas ACPI da
`-EAGAIN`, y la primera vez el WM lanza `/bin/bateria --iniciar` para que cargue otro proceso (bajo
TCG la carga cuesta ~1,3 s; en nativo, milisegundos). `bat_estado` (`iconos.sal`) = banderas*1000 +
porcentaje (999 desconocido, -1 sin indicador); `icono_bat_escena` dibuja la pila, el relleno y el
rayo. Ver en QEMU: `SOSO_QEMU_ACPITABLE=target/bateria.aml` con la SSDT de
`cargo run -p soso-bateria --example ssdt` (62 %, descargando).

## Pestañas (grupo/panel)

Una ventana es un **grupo** (`tabla.sal`: `grupo_cab`, `grupo_integrar`, `grupo_separar`,
`grupo_panel_activo`); cada pestaña es un **panel** (slot). La geometría y el estado
(`tab_wx…tab_sh`, `tab_estado`) viven en la cabecera del grupo y `tab_get/tab_set` los
redirigen. El z-order y el foco sólo contienen cabeceras; el contenido (teclas, ratón,
blit) es el del panel activo. Arrastre de pestañas: `wm_pest_arrastrar` / `wm_pest_despegar` / `wm_destino_soltar`; menú contextual (clic derecho): `ctx_*`, `wm_ctx_*`. Atajos: Ctrl+Mayús+T nueva, Alt+Mayús+D sacar, Alt+Mayús+H/L mover. El cromo se pinta con la escena de primitivas (`escena.sal`); GPU: `tools/gpu-prim/validar.py`. Plan y estado: [`docs/PLAN-PESTANAS.md`](../../docs/PLAN-PESTANAS.md).

## Build y pruebas

```bash
cargo xtask sal-build          # soso-wm, demo-cliente, soso-files, soso-comp → rootfs/bin
cargo xtask check              # incluye escritorio/tests/probar_host.py
python3 escritorio/tests/probar_host.py   # pruebas de host (todas)
escritorio/build.sh [DIR]                # binarios para soso (SOSO=<checkout de soso>)
cargo test -p soso-wm-proto              # offsets + contrato con escritorio/
cargo test -p soso-wm-proto
cargo xtask test               # guest: init test + WM (SSH)
```

**Guest (obligatorio en CI):** en sosh **no** usar `&` en background para pruebas WM.

| Flag | Línea de éxito esperada |
|------|-------------------------|
| `soso-wm --prueba` | `soso-wm: prueba OK` |
| `soso-wm --prueba-layout` | `soso-wm: prueba-layout OK` |
| `soso-wm --prueba-web` | (W8 navegador; ver xtask test) |
| `soso-wm --fotograma` | `soso-wm: fotograma OK` |

**`soso-wm --sin-comp`**: escritorio normal sin compositor. `wm_comp_ensure` devuelve -1 sin
lanzar `soso-comp` ni conectarse a uno vivo; con `comp_fd < 0` no hay modo GPU
(`wm_comp_gpu_mode` = 0) y `wm_comp_flush` presenta con `fb_present_rect` (GOP). Es la
salida para descartar la GPU/NVDisplay en placa.

**`soso-wm --escena-cpu`**: lanza `soso-comp --escena-cpu`, que dice `gpu_ok=1` al WM pero
compone la escena (BIND/GEOM/DMAP/COMMIT) **en CPU**, con texturas propias que sólo cambian
con el daño subido, como la VRAM. Es la única forma de probar el camino GPU del WM en QEMU
(no hay `gfx3d`). Sólo actúa si no hay GPU de verdad. Con `scripts/wm-probe.py --wm-args
--escena-cpu …`. Las capturas en modo escena no tienen sombras ni esquinas redondeadas por
fuera: si ves sombras, el WM ha bajado a CPU (mira `soso-wm:` y `sal panic` en el serial).

Visual QEMU: `cargo xtask fb-shot` (skill **soso-dev**).

**Mirar el escritorio sin ventana:** `scripts/wm-probe.py` arranca soso con monitor y QMP
(`SOSO_QEMU_MONITOR`, `SOSO_QEMU_QMP` en `cargo xtask run`), abre `soso-wm` y ejecuta pasos
(`key:alt-ret`, `type:`, `move:X,Y`, `click:X,Y`, `down`/`up`, `wait:`, `shot:nombre`, `pix:X,Y`);
deja PNG en `target/wm-probe/`. Ejemplo: `scripts/wm-probe.py click:50,12 move:60,75 shot:menu`.
Con él se vio que el cursor estaba bien y que el menú se pintaba en (0,0) en vez de bajo la barra.
Ojo: los PNG se leen con la herramienta Read; GTK/Wayland no hace falta para nada.

## Cambios habituales

1. **Nueva ventana / cliente Sal:** extender `proto.sal` + `soso-wm-proto` + handler en
   `wm.sal` o `soso-wm.sal`; añadir test host en `escritorio/tests/` que importe
   el módulo bajo `escritorio/src/`.
2. **Layout mosaico / hit-test:** `ventanas.sal`, `wm.sal`; `--prueba-layout` debe seguir verde.
3. **Cliente Rust:** preferir `libsoso::ventana` y el mismo layout de mensajes que `proto.sal`.
4. **Compositor GPU:** no duplicar present en el WM; escena y scanout viven en **`soso-comp`**
   (skill **soso-comp**).

## Repintado: daño por región (CPU)

Quien cambia algo **declara el rectángulo dañado** con `wm_danar(st, x0,y0,x1,y1)`
(o `wm_danar_ventana` con sombra, `wm_danar_cabecera`, `wm_danar_barra`,
`wm_danar_menu`, `wm_danar_ctx`) en vez de `wm_pedir_repintar`, que repinta la
pantalla entera. Así lo hacen wlroots, KWin y Mutter.

- Hasta `wm_reg_max()` = 4 rectángulos en `reg_buf`. Los que se tocan se funden; si
  no caben, se funde con el que menos crezca; si el total pasa de media pantalla,
  se pide el repintado completo.
- `wm_repintar_region` pinta fondo → barra → ventanas en orden z (marco con
  sombra + contenido) en un **búfer auxiliar de stride = ancho de la región** y lo
  copia a `compos`. Todos los pintores recortan contra `stride` y la longitud del
  búfer, así que nada se sale y las mezclas con alfa caen sobre fondo recién
  pintado. La rejilla de terminal se pinta con `force` sin consumir su marca de
  filas sucias (se guarda y restaura).
- Una región que toca la barra se amplía a la franja completa de arriba
  (`0,0,sw,…`): la barra se pinta a coordenadas absolutas. Una que toca el menú
  contextual lo cubre entero. El ctx mezcla sus esquinas con lo de debajo, así que **sólo
  se pinta sobre algo recién repintado**: el repintado completo o una región que lo toca
  (`wm_ctx_toca`). Pintarlo en cada fotograma oscurecía las esquinas. Por lo mismo,
  `wm_estorba` cuenta su caja: un pintado directo que la roce va como región.
- En modo escena GPU los mismos `wm_danar_*` marcan qué superficies repintar (ver
  «Repintado con escena GPU»). Con salvapantallas, `wm_danar` cae al repintado completo.
- Comprobar un cambio: captura tras la acción, `Alt+D` dos veces (repintado
  completo con el mismo tema) y otra captura: **0 píxeles distintos**.
- Coste en QEMU (TCG): hover de cabecera 2–3 ms, arrastre de una terminal
  13–17 ms, repintado completo ~25 ms.

### Oclusión

Una ventana es opaca salvo sus esquinas redondeadas; su núcleo opaco son dos
rectángulos en cruz (`wm_cubre`). `wm_tapado(st, z, rect)` dice si alguna ventana
visible por encima de la posición `z` lo cubre entero; `wm_estorba` si alguna, **con
su sombra**, lo roza.

- **Pintado directo fuera del repintado completo** (filas sucias de terminal en
  `wm_term_incremental`, daño de cliente en `wm_on_danio_vis`): pasa por
  `wm_pintar_o_danar`. Tapado → no se pinta. Rozado → `wm_danar` y lo recompone la
  región en orden z. Libre → directo en `compos`. Antes, una terminal de abajo con
  salida (un `ping`) pintaba sus filas y su cursor **encima** de la ventana con foco.
  El daño de cliente que pisa el puntero (`mx_prev`/`my_prev`, con `bak_ok`) también
  va como región: el puntero se restaura desde una copia vieja y lo taparía.
- `wm_repintar_region` empieza por la ventana más alta que cubre la región entera y
  entonces se salta fondo y barra. El repintado completo se salta el fondo bajo una
  maximizada y las ventanas tapadas enteras con sombra (`wm_slot_tapado`).
- Filas sucias de la terminal: `dirty` = -2 nada, -1 todo, ≥ 0 rango
  `dirty..=dirty_hasta`. Cuando el cursor se mueve (también por CSI, sin escribir),
  `wm_slot_atender_term` marca la fila vieja y la nueva; `Term.pintar` sólo pinta el
  cursor si su fila se ha pintado.
- `wm_repintar_ventana` (crear cliente, título) es un daño de ventana con sombra.

### Espera por eventos (F4)

`wm_tick` no duerme 10 ms: acaba en `wm_esperar`, que llama a `SYS_ESPERAR` con la
entrada, el listener, y el fd de cada terminal y cada cliente (`wm_esp_slot`). En la
vuelta siguiente sólo se leen los listos (`st.listo`, bit por ranura; `listo_lst` para el
`accept`): antes cada lectura vacía esperaba 1 ms. Las terminales leen hasta 2 KiB por
vuelta (`wm_term_tandas`) y los clientes hasta 16 mensajes (`wm_cli_tandas`), así que
se compone una vez por tanda. El plazo es 1 s (vigilante de 5 s, salvapantallas) y 10 ms
mientras haya un cliente atascado. Con un kernel sin el syscall vuelve al tick fijo. La
muerte del shell se sigue sondeando con `kill_pid` en cada despertar; el PTY sin nadie
vivo al otro lado cuenta como listo.

**Salto de línea y redimensionado de la terminal** (`term.sal`). El salto es diferido,
como en xterm: tras la última columna el cursor se queda en ella con `wrap = 1` y baja
el siguiente carácter imprimible (los colores `ESC[…m` no lo cancelan; mover el cursor
sí). El retroceso con el salto pendiente borra la última columna y, en la columna 0, sube
a la fila anterior (el eco `\b \b` de `linea::Lector`). `cont`/`hist_cont` marcan
las filas que siguen a la anterior por un salto automático; `redimensionar` rehace con
ellas las líneas lógicas al ancho nuevo, historial incluido (lo que no cabe sube al
historial y vuelve al ensanchar). **`bytes_new` no pone a cero**: esos indicadores se
crean con `bytes_ceros`, o se unen filas al azar. Pruebas en `escritorio/tests/term.sal`.

**Secuencias de escape** (`term.sal`, igual que la consola del kernel en
`kernel/src/drivers/fb.rs`): modos del parser 0 texto, 1 tras ESC, 2 CSI, 4 cadena
(OSC/DCS, se traga hasta BEL o `ESC \`), 5 ESC dentro de cadena, 6 saltar un byte
(`ESC ( B`). Hasta 16 parámetros (`term_csi_max`); `:` vale como `;`. Las celdas
guardan fg/bg como índice de 256 (`term_rgb`: 0–15 del tema, luego cubo y grises; el
color real se aproxima con `term_rgb_a_256`) y `attr` = inverso 1, negrita 2, subrayado
4, tenue 8. Los borrados usan el fondo actual. La región de scroll (`top`/`bot`) sólo
manda al historial si es la pantalla entera y no hay pantalla alternativa. Las
respuestas (`CSI 6n`, `CSI c`) quedan en `resp`/`resp_n` y `wm.sal` las escribe en el
PTY tras cada tanda. Probar a ojo con `scripts/wm-probe.py` y el paso `ssh:` para
dejar un fichero con `printf '\e[…'` y luego `type:cat /tmp/t\n`.

**La rejilla de una terminal se recorre con su tamaño** (`st.tab.term_cols/term_rows`),
nunca con `wm_term_cols(ww, gw)`. `ww`/`wh` se leen de la cabecera del grupo, y una
terminal que entra en otro grupo (`wm_integrar`) conserva su rejilla hasta que
`wm_term_redimensionar_si` la ajusta. Si se calcula con la ventana y la nueva es más
pequeña, el cursor queda fuera y el siguiente byte del PTY es `bytes: out of bounds`.
Quien llame a `wm_integrar` con una terminal debe redimensionarla después. Con F4 se
veía en `soso-wm --prueba` (1 de cada 3): el prompt y el CREAR de `demo-cliente`
llegaban en el mismo despertar.

Texto con TrueType que empieza a la izquierda del búfer (una región que corta una
pestaña): `ttf_pen_px` redondea hacia abajo. Con `/`, que trunca hacia 0, salía 1 px a la
derecha y sólo se veía a través de las esquinas del ctx.

### Repintado con escena GPU

Cada cosa es una superficie del compositor: barra 0, menú/ctx 1, puntero 2, ventanas
`3+i`, fondo 19 (con 18 chocaba con la ranura 15). El WM sólo repinta y sube (`DMAP`) la superficie que cambia
(`wm_gpu_parcial`):

- `g_rep` (bit por grupo de pestañas): ventana entera. `g_cab`: sólo la cabecera
  (`bh0` filas), p. ej. hover. `g_bar`: la barra. `g_pop`: menú o ctx.
- **Mover una ventana sólo cambia su geometría**: el arrastre no daña nada y
  `wm_comp_send_geom` manda `GEOM` sin repintar. Lleva una caché por superficie
  (`geo_buf`, `wm_geo_*`): no manda nada si no cambia, y si cambia marca para el
  present el rectángulo visible viejo y el nuevo. Se olvida (`wm_geo_olvidar`) al
  enganchar y en el repintado completo.
- **El puntero se pinta y sube una vez** (`cur_ok`); moverlo es un `GEOM`.
- El ctx comparte la superficie 1 con el lanzador (`wm_gpu_emergente`): un borde
  de 1 px relleno con `tema_borde` y `wm_pintar_ctx_en` con origen desplazado.
- Las superficies sin `GEOM_OPAQUE` (sólo el puntero) se **mezclan con alfa**: el
  píxel sin pintar tiene alfa 0 (`pixel_escribir` pone 255). El ctx sigue opaco,
  con esquinas casi rectas.
- La SHM de cada superficie se concede al compositor (`wm_surf_conceder` →
  `shm_grant` con `tcp_peer_pid`). Sin eso todos los `BIND` fallaban y la escena
  no pintaba nada.
- `wm_comp_ensure` duerme 50 ms entre intentos de enganche: el bucle sin pausa
  dejaba sin CPU al compositor, que no llegaba a escuchar en 5 s.
- **Ventanas medio fuera de la pantalla.** `wm_dirty_recortar` recorta el daño a la
  pantalla antes de presentar (escena, `FRAME` o framebuffer). El compositor lee con
  signo las x/y de `GEOM`, `COMMIT` y `FRAME` (`comp_u32_con_signo`) y recorta cada
  quad a la pantalla, también con el RT borrado. Antes, una ventana en x < 0 hacía
  fallar el present, y el WM soltaba la escena y luego el compositor.
- **Sólo las cabeceras de la lista z tienen superficie visible.**
  `wm_gpu_ocultar_fuera_de_z` oculta en cada fotograma la de cualquier ranura que no
  esté en z, y la vuelve a ocultar tras `wm_geo_olvidar`. Una ventana integrada como
  pestaña en otro grupo dejaba su superficie congelada encima, y ni `Alt+D` la quitaba.

Comprobar: el mismo método de `Alt+D` dos veces con `--wm-args --escena-cpu` (0 píxeles).

Rellenar: `bytes_fill_u32` del runtime de Sal escribe de 4 en 4 bytes y es unas
30 veces más lento que `bytes_copy` (memcpy). `rellenar_rect` rellena 16 píxeles,
los duplica con copias dentro de la fila (`fila_rellenar_u32`) y copia esa fila a
las demás. No vuelvas a llamar a `bytes_fill_u32` por filas en rutas calientes.

## Errores frecuentes

- Olvidar `cargo xtask sal-build` tras editar `.sal` → rootfs desactualizado en QEMU.
- `wm_drenar_input` NO debe volcar `st` a la tabla tras procesar la entrada: deshacía cada arrastre.
- El repintado completo es caro: `fuente_dibujar` relleno por celda y rectángulos redondeados por filas
  (de ~750 ms a ~80 ms por fotograma); no vuelvas a píxel-a-píxel en rutas calientes.
- Letra: TrueType rasterizada en tiempo de ejecución (`ttf.sal`, algoritmo de font-rs en
  `Float`; sin libm: `floor`/`ceil`/`abs` a mano). `Fuentes.cargar(nivel)` crea una caché en
  modo celda de DejaVu Sans Mono (el avance de «M» llena la celda; cajas U+2500–259F
  estiradas de borde a borde) y su puntero circula como «psf»: `fuente_dibujar` la reconoce
  por la marca `TTFC`. `Fuentes.ui(nivel)` es DejaVu Sans proporcional (con kerning) para
  barra, títulos y menús (`wm_texto`, `wm_texto_titulo`), mezclada con lo ya pintado. Cada
  glifo se rasteriza una vez por caché. Sin los .ttf se cae a las Spleen. Compararlo con
  FreeType: `python3 tools/ttf-prueba/comparar.py` (PNG en `target/ttf-prueba/`). Ojo: las
  `spleen-6x12/16x32/32x64` son PSF2 estándar que `fuente.sal` lee mal y `spleen-12x24`
  está corrupta. En Sal, una expresión que empieza por `(` tras un bloque se lee como
  llamada al bloque («only direct calls supported»): asígnala antes a una variable.
- Esquinas suavizadas: la cobertura de un píxel es `rr_cov16` (`superficie.sal`, 0..16);
  la CPU la aplica por tramos de fila y `lxdde/ports/nouveau/gprim.cu` por píxel, con la
  misma aritmética entera. Tocar una sin la otra rompe `python3 tools/gpu-prim/validar.py`
  (dos oráculos: fuente de 1 bit y de cobertura; tiene que dar 0 píxeles distintos) y
  después hay que regenerar el SASS con `python3 tools/gpu-prim/cubin.py`.
- Sombra de ventanas: primitiva `esc_k_sombra` (distancia al rectángulo redondeado),
  sólo sobre fondo recién pintado (repintado completo o región). `wm_pintar_marco_s(…, 0)`
  al repintar una ventana suelta sin fondo: se mezcla con lo que hay debajo y repetirla
  la oscurece.
- Romper alineación de offsets en mensajes de 32 B entre Sal y Rust.
- Pruebas guest que ejecutan `soso-wm` en background (`&`) → timeouts en xtask.
- Asumir GPU: en QEMU el compositor puede caer a blit CPU/SHM; path VRAM requiere lxdde
  (skill **soso-gpu**).
- Cursor en los bordes: `wm_pintar_cursor_buf` debe recortar ancho/alto como la
  captura y restauración del fondo. Dibujar el cursor completo en el extremo
  derecho/inferior cruza filas o termina en `bytes: out of bounds` y mata el WM.
  Regresión host: `escritorio/tests/cursor_bordes.sal`.
- Para comprobar entrada desde fuera de QEMU, usar la tableta USB absoluta.
  PS/2 es relativo y no sincroniza la posición del cursor del host al entrar.
  QMP no sustituye comprobar salida/reentrada y pérdida/recuperación de foco
  de la ventana GTK; verificar también las cuatro esquinas.
- Terminal vacía al abrir: comprobar que `spawn_io_full` inicialice a cero todos
  los campos opcionales de `SpawnIo` (incluido `cwd_len`) y que el WM no integre
  un panel si `spawn_io_full` devuelve error. `term_capa` debe devolver el `Bytes`
  dueño, no sólo su puntero, y cada panel debe conservar ese dueño. Regresiones:
  `escritorio/tests/term.sal` más apertura, escritura y cambio entre dos PTY
  en QEMU; confirmar que el contenido inicial siga visible al volver al panel.
