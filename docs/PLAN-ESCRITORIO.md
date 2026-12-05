# Plan escritorio: `soso-wm` en Sal

Gestor de ventanas gráfico en Sal con terminales sobre PTY, clientes vía TCP
`127.0.0.1:7430` y superficies en memoria compartida. Skills Cursor/Claude:
**`soso-wm`** (WM) y **`soso-comp`** (compositor GPU `:7432`).

## Frontera

El escritorio vive en `escritorio/` (código, pruebas, `build.sh`) para poder separarlo en su
propio repositorio. Qué toma de soso y qué le da, cómo se vigila y los pasos para separarlo:
[`escritorio/CONTRATO.md`](../escritorio/CONTRATO.md).

## Fases

| Fase | Estado | Contenido |
|------|--------|-----------|
| W1–W3 | Hecho | Dueño FB, entrada exclusiva, `SYS_FB_PRESENT_RECT`, PTY, SHM |
| S0 | Hecho | Operadores Int, tipo `Bytes`, builtin `syscall` (repo `../sal`) |
| S1 | Hecho | `escritorio/src/`: `soso.sal`, superficie, utf8, fuente PSF2 |
| S2 | Hecho (host) | `term.sal`: scroll, historial, redimensionado; `utf8.sal` estricto; Spleen PSF2 en `/lib/fonts/`; pruebas en `escritorio/tests/` vía `cargo xtask check` |
| S3 | Hecho (host) | Ventanas/mosaico sin empaquetado en API; `tabla.sal` acumulador 32 B; clics/arrastre en `wm.sal`; `proto.sal` + `cargo test -p soso-wm-proto` |
| S4 | Hecho (build) | WM: ≤8 PTYs, barra, ratón, mosaico Alt+T, acumulador cliente, `--prueba` imprime `soso-wm: prueba OK`; guest: `cargo xtask test` |
| W6 | Hecho | `crates/soso-wm-proto`, `libsoso::ventana`, `soso-web --grafico` (Danio bajo demanda en WM) |
| W7 | Hecho | `init test` pty/shm; xtask usa `--prueba` sin `&` en sosh |
| WM+web | Hecho | Bucle WM (`wm.sal`), `demo-cliente`, `soso-web` en ventana SHM + E2E xtask |
| W8 | Hecho | Navegador de lectura: motor CSS (flex/grid/float/position, @media), PNG, formularios, 4 pestañas, marcadores, cromo URL, Alt+W / `--prueba-web` |
| W9 | Hecho | Lanzador (`lanzador.sal`): menú Aplicaciones (Terminal, Web, Archivos, Salir), accesos directos Terminal/Web; cliente `soso-files` (`getdents`, SHM, DANIO) |
| W10 | Hecho | Tema oscuro/claro (`tema.sal`), barra y menú translúcidos, marcos redondeados, 5 fuentes Spleen (`fuentes.sal`); menú «Modo claro/oscuro» y **Alt+D**; **Ctrl+/-** escala app con foco, **Ctrl+Mayús+/-** escala WM; protocolo `op TEMA`/`op ESCALA`, offsets VENTANA 24/28 |
| W11 | Hecho | Marcos redondeados, arrastre, redimensionado por bordes, maximizar/minimizar, doble clic, lista de ventanas en la barra, resaltado, Alt+F / Alt+N, `scripts/wm-probe.py` |
| W12 | T0–T1 hechas | Pestañas, integrar/sacar ventanas, nueva pestaña de la misma app y escritorio sobre GPU: [`PLAN-PESTANAS.md`](PLAN-PESTANAS.md) |
| W13 | Hecho | Barra: modo de composición **GPU**/**CPU** (gris) a la izquierda de la batería, repintado al enganchar o perder el compositor y al cambiar `comp_gpu_ok`; `--escena-cpu` declara `gpu_ok=1` y por eso muestra «GPU». Kernel: los búferes de GPU de un espacio de direcciones muerto se liberan en la siguiente llamada (antes llenaban la tabla de 512 slots y el compositor caía a CPU). Detalle de uso en [`MANUAL-USUARIO.md`](../MANUAL-USUARIO.md) |

## Atajos (`soso-wm`)

- Alt+Intro — terminal nueva  
- Alt+Tab — siguiente ventana  
- Alt+Q — cerrar ventana  
- Alt+T — flotante / mosaico  
- Alt+W — abrir `soso-web --grafico --local /var/paquetes/soso-web/share/ejemplo/web-prueba.html`  
- Ctrl+Mayús+T — nueva pestaña de la misma aplicación; Ctrl+Tab / Ctrl+Mayús+Tab — pestaña siguiente/anterior; Alt+1…9 — ir a la pestaña; Alt+Q — cerrar pestaña; Alt+Mayús+Q — cerrar ventana  
- Alt+F — maximizar/restaurar; Alt+N — minimizar  
- Alt+D — alternar tema claro/oscuro (WM, terminal, clientes)  
- Ctrl+**+** / Ctrl+**-** — tamaño de letra de la ventana con foco (5 niveles; en teclado US usar Ctrl+**=** para subir la app)  
- Ctrl+Mayús+**+** / Ctrl+Mayús+**-** — tamaño de letra del WM (barra, menú, títulos)  
- Alt+Mayús+E — salir a consola  
- Ctrl+Alt+Retroceso — mata al dueño de pantalla (kernel)
- Vigilante: el WM llama a `SYS_FB_KEEPALIVE` (104) en cada tick con 5000 ms de plazo; si deja de dar señales de vida, el scheduler mata **sólo su grupo de procesos** y recupera la consola de texto

## Pruebas

- Host: `cargo xtask check` o `python3 escritorio/tests/probar_host.py` (terminal, utf8, ventanas, lanzador, files_path, files_dirent, proto, fuente)
- Guest: `init test` (pty + shm), `soso-wm --prueba` y `soso-wm --prueba-layout` en `cargo xtask test`
- Visual opcional: `cargo xtask fb-shot`
