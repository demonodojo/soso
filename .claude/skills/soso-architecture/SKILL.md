---
name: soso-architecture
description: >-
  soso OS architecture — kernel layout, sosofs CoW filesystem, syscalls,
  userspace ABI, networking, SSH stack and coding constraints. Use when
  modifying kernel/, crates/, user/, xtask/, adding features, syscalls,
  drivers, understanding how components interact, or identifying and resuming
  soso plans that are not automejora. Escritorio Sal: skills soso-wm, soso-comp.
  GPU NVIDIA: skill soso-gpu. WiFi iwlwifi: soso-wifi. Live USB e instalación:
  soso-live. Actualizaciones: soso-update.
  Automejora, OpenCode, Txx, SI-*: skill soso-self-improvement.
  Page fault recurrente en soso-update / GitHub en placa: skill soso-pf-red.
---

# soso — Architecture

Learning OS in Rust. **10/10 phases complete.** Bare-metal x86_64 on QEMU q35.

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

## Planes, subplanes y seguimiento

Al ejecutar, retomar o consultar un plan, leer
[Identificación y seguimiento de planes](references/planes.md). Ahí están el
mapa de planes del repositorio, la relación padre → índice → catálogo → ficha,
los estados y el procedimiento de cierre con evidencia. Las fases históricas
de arquitectura no determinan el estado de los planes actuales.

Para automejora (OpenCode, Txx, SI-*): skill **`soso-self-improvement`**.
No seguir el plan padre desde aquí.

## Workspace layout

```
soso/
├── kernel/           # no_std kernel (x86_64-unknown-none, outside root workspace)
├── boot-shim/        # UEFI: BOOTMARK, buzón install/OTA, chainload bootsoso.efi
├── xtask/            # build image, mkfs, QEMU, live USB, integration tests
├── lxdde/            # DDE C: nouveau, iwlwifi, e1000e → liblxdde.a
├── crates/
│   ├── sosofs/       # CoW FS (no_std + "std" feature for host tests)
│   ├── sosomfs/      # model shards FS (VFS RO; import atómico SYS_SOM_*)
│   ├── soso-abi/     # syscall numbers, Stat, Dirent, errno
│   ├── acpi-aml/     # copia de `acpi` 6.1.1: intérprete AML (EC, sin pánicos)
│   ├── soso-bateria/ # batería/cargador por ACPI sobre acpi-aml (kernel y host)
│   ├── gptdisk/      # GPT: leer/reubicar/reescribir tablas
│   ├── xhci-nostd/   # xHCI + USB BOT (live stick)
│   ├── soso-llm-core/  # inference runtime (host + userspace)
│   ├── sosomodel/    # .som manifest/index/shard format
│   ├── gguf2som/     # GGUF → .som (llama/MoE/Qwen/MLA)
│   ├── soso-http/    # HTTPS client (Range)
│   ├── soso-web-core/# HTML → texto / layout gráfico
│   ├── soso-audio/   # DSP captura / WAV
│   ├── soso-gpu/     # ABI GPU userspace
│   ├── soso-update-core/ # manifest, pack, mailbox OTA
│   └── block-dev/    # BlockDevice trait (virtio-blk, host File)
├── tools/
│   ├── mkfs-soso/    # rootfs dir → sosofs image + SSH keys
│   ├── mkfs-sosomfs/ # model tree → models disk image
│   ├── mkmodel-soso/ # modelos sintéticos tiny / tiny-moe / …
│   ├── convert-gguf/ # GGUF → .som
│   ├── convert-whisper/ # ggml Whisper → .som ASR
│   ├── cuda-proxy/   # L6-H TCP → llama-server
│   ├── gsp-hostcheck/ / iwl-hostcheck/  # parsers C en host
│   └── ssh-proto/    # host prototype (phase 9), isolated
├── user/             # libsoso, init, sosh, soso-llm/voz/web/hf/update, coreutils
└── rootfs/           # source tree embedded into disk by mkfs-soso
```

Skills de dominio: **`soso-dev`** (build/test), **`soso-wm`** (gestor Sal `:7430`),
**`soso-comp`** (compositor GPU `:7432`, GSCEN), **`soso-gpu`**, **`soso-wifi`**,
**`soso-live`** (USB/instalación), **`soso-update`** (OTA y vuelta atrás),
**`soso-self-improvement`** (OpenCode / Txx / SI-*), **`soso-user-manual`**,
**`soso-release`** (publicar versión: `/publicar-release`).

Docs operativos: [`docs/GUIA-OPERATIVA.md`](../../docs/GUIA-OPERATIVA.md),
[`docs/ESTADO.md`](../../docs/ESTADO.md), [`docs/HW-MATRIX.md`](../../docs/HW-MATRIX.md).

## Kernel (monolithic)

- Ring 0: drivers, FS, network, SSH — el kernel **no** se desaloja a sí mismo
- Ring 3: ELF, round-robin **preemptivo**; SMP userspace (`-smp N`, `ncpu` en
  `ThreadPool`). Con `-smp 1` no hay workers (`want == 0`)
- **spawn, not fork** — one PML4 per process, static ELFs at `0x400000`
- Entry: `syscall`/`sysret` (MSRs STAR/LSTAR)

### Syscalls principales

`exit, read, write, open, close, seek, stat, getdents, mkdir, unlink, spawn, wait, sbrk, sleep_ms, halt, mmap, munmap, pipe, spawn_io, chdir, getcwd, meminfo, netinfo, ping, pslist` (+ GPU, TCP, hilos, WiFi). `SYS_HALT` arg 0 apaga, arg 1 reinicia (`/bin/halt`, `/bin/reboot`, kshell `halt`/`reboot`). En QEMU el apagado sigue siendo isa-debug-exit (código 33); en placa, S5 del FADT (`_S5_` en DSDT/SSDT). El reinicio es el registro RESET del FADT, luego i8042, puerto `0xCF9` y triple fault.

- **Instalación / ESP:** syscalls y huecos 8.3 — skill **`soso-live`** (`disk_*`, `bootreq_*`, `upd_*`, `espfat`)
- **OTA, transacción y vuelta atrás:** skill **`soso-update`** (`txn_*`, `SYS_TXN_LOCK`, `txnaplica`, puntos)
- **Framebuffer / entrada:** `fb_info=62`, `fb_set_mode=63`, `fb_present=64`, `input_poll=65` (modo gráfico userspace). `input_poll` sondea el puntero antes de copiar la cola: PS/2 auxiliar (IRQ 12 y el mismo vaciado que la IRQ 1), USB HID (relativo o absoluto según el report descriptor; p. ej. `usb-tablet` en QEMU) e **HID-over-I2C** en placa (`acpi_hid_i2c` + `hid_i2c`/`i2c_dw`, touchpad `PNP0C50`). Informes absolutos mapean X/Y lógicos al tamaño del framebuffer (`mouse::apply_hid_pointer`). `INPUT_MOUSE_MOVE` lleva la máscara de botones en `button`; el puntero nace en el centro del framebuffer
- **Espera por eventos:** `esperar=115 (lista, n, plazo_ms)` — duerme hasta que alguna de `n` (≤ 64) entradas `u32` (un fd, o `ESPERAR_ENTRADA` para la cola de `input_poll`) tenga algo que leer o venza el plazo (0 = sólo mirar, `u64::MAX` = sin plazo). Marca las listas con `ESPERAR_LISTO` y devuelve cuántas. Listo = datos, fin de flujo, conexión pendiente en un listener o un PTY sin procesos vivos con esa consola; un fd que no sirve cuenta como listo. Estado `WaitingEventos` (fuentes en `Process::espera`, `task/espera.rs`; `ps` lo muestra como «eventos»); el planificador las mira en cada pasada y una señal lo despierta con `EINTR`. Lo usa soso-wm en vez de un tick de 10 ms
- **WiFi:** `wifi_scan=56`, `wifi_status=57`, `wifi_connect=58` — detalle en **`soso-wifi`**
- **Red:** `netinfo=87` — IPv4/MAC/pasarela de la NIC activa (`/bin/ip`, kshell `ip`; 24 bytes, no se amplía porque los binarios del rootfs antiguo lo asumen); `netcfg=96` — `NETCFG_ESTADO` rellena `NetDetalle` (carrier, motivo, lease, DNS), `NETCFG_ESTATICA` (texto `a/p [gw ip] [dns ip]`), `NETCFG_DHCP`, `NETCFG_MEDIO_AUTO`; `fsinfo=88` — bloques totales/libres del sosofs raíz (comprobación previa de OTA); `ping=89` — ICMP Echo (`/bin/ping`, kshell `ping`); `pslist=92` — tabla de procesos (`/bin/ps`, kshell `ps`)
- **Batería:** `bateria=116` — `(out: *mut Bateria, modo)`, banderas `BAT_*` y mW/mWh/mV (`/bin/bateria`, indicador del WM). `drivers/bateria.rs` carga **la primera vez que alguien pregunta** (no en el arranque) la DSDT y las SSDT en el intérprete AML de `crates/acpi-aml` (copia de `acpi` 6.1.1 con acceso a `EmbeddedControl`, `Store` en elementos de paquete y errores en vez de `panic!`/`todo!`), vía `crates/soso-bateria`. Busca `PNP0C0A`/`ACPI0003`/`PNP0C09`, puertos del EC por ECDT o `_CRS`, llama a `_REG(3,1)` y lee `_BIX`/`_BIF`, `_BST`, `_PSR` como mucho cada 5 s. EC con plazo de 20 ms por paso y 60 s de reposo si no contesta. `BATERIA_SIN_ESPERAR` devuelve la última lectura o `-EAGAIN` sin cargar ni esperar (lo usa el WM). Nativo: 580 KiB de AML en ~5 ms; bajo TCG, ~1,3 s la DSDT de QEMU. Pruebas: `cargo test -p soso-bateria` (SSDT sintética con EC), `--example host DIR` (DSDT/SSDT + `ec.bin` reales de Linux), `--example ssdt` + `SOSO_QEMU_ACPITABLE` para QEMU
- **Audio:** `audio_open=59`, `audio_read=60`, `audio_close=61` (HDA, `drv-hda`)

- **Pipes/redirecciones:** sosh usa `pipe` + `spawn_io`/`spawn_io_full`; hijos heredan cwd del padre; fd 3 = registro (`Fd::Log`, ring `applog`, `SYS_LOG_READ=86`, `logln!`); redirecciones `N>`, `N>>`, `N>&-` y `N>&M` (p. ej. `2>&1`) para N=0–3. `2>&1` se resuelve **después** de abrir el resto, así que `cmd 2>&1 >f` y `cmd >f 2>&1` hacen lo mismo. Encadena `;`, `&&` y `||`. Expande `*`/`?` sólo en el último componente del camino. Rechaza `&` y `$`. `cat`/`grep`/`hexdump` leen stdin **sin argumentos** (o con `-`); el pipe cierra y `read` = 0. `grep`: subcadena literal (un patrón que sólo tiene sentido como regex se rechaza; `-F` lo fuerza), códigos 0/1/2, `--include`/`--exclude` contra el **nombre**, y un binario que coincide se anuncia (`-a` vuelca; coincidir sigue siendo 0). Un filtro que no deja ficheros es código 1, no lectura de stdin
- **`rm`:** sin `-r` es `unlink` (fichero o directorio vacío; con contenido → `ENOTEMPTY`). `-r`, `-R` y `--recursive` leen el directorio con `getdents`, copian los nombres y borran de dentro hacia fuera: no desligar mientras el fd sigue abierto, porque el árbol de dirents se mueve. Rechaza el inodo de `/` antes de recursar (`rm -r ..` y `rm -r /tmp/..` normalizan a `/` en `path::abs_path`). El `rm` de la kernel-shell (`kshell.rs`) sigue siendo una sola ruta, sin `-r`
- **Señales (`kernel/src/task/senal.rs`):** HUP, INT, QUIT, KILL, USR1, USR2, PIPE, ALRM, TERM, CHLD, CONT, STOP, TSTP y WINCH (números Linux, tabla `NOMBRES_SENALES` en soso-abi). Syscalls `sigaction=107` (sig, manejador, flags=0, restaurador), `sigreturn=108`, `sigprocmask=109`, `sigpending=110`, `alarm=111` (ms), `waitpid=112` (pid/-pgid/-1/0, `WNOHANG|WUNTRACED|WCONTINUED`, devuelve `waitpid_pack`); `wait` sigue con su codificación vieja. Acciones por espacio de direcciones, máscara y pendientes por hilo; `spawn` empieza limpio (ni lo ignorado se hereda: sosh ignora TSTP/QUIT y sus hijos no deben), `thread_spawn` copia. Por defecto: terminar 128+n, ignorar CHLD/WINCH/CONT, parar STOP/TSTP (`senales.detenido`, el elector lo salta; `ps` → `parado`); PID 1 sólo atiende KILL. **Un solo punto de inyección**: `entregar_pendientes` en `schedule_inner` arma el `SigFrame` (regs + `FpuArea`) bajo la zona roja con `rsp%16==8` y `[rsp]`=restaurador; llegan ahí el bloqueado despertado con `EINTR` (`interrumpir_bloqueo`; sin `SA_RESTART`), el desalojo forzado del temporizador (`desalojar_si_toca`) y la salida de syscall (`al_volver_de_syscall`, filtrada por el atómico `senal::QUIZA`). `sigreturn` valida rip/rsp, rflags, cabecera XSAVE y MXCSR (`fpu::imagen_valida`) o mata con 255. Ojo: con un core, `desalojar_si_toca` cuenta como «otro» a dormidos/futex con plazo vencido y lectores de tty con entrada; si sólo mirara `Runnable`, un proceso en plena CPU no soltaba nunca el core a un padre dormido. Generadores: `kill`, tty ISIG (0x03 INT, 0x1A TSTP, 0x1C QUIT en serie, PS/2, USB, SSH y PTY vía `senal_de_tecla`/`SENALES_TTY`; con teclado exclusivo del framebuffer sólo Ctrl-C, y va **sólo al dueño de la pantalla** (`FB_SIGINT`), no al grupo en primer plano: el WM lo ignora y la tecla llega a su terminal), CHLD al padre al morir/pararse/continuar, PIPE al escribir en tubería sin lector (no en sockets), ALRM, WINCH al cambiar el tamaño de un PTY. Un `spawn` en un PTY sólo abre sesión nueva (`session_leader`, con primer plano) si quien lanza no está ya en ese PTY: antes lo hacía con cada programa lanzado desde una terminal del escritorio, que quedaba como «shell en primer plano» (Ctrl-Z no lo paraba, Ctrl-C le daba `EINTR`). Se conserva el caso viejo para la shell líder en primer plano **con SIGINT en SIG_DFL** (`EINTR`/`sigint_pendiente`), para que un sosh antiguo sobreviva a una OTA de sólo kernel; el sosh actual captura SIGINT (`libsoso::senal::capturar`/`tomar`) y hace control de trabajos (`jobs`/`fg`/`bg`, Ctrl-Z). `/bin/kill` (`-l`, `-s`, `-N`, `-NOMBRE`, pid negativo = grupo). Fuera: señales síncronas de CPU (los fallos siguen siendo 255 por notifybug), `SA_RESTART`, sigaltstack, SIGTTIN/TTOU, SIGHUP al cerrar SSH (`kill_console` mata). Ctrl-D (VEOF) en la tty: `read` = 0 si la lectura iba vacía; con datos pendientes los entrega y consume el VEOF (`0x04` no llega a userspace). **SIGTERM** mata también a procesos bloqueados (143); `SIGKILL` → 137. `askd` va en su propio grupo y, al ver el socket cerrado, deja de generar sin soltar el modelo. **Ctrl+Alt+Retroceso:** aviso diferido (`FB_CAD`); el scheduler mata con `SIGKILL` al grupo del dueño del framebuffer y `release_owner_if` repinta la consola de texto desde `text`/`attrs` (`volver_consola`: el dueño pinta en el mismo shadow). La consola vuelve igual con cualquier final del dueño, también `exit` normal, falta o pánico (`exit_current`), y el scheduler suelta un dueño que ya no vive (`soltar_pantalla_sin_dueno`). Ctrl+Alt+Supr es alias (PS/2 `0x53`, HID `0x4C`). PS/2 y USB (Alt izq `0xE2`, Retroceso HID `0x2A`). Con la pantalla en modo gráfico, `drivers/diag_entrada.rs` vuelca cada 5 s al registro del kernel una línea `diag-entrada:` (IRQ 1, bytes i8042 por IRQ/sondeo/aux, IRQ e informes HID USB, CAD, eventos dentro/fuera de la cola, `input_poll`, dueño y edad de su señal de vida) y otra con el pid y las vueltas de planificador de cada CPU; lo escriben la BSP y `input_poll`, el que llegue antes. `linea::Lector`: `read` = 0 en línea vacía → EOF (sosh/`ask` REPL); con `EINTR` sólo corta la línea si la señal capturada fue SIGINT
- **Crash de userspace (2026-11-16).** Las excepciones fatales de ring 3 usan `kill_current` y salen con 255; el panic handler de `libsoso` registra `PanicInfo` en fd 3 y usa 101 con rsp para guardar candidatos de retorno de la pila. `wait` despierta al padre y `sosh` intenta `/bin/notifybug --auto-crash` sin bloquear el prompt. PID 1 hace lo mismo si cae `sosh`. El POST necesita `/etc/notifybug.conf` con PAT Issues; nunca incorporar el token al rootfs.
- **Escritura:** `open(O_WRONLY)` → buffer en kernel; `create_file` en sosofs al `close()`
- **Rutas:** `task/path.rs` resuelve relativas contra `Process.cwd` (default `/`)
- **Raíz por proceso (socker, C0–C1 de [`PLAN-CONTENEDORES.md`](../../docs/PLAN-CONTENEDORES.md)):** `Process.raiz` (ruta real, vacía = sistema). `resolve_user_path` → `path::abs_path_raiz(raiz, cwd, ruta)` antepone la raíz y normaliza con suelo en ella (`..` no baja); `cwd` se guarda **virtual** (`chdir` comprueba en la real, `getcwd` devuelve la virtual). Excepción única: `/models` (`path::sin_raiz`). La raíz nueva llega en los args 2–3 de `SYS_SPAWN_IO` (no en `SpawnIo`; libsoso `spawn_io_raiz`); en `spawn_console_io_cwd` el ejecutable, el `PATH` y el `cwd` del hijo se resuelven **dentro** de ella. Se hereda en spawn e hilos. No encierra lo que no va por ruta (disco crudo, red, FB, GPU). Cliente: `/bin/socker` + `crates/socker-core`; pruebas `socker: raíz propia` y `socker: vista de pids/tope de memoria/cuota de cpu/parar mata el grupo/capas/logs -f/red/disco/redext/nombre` del shard sys. **C1:** topes por `Process`/grupo en los args 4 (`r10`, `mem_tope_paginas`) y 5 (`r8`, `cpu_pct`) de `SYS_SPAWN_IO` (0 = heredar/sin tope; `spawn_io_raiz_topes`): `sys_sbrk`/`sys_mmap`/`sys_mremap`/`sys_shm_map` y el fault-in cobran contra `AddrSpace.paginas` (`AtomicU64`, actualizado en `map_page`/`unmap_page`) y devuelven `ENOMEM`; cuota CPU con ventana de 1000 ms (`VENTANA_CPU_MS`, presupuesto en ms, tick 1 kHz) — el planificador salta a los agotados y recarga al cambiar de ventana. Vista de PIDs: `contenedor` = pid real del primer proceso con raíz nueva y su `pid_vista=1`; los demás reciben el siguiente libre por orden de nacimiento (`siguiente_vista`); traducida en `getpid`, `waitpid`, `sys_pslist`, `sys_tcp_peer_pid`, `sys_shm_grant` y retornos de spawn; `kill` a un PID del host → `ESRCH`. La semilla con raíz nueva nace líder de su grupo/sesión (`pgid=sid=pid`) para que `socker parar` mate el grupo entero. **C2 (capas):** `Process.capas: Vec<String>` (solo lectura, abajo→arriba) heredable; la resolución vive en `kernel/src/task/capas.rs` (`buscar`/`copy_up`/`borrar`/`entradas`), no en `vfs.rs`; escritura manda y copy-up previo a escritura; whiteouts en `.socker-ocultos/.w-<nombre>` de la capa de escritura (ocultos en `getdents`, que fusiona). Transporte sin registro nuevo: el argumento de raíz de `SYS_SPAWN_IO` viaja multilínea (escritura, luego capas; `spawn_io_raiz_topes_capas` en libsoso); el cliente viejo pasa una línea. Manifiesto `SOCKER v2` con `capa=` (`socker_core::capa_valida`); `socker --imagen`/`imagen instalar` a `/var/imagenes/`; con imagen la escritura nace vacía salvo `--base`. Aceptado: paso guest `socker: capas` **C3 (bucle local propio):** `UserTcp.contenedor`/`UserUdp.contenedor` etiquetan cada socket de usuario con `Process.contenedor` (0 = host; se lee con `current_contenedor()` **antes** del candado de red). `TcpTable::find_listener(puerto, contenedor)` y `UdpTable::entregar` (filtro por contenedor del remitente) sólo cruzan dentro del mismo contenedor; `tcp_listen`/`udp_bind` a 127.x competen sólo dentro de él. La NIC/IP/smoltcp siguen compartidos: dos contenedores no escuchan el mismo puerto hacia fuera (salvo C5, con IP propia). Prueba: paso `socker: red`. **C5 (IP propia):** `ip: [u8; 4]` en el manifiesto (0.0.0.0 = sin IP, sólo se escribe si ≠0) y `--ip A.B.C.D` en CLI; transporte como línea `ip=<a.b.c.d>` tras `disco=` en el bloque de raíz. `Process.ip_contenedor` heredable como `mem`/`cpu`/`disco`; el registro de la semilla en `NetStack.redes_contenedor` añade el alias con el prefijo del host en la **única** `Interface`. Los alias activos se reaplican al configurarse DHCP, estática o fallback. TCP liga a `UserTcp.bind_ip` y entrega por esa dirección. UDP entrega a los sockets con esa IP que pertenecen a una semilla registrada. `netinfo` devuelve la IP del llamante. Prueba guest: `socker-prueba redext`/`redext-conecta`, paso `socker: redext` (dos contenedores, mismo puerto 18501, IPs 10.0.2.16/.17). **C6 (nombre resoluble):** línea `nombre=<nombre>` tras `ip=` en el bloque de raíz (sólo si hay IP propia; `nombre_valido_bloque` en `sys_spawn_io`); `Process.nombre_contenedor` heredable como la IP; `registrar_red_contenedor` asocia el nombre a la IP mientras haya procesos vivos. `dns::resolve_hostname` consulta esa asociación antes que el DNS externo. TCP encuentra al listener por `bind_ip` aunque otro lanzamiento use una vista de PIDs distinta. Prueba guest: paso `socker: nombre` (`redext-nombre`/`resuelve`).
**C7 (red propia):** `--red propia` y `--publicar HOST:CONT` seleccionan una subred virtual /30 persistente por nombre y publicaciones TCP. `SOCKER v3` guarda la configuración con `red=` y `publicar=`; el bloque de raíz de `SYS_SPAWN_IO` añade la IPv4 privada con `ip=`. `NetStack.redes_contenedor` registra las subredes para resolución local y entrega por dirección. Las conexiones internas buscan el listener por IP y puerto privado. smoltcp escucha los puertos publicados en la IP del sistema, y las conexiones de salida usan esa misma IP. `UdpTable::asegurar_nat` abre un puerto efímero para responder al socket virtual. Lee la configuración del proceso antes de bloquear la red. Prueba guest `socker: red propia` en el shard sys.
**C8 (vida de la red):** cada semilla con IP mantiene un `Arc` en `Process.vida_red` que heredan los procesos e hilos. Las salidas y señales terminales sueltan esa referencia al eliminar el proceso o convertirlo en zombi. `NetStack.redes_contenedor` guarda una referencia débil por semilla. `retirar_redes_extintas` retira las entradas vencidas y sus alias en el sondeo y en las operaciones de red, sin tomar `PROCS`. Otro lanzamiento con igual nombre, IP y modo puede convivir con una semilla viva. Una dirección o nombre ocupados por una red distinta devuelven `EADDRINUSE`. Prueba guest: `socker: ciclo de vida de red`.
**C11–C17 (volúmenes y Compose).** El bloque de raíz de `SYS_SPAWN_IO` incluye `vol=destino|origen` y, para redes privadas, `servicio=` y `privada=proyecto:red`. DNS, TCP y UDP consultan la pertenencia de la semilla en el registro C8. La variante `exec=PID` permite al host iniciar otro proceso con el contexto de la semilla viva y esperar su salida. El parser de YAML y `.env` vive en `crates/socker-core/src/compose.rs`. El supervisor de `user/socker/src/compose/supervisor.rs` aplica reinicio y salud por servicio. Ver [plan y evidencia](../../../docs/PLAN-CONTENEDORES.md) y [manual](../../../MANUAL-USUARIO.md#socker-compose-c12).

**C4 (cuota de disco dura):** `disco_mib` en el manifiesto, `--disco MiB` en CLI (0 = sin cuota, sólo se escribe si ≠0); transporte como línea `disco=<bytes>` al final del bloque de raíz de `SYS_SPAWN_IO` (tras las capas, separado en `sys_spawn_io` antes de validarlas). `Process.disco_tope_bytes` heredable como `mem`/`cpu`. Conteo del árbol escribible en `capas::ocupado` (suma `size` de `FT_FILE` vía `vfs::resolve`/`stat_inode`/`read_dir`, ignora `.socker-ocultos`); las capas RO no cuentan. Puertas `ENOSPC` en publicación (`WriteBuf` con corte parcial al cerrar, `StreamWrite` al vaciar, conversión prefijo) y en `pwrite`/`truncate`/`ftruncate` crecientes — sólo el crecimiento neto. **Abrazo mortal cazado:** `PROCS` no es reentrante y `with_fd` ya lo retiene; pedir la cuota desde dentro colgaba la máquina. La foto `(tope, raíz)` se toma **fuera** de todo `with_current`/`with_fd` (`disco_actual` con `try_lock`, «sin cuota» si no puede) y se pasa a `comprobar_cabe_disco`/`flush_stream_write`/`volcar_si_es_el_ultimo`/`convert_writebuf_to_stream`; al morir el proceso no hay foto posible y el volcado publica tal cual (los `write` ya cortaron). Prueba guest: `socker-prueba disco` con `--disco 1` y base vacía (el binario copiado dentro cuenta contra la cuota).

- Sin permisos Unix

### Key subsystems

| Module | Role |
|--------|------|
| `arch/` | GDT/TSS, IDT (incl. NMI/#MC), PIC+PIT 100 Hz, paging; `irq` soft path (net/wifi/hid/hda) |

El timer LAPIC de la BSP late a `pit::HZ_SERVICIO` (1 kHz) para sondear la red
cada milisegundo; sólo uno de cada 10 latidos cuenta tick (`pit::ticks`),
desaloja y descuenta rodaja, así que jiffies/alarmas siguen a 100 Hz.
| `drivers/kbd.rs` | PS/2 + USB HID → cola tty; `poll_devices` también llama `hid_i2c::poll`; mapa **es** por defecto (`keymap.rs`), AltGr, teclas muertas |
| `drivers/hid_i2c.rs` | Touchpad HID-over-I2C; atención por GSI o `amd_gpio` (GpioInt); sondeo de respaldo |
| `drivers/amd_gpio.rs` | AMDI0030 mínimo: flanco en un pin → soft path `hid_i2c::poll` |
| `drivers/i2c_dw.rs` | Maestro I2C DesignWare (AMDI0010) para lecturas registro de 16 bits |
| `arch/acpi_hid_i2c.rs` | DSDT/SSDT: `AMDI0010`/`AMDI0030`, `PNP0C50` + Interrupt/GpioInt |
| `drivers/hda.rs` | HDA captura; MSI/INTx wake + INTCTL; soft path ack STS |
| `drivers/fb.rs` | Consola GOP: buffer UTF-8 con glifos Latin-1 + €. Shadow en RAM → GOP **WC** (`arch/pat.rs` entrada 1 + `mm::set_write_combining`), copia `movntdq` + `sfence`, *jump scroll* de `rows/4` en ráfagas (<200 ms entre scrolls) con un solo `flush_all`. Ver «Consola GOP» abajo |
| `drivers/` | serial, pci, dma, registry; drivers opcionales vía features `drv-*` |
| `drivers/pci.rs` | ECAM + MSI-X. `devices()` = foto cacheada del bus (usar esta); `enumerate()` reescribe BARs, sólo en arranque |
| `drivers/espfat.rs` | Ficheros 8.3 contiguos en la ESP del disco de arranque. La lógica FAT está en **`crates/espfat-core`** (no_std, sobre un trait de sectores): la misma sirve para la ESP **del destino** de una instalación, que es otro volumen sin montar. Incluye `borrar` (entrada de directorio **antes** que la cadena: al revés, un corte deja dos ficheros sobre los mismos clusters) |
| `drivers/modo.rs` | Identidad `live`/`installed` (`SOSOMODE.TXT`), leída **antes de montar sosofs**. `fatlog` se apaga sólo con identidad explícita, propia e `installed`; ante la duda se conserva el log de la ESP |
| `drivers/logfs.rs` | **Logs nativos en sosofs** (U1): `/var/log/{kernel,aplicaciones,actualizaciones}.log`. Rings con **cursor monotónico** (`crates/soso-log-core`) — `len()` se satura y por eso `fatlog::poll` dejaba de detectar bytes nuevos con el ring lleno. Lote copiado bajo el lock del ring y escrito **fuera** de él; E/S envuelta en `run_without_capture` (un error del escritor en el ring que se está vaciando es una escritura recursiva); `try_lock` del escritor, nunca desde IRQ; rotación 1 MiB × 3; fallo de FS → suspende y reintenta a los 30 s. Panic/muerte de proceso: un intento y **sólo** si `vfs::fs_disponible()` (forzar el lock del FS parte el árbol CoW) |
| `drivers/otalog.rs` | Ring de eventos OTA del kernel (`otalog!`), alimentado por `updslot` |
| `xtask/src/sosolog.rs` | Host: monta la ESP del USB, imprime `SOSOLOG.TXT` y desmonta (`cargo xtask sosolog`) |
| `fs/` | sosofs (blk0) + sosomfs (blk1); VFS enruta `/models/*` |
| `vfs.rs` | Router: lectura/escritura sosofs; modelos → sosomfs (read-only) |
| `net/` | smoltcp, DHCPv4 al arrancar (fallback 10.0.2.15), polled from scheduler |
| `net/ssh.rs` | sunset SSH-2, `SSH_SESSIONS=4`, `Console::Ssh(slot)`, CRLF en tx_push; teardown mata todos los procesos de la ranura |
| `kshell.rs` | Emergency kernel-shell (`soso>`): `help`, `dmesg [save]`, `hwscan`, `ip`, `ping`, `wifi`, `io`, `halt`, `reboot`, … |
| `task/` | Processes (cwd, console), scheduler, syscall, path normalization |

## sosofs (v1)

- 4 KiB blocks, little-endian, full CoW B+ tree (no journal)
- Dual superblocks A/B — atomic commit via generation increment
- **`grow_to`** al montar si la partición/imagen es mayor que `block_count`
  (QEMU sparse, pendrive). En live/instalado GPT: **`soso-resize rootfs +N`**
  mueve margen libre de modelos (`SYS_FS_RESIZE`).
- CRC32C checksums on all nodes and file extents
- **Host-first development**: `cargo test -p sosofs --features std` with crash-injection before kernel integration
- Commits on write `close()` and every ~2 s

## Userspace

| Binary | Role |
|--------|------|
| `/bin/init` | PID 1: spawns sosh, relaunches on crash; `init test` = syscall regression suite |
| `/bin/sosh` | Shell: pipes, redirecciones, builtins `cd`/`pwd`/`help`/`exit`/`wifi`/`ask`/`jobs`/`fg`/`bg`; captura SIGINT, ignora TSTP/QUIT |
| `/bin/soso-llm` | Inferencia LLM sobre modelos en `/models/`; subcomando `ask` (texto crudo, silencioso, REPL) |
| `/bin/soso-hf` | Descarga GGUF desde Hugging Face Hub → import atómico a `/models/` (`pull`/`search`/`list`) |
| `/bin/ask-modelo` | Fija el modelo de `ask` en `/etc/llm.conf` |
| `/bin/soso-install` | Instalador nativo desde el live: lista discos y uso, elige destino, guardas por tipo de partición, raíz v12 archivo a archivo con `crates/soso-install-core` (conserva modelos y WiFi), y petición de entrada UEFI |
| `/bin/soso-resize` | Amplía sosofs robando margen libre al final de modelos (`SYS_FS_RESIZE`; live/instalado GPT) |
| `/bin/soso-update` | Releases GitHub: rootfs por fichero (sin rollback de binarios; progreso en `/etc/actualiza.estado`); kernel vía `SOSOUPD.TXT` + `SOSOKRN.BIN` + meta `SOSOKRN.MET` (recovery verificable) |
| `/bin/soso-pkg` | Paquetes de aplicación en `/var/paquetes/` (fuera de `bin/`/`lib/`/`etc/` administrados por OTA); manifiesto `SOSOPKG v1`; índices HTTPS de varios orígenes (`url=` de soso + `origen=`, p. ej. el repositorio de Sal, que publica el paquete `sal` con `scripts/paquete-soso.sh` → `cargo xtask sal-paquete`) o `--origen` repetible; no reescribe un destino de sistema al día (reescribir el ELF en marcha le quita sus páginas); sosh resuelve comandos vía `/var/paquetes/comandos` — plan **`docs/PLAN-PAQUETES.md`** |
| `/bin/soso-web` | Navegador mínimo: HTTPS + HTML→texto (modo lectura) o framebuffer (modo `--grafico`) |
| `/bin/{uname,ls,cat,echo,mkdir,rm,hexdump,grep,ip,ps,kill,ping,halt,reboot,notifybug}` | Coreutils (`uname`: versión de `/etc/soso-release`, kernel en marcha, CPUs, tiempo encendido, memoria, disco, arranque y red; `-a` es lo mismo. `rm -r` borra un árbol; sin `-r` un directorio con contenido se rechaza; no borra `/`. `cat`/`grep`/`hexdump`: stdin si no hay ficheros; `-` sigue valiendo). **`notifybug`**: vuelca `/var/log` y abre issue en GitHub (`/etc/notifybug.conf`, `soso-notify-core`, POST `soso-http`) |

`libsoso`: crt0, syscall wrappers, mini-libstd (256 KiB heap arena), `linea::Lector`
(lectura de línea con eco: **acepta UTF-8** y borra por carácter; lee **byte a byte**
para que lo que venga detrás de la línea se quede en la cola de la tty y lo vea el
hijo que se acabe de lanzar; `read` = 0 o Ctrl-D en línea vacía → `Ok(None)`).

**Entropía de userland**: `libsoso` registra el backend de `getrandom` con
`register_custom_getrandom!`, que llama a `SYS_GETRANDOM` (78). De ahí sacan el
aleatorio `ring` y `rustls`, o sea todo lo que hable TLS (`soso-update`,
`soso-web`, `soso-hf`). **No volver a `rdrand`**: ese backend corre un autotest
de ocho tiradas que bajo TCG no pasa, y además las features de Cargo se unifican
en todo el grafo —en `getrandom` 0.2 el de CPU se elige antes que el
personalizado—, así que un solo crate pidiendo `rdrand` deja muerto el registro.
El fallo aparece como `TLS: failed to get random bytes`. Ojo: `sys_getrandom` es
RDRAND en ring 0 **sin comprobar CPUID**; no hay fuente propia del kernel.

**Base FS (`tls_base`) y canario de pila**: `entry!` llama a
`libsoso::tls_init()`, que monta un TCB mínimo —puntero a sí mismo en `fs:0x00`,
canario en `fs:0x28`, ranura libre de un puntero en `fs:0x30`— y lo fija con
`SYS_SET_TLS`. El kernel hace heredar la base a los hilos, y
`libsoso::thread::spawn` pone a cada uno su propio TCB antes de su función. Hace falta porque el C de `ring` se compila con
`-fstack-protector` y **lee** `%fs:0x28` al entrar en cada función: sin base FS
eso es la dirección lineal `0x28` y el proceso muere con «page fault de usuario
en 0x28» dentro de `curve25519.c`. Definir `__stack_chk_fail` no basta —ese
símbolo sólo hace falta para enlazar, y no se alcanza nunca—. Los ELF de
userspace no traen `PT_TLS`, así que `tls_base` sólo lo pone `tls_init`.

**`ask`** (`user/soso-llm/src/ask.rs`, cliente en `user/sosh/src/main.rs`): `sosh` lo
resuelve **antes de tokenizar** y habla por TCP con el demonio de máquina
`soso-llm askd` en `127.0.0.1:7420` — es la única forma de que comillas, tildes y
`|`/`>` lleguen al modelo, porque el tokenizador de la shell no tiene escapes.
El askd carga el modelo en la **primera pregunta** y lo mantiene entre consola, SSH
y reconexiones; sólo recarga al cambiar de modelo, si `refresh_mem` lo exige, o al
`halt`. Protocolo: línea de pregunta → estado `ask:` + puntos de espera + texto →
byte `0xFF` (fin). Un generate a la vez; el listen sigue aceptando. `:eco` va local
sin askd. Arranque perezoso: el cliente conecta y, si falla, `spawn_io(...,
FD_SERIAL_TTY)` sin `wait` — stdout/stderr a serie por si hay panic; el diagnóstico
va por fd 3 (`logln!` → applog / `log` / `/var/log/aplicaciones.log`), no al socket
ni a `SOSOLOG.TXT`. **`spawn_io` → SOSA:** el kernel escribe argv
completo en la pila; el crt0 de libsoso entrega a `main(&str)` solo `argv[1..]`
(argv[0] = path del binario). Si no, askd/vozd ven `/bin/soso-llm askd` e
imprimen el usage en vez de arrancar el demonio. Kernel:
`tcp_connect(127.0.0.1:port)` empareja con un listener userspace sin
NIC loopback (`kernel/src/net/loopback.rs`). `soso-llm run` no usa askd (carga en
frío). Config en `/etc/llm.conf`, que **no fija modelo por defecto**: se
usa el primero de `/models`, y el empaquetado live (`package-usb-live` /
`flash-usb-live`) pone el modelo demo delante de `tiny` sintético — sin
pendrive `package-usb-live` y `flash-usb-live` usan **qwen27-iq3**
(Qwen3.6-27B UD-IQ3_XXS). La escalera por tamaño del stick solo entra con
`SOSO_LIVE_AUTO_MODEL` o `SOSO_LIVE_CAPACITY`. Las imágenes
de prueba QEMU siguen con `synthetic tiny`. Fijar un nombre ahí lo hereda
toda imagen que se genere, y avisa en cada respuesta si no viaja
con ella — por eso `ask-modelo` escribe el fichero en el disco de la máquina, no en el
árbol. `:eco <texto>` se resuelve antes de leer nada: devuelve el texto tal cual llegó
y es lo que hace verificable el camino crudo (`ask :eco a|b>c "x"`).
**askd usa `ThreadPool`** (ncpu-1) en cada generate y lo suelta al terminar;
los workers duermen en futex entre matvecs (si giran, `Drop` no vuelve al
`accept` y Mixtral en un core parece colgado). Staging async sigue apagado
en askd (con SMP el worker no pone `done`). `Runtime::layer_hook` emite un
punto por capa (al socket, sólo hasta el primer token) para que el cliente no
corte a los 4 min de silencio; las líneas `askd:` van a fd 3 (`log | grep askd`). Si no hay
pool de VRAM (`pool VRAM=no`), Mixtral va a CPU: avisa y sugiere `:modelo tiny`.

**Voz / ASR** (`user/soso-voz/`, cliente en `user/sosh`): demonio `vozd` en
`127.0.0.1:7421` (molde de askd). Protocolo: `:escucha [ms]`, `:wav <ruta>`,
`:modelo`, `:modelos` → stream terminado en `0xFF`. Runtime en
`soso-llm-core/src/asr.rs`; DSP en `crates/soso-audio`. Captura por
`SYS_AUDIO_*` (59–61) y driver Intel HDA (`drv-hda`, `kernel/src/drivers/hda.rs`).
Config `/etc/voz.conf`. **Nunca autoejecutar**: sosh inserta la transcripción en
la línea; Enter confirma. F4 = push-to-talk (byte `0x12` en `linea.rs`).
Modelo ASR en sosomfs (`tiny-asr` sintético o `SOSO_ASR_DIR` / `convert-whisper`).

**Navegador soso-web** (`user/soso-web/`, parser en `crates/soso-web-core/`):
modo lectura (HTTPS + reflow HTML a texto en consola/SSH) y modo `--grafico`
(framebuffer + ratón). Sin JavaScript. Cliente HTTPS vía `soso-http` +
`TcpTransport` sobre syscalls de red. Modo lectura: `soso-web <url>` o
`soso-web --local /ruta.html`; navegación `<n>` enlace, `u URL`, `b`, `q`.
Modo gráfico: `soso-web --grafico <url>` — cliente WM (`127.0.0.1:7430`, SHM,
`libsoso::ventana`, `OP_DANIO`/`OP_TITULO`) con cromo (pestañas ≤4, URL,
atrás/ir, marcadores, scroll); fallback pantalla completa. Árbol de cajas
(`box_tree.rs`), cascada CSS (`css.rs`, `computed.rs`), layout (`gfx_layout.rs`:
flex, grid, float, position, @media); PNG en `user/soso-web/src/png.rs`;
formularios vía `https_post_full_typed` en `soso-http`; TTF DejaVu (fontdue).
Marcadores: `/etc/web-marcadores`, página `soso:bookmarks`. Prueba:
`/etc/web-prueba.html`. Tests host: `cargo test -p soso-web-core`, `cargo test -p soso-http`; E2E:
`soso-web: HTML local` y `soso-wm: soso-web gráfico` (`--prueba-web`).

**Escritorio `soso-wm`** (`escritorio/src/`, binario Sal en `/bin/soso-wm`):
WM en Sal (terminales PTY, clientes TCP `:7430`, SHM 32 B). Protocolo compartido con
`crates/soso-wm-proto` y `libsoso::ventana` (incl. `Redimensionar` con shm en offset 20).
Fuentes PSF2 Spleen en `/lib/fonts/`. Host: `escritorio/tests/probar_host.py` vía
`cargo xtask check`. Guest: `soso-wm --prueba` / `--prueba-web` (líneas `… OK`).

**Cargar un segundo modelo en el mismo proceso** destapó que `StagingWorker::spawned`
era por instancia: el hilo de staging y `STAGE` son del proceso, así que arrancaba un
segundo worker y reseteaba `generation` (que el vivo leía como kick) → dos hilos sobre
el mismo `BTreeMap`. Ahora el flag es global (`WORKER_VIVO`).

## Candados de red y procesos: un solo orden

`net/ssh.rs` corre **bajo el candado de red** y llama a `task::exists`,
`spawn_console`, `kill_console`… que toman **procesos**. Por tanto el orden
válido es **red → procesos**, y nada que sostenga `PROCS` puede esperar por la
red: el bucle de despertares de `schedule_inner` usa `try_lock` en
`tcp_is_connected`, `tcp_connect_failed`, `tcp_try_read`, `tcp_try_write` y
`tcp_listener_ready`, y contesta «todavía no» si está ocupada.

**Pero `false` no puede significar dos cosas.** `try_lock` fallido es «no lo
sé», no «está cerrado», y hay tres sitios —`sys_read`, `sys_read_timeout` y el
propio bucle de despertares— que convierten ese `false` en **EOF para el
proceso**. Por eso `net::mod` expone `EstadoTcp { Conectado, Cerrado, Ocupado }`:
`tcp_is_connected` es «consta que está arriba» (quien espera a conectar puede
tratar la duda como «todavía no») y `tcp_cerrado_seguro` es «consta que está
cerrado», la única pregunta válida antes de dar EOF. Confundirlas hacía que la
primera lectura tras un ClientHello volviera con 0 bytes en 0 ms y el handshake
TLS muriera siempre contra un servidor real.

**Puerto local efímero**: `tcp_user::puerto_efimero()` rota por 49152..65535 con
un contador. **No derivarlo del slot**: el slot se reutiliza en cuanto se cierra
una conexión, y entonces la siguiente al mismo destino repite la cuádrupla
entera — el par la tiene en `TIME_WAIT`, descarta el SYN y el `connect` vence a
los 30 s con `EAGAIN`. Con una sola conexión no se ve; hace falta una segunda al
mismo host, o sea cualquier redirección HTTP.

Volver a poner ahí un `lock()` bloqueante cuelga **toda** la red en cuanto haya
un proceso dormido en un socket y dos cores: uno tiene red y quiere procesos, el
otro al revés. El síntoma no es «no conecta» sino que **tampoco vence el plazo**.
Lo cubre `cargo xtask test-update saliente` (2026-09-19).

## Network & SSH

- smoltcp TCP/IPv4 + cliente DHCPv4 en kernel; fallback estático 10.0.2.15/24 solo con virtio-net/e1000e (no en WiFi ni en rtl8169 de placa)
- **Estado, medio y configuración (`net/mod.rs`, crate host `soso-red-core`):** `ip` explica la ausencia de dirección con `NetDetalle.motivo` (`NET_MOTIVO_*`). El flanco DOWN de `rtl8169`/`e1000e` (`poll_link() -> Option<bool>`, `NicDev::carrier()`) suelta la IPv4 (`on_wired_link_down`); el UP reinicia DHCP o vuelve al cable si el backend era WiFi sin `pref_wifi`. **Política de medio:** cable con portadora gana a WiFi; `wifi connect` explícito pone `pref_wifi` (`ip medio auto` lo quita); al perder la WiFi con cable con portadora, la pila vuelve a él. **Dirección fija:** `/etc/red.conf` (`modo=estatica|dhcp`, `addr=a/p`, `gw=`, `dns=`; parser en `soso-red-core`), `ip estatica`/`ip dhcp`; con estática el socket DHCP se retira del `SocketSet` (`parar_dhcp`) porque smoltcp sigue emitiendo DISCOVER mientras exista, y una dirección fija sobrevive al flanco DOWN. `dns::servidores()` añade `8.8.8.8` y `10.0.2.3` solo si la lista está vacía. Nada de esto se reproduce en QEMU (virtio siempre tiene enlace): el cable y el cambio de medio se validan en placa.
- **Loopback userspace:** `tcp_connect(127.0.0.1:port)` → par de búferes kernel contra un `tcp_listen` del mismo puerto (sin paquetes ni iface loopback); multi-accept; `EADDRINUSE` / `ECONNREFUSED`. Cerrar un extremo = EOF en el otro (`tcp_is_connected` mira `peer_closed`); si no, `read_timeout` devolvía EAGAIN para siempre y sosh se quedaba colgada cuando askd moría. Cerrar un extremo = EOF en el otro (`tcp_is_connected` mira `peer_closed`); si no, `read_timeout` devolvía EAGAIN para siempre y sosh se quedaba colgada cuando askd moría
- **WiFi (lxdde/iwlwifi):** Intel AX211 (`8086:7f70/51f0/54f0`, context-info gen3, firmware `so-a0-gf-a0` + pnvm) y AX200 (`8086:2723`, context-info gen2, firmware `cc-a0`, sin pnvm); driver first-party en `lxdde/ports/iwlwifi/` (TLV fw, MVM scan/assoc/TX); mini-supplicant WPA2 EAPOL en `net/wifi_wpa.rs`; backend `NicDev::LxWifi` (prioridad si ya está asociado; si no, ethernet primero); credenciales `SOSOWIFI.TXT` (ESP live) o `/etc/wifi.conf` (hasta 4 redes, `ssid=`/`psk=` repetidos; `leer_redes`/`autoconnect` en `wifi_wpa.rs` prueban las guardadas en orden de scan y `persist_credentials` sube la última conectada al primer puesto); DHCP tras asociación (sin fallback slirp); sosh `wifi scan|status|connect`; kshell `wifi scan|status|connect`
- **Ethernet Realtek:** `drv-rtl8169` nativo (`drivers/rtl8169.rs`) según Linux `r8169`; PCI `10ec:8168/8161/8162/8167/8136`; anillos DMA + PHY (PHYAR o GPHY OCP); backend `NicDev::Rtl8169`; DHCP real, sin 10.0.2.x
- **Live USB:** perfil `live-usb` = virtio + nvme + usb + live-disk + **e1000e** + **rtl8169** (Realtek `10ec:8168`, Linux r8169) + nouveau + iwlwifi (`SOSO_LXDDE_MODE=nouveau,iwlwifi`); SSH :22 tras lease DHCP. El `e1000e` nativo se inicializa salvo que el puerto lxdde `e1000e` lleve ese mismo chip (`if !modes.e1000e` en main.rs) — gatearlo también por `modes.iwlwifi`, como estaba, dejaba la ethernet muerta en el live, donde el iwlwifi siempre está activo
- **hwscan:** `registry.rs` emite **una línea por dispositivo PCI**, con driver o sin él: `drv: <bdf> <vid>:<did> <driver> <compilado|ausente|desconocido> clase <cc>:<ss>:<pi> <texto>`, y destaca al final cada controlador de red (clase `02`) que nadie reclama (`hwscan: RED SIN DRIVER …`). Se imprime en **todos** los arranques; antes sólo salía si faltaba un driver *conocido*, o sea que el hardware sin regla —el que hay que diagnosticar— no dejaba rastro. Los cuatro primeros campos son contrato: `xtask::drivers::parse_hwscan_line` los lee por posición
- **Drivers modulares:** features Cargo `drv-virtio-blk`, `drv-virtio-net`, `drv-e1000e`, `drv-rtl8169`, `drv-nvme`, `drv-usb`, `drv-gpu-nvidia`, `drv-live-disk`; meta `drv-all` (default). Metadatos PCI en `drivers/registry.rs`; `hwscan` en kshell; informe en `SOSODRV.TXT` (ESP live). Host: `SOSO_DRIVERS=qemu|live-usb|all` o `--drivers`; `cargo xtask fit-drivers <informe>` reempaqueta; `cargo xtask driver-add <git-url>` registra ports lxdde externos en `lxdde/ports-extern/`
- **Enganche de la pila:** `net::attach_now()` sondea backends y monta smoltcp; `net::try_attach()` es la versión limitada a un intento/segundo que llama `poll()`. La distinción importa: `poll()` entra por cada vuelta del bucle ocioso y por cada tick, y mientras no haya NIC el sondeo se repetía entero — en placa real, sin virtio-net, eso era una reenumeración del ECAM y un «net: no se encontró ningún virtio-net» por vuelta, que parecía un cuelgue del live (2026-08-31). Las sondas de dispositivo (`virtio_net::init`) cachean su resultado con `Once`
- NIC: MSI-X wake + soft `net::poll` (virtio-net/e1000e/rtl8169); iwlwifi igual (`wifi::arm_irqs`). Sondeo periódico de respaldo.
- sunset: KEX híbrido `mlkem768x25519-sha256`, host/userauth `ssh-mldsa-65` + ed25519, chacha20-poly1305; claves en `/etc/ssh_host_key`, `/etc/ssh_host_mldsa`, `/etc/authorized_key`, `/etc/authorized_mldsa`
- Auth: ed25519 public key only (`/etc/authorized_key`, 32 raw bytes)
- Host key: `/etc/ssh_host_key` (32-byte seed, persistent across mkfs)
- **Stack alignment:** `timer_isr` alinea rsp antes de `net::poll` (crypto SSE); los handlers `x86-interrupt` con código de error dejan `rsp%16==8` en los `call` — TODA llamada profunda desde esos handlers (mmap fault, kill_current, y el print del panic handler) pasa por el trampolín genérico `con_rsp_alineado` de interrupts.rs. Síntomas si se olvida: GPF esporádicos (error 0) en código con `movaps` y panics truncados
- **SSH multisesión:** `SSH_SESSIONS=4` sockets en `:22` (como echo); colas RX/TX y `Runner` sunset por ranura; `Console::Ssh(slot)` en procesos; al cerrar una sesión `kill_console` limpia todos los procesos de esa ranura
- **Reconexión:** `CloseWait`/`TimeWait` → `listen(22)` por socket (sin RST); teardown por ranura

## sosomfs + LLM

- Segundo disco virtio-blk; montaje en `/models/<nombre>/`
- **VFS read-only:** `create`/`append`/`mkdir` en `/models/*` siguen rechazados; el
  guest **no** escribe la partición con `SYS_DISK_WRITE` (QEMU: blk1 fuera de
  `raw_disk`; live USB: disco de arranque → `EBUSY`).
- **Import atómico (kernel):** syscalls `SYS_SOM_BEGIN` / `PUT` / `COMMIT` /
  `ABORT` + scratch `SYS_SOM_SCRATCH_*` (`kernel/src/som_import.rs`,
  `crates/sosomfs/src/import.rs`). Una sesión; extents primero, catálogo +
  `generation++` al commit; recarga del catálogo en RAM tras commit. **Grow al
  montar:** si la partición GPT es mayor que `sb.total_blocks`, actualiza el
  superbloque (`grow_models_if_needed` en `kernel/src/fs.rs`).
- **`soso-hf pull`:** Hub → GGUF (HTTP Range o scratch en cola p3) → `gguf2som` →
  import → `/models/<nombre>/` visible sin reiniciar.
- **E/S de bloque agrupada (2026-08-02):** `BlockDevice::read_blocks(start, buf)` +
  `max_blocks_per_request()` (método por defecto = el bucle de siempre, así que
  los dispositivos de host no cambian); tope `sosomfs::MAX_REQ_BLOCKS = 32`
  (128 KiB), impuesto por el rebote DMA contiguo de virtio (`dma::alloc_pages`
  **panica** sin contigüidad y recicla por número exacto de páginas). Implementado
  en virtio, NVMe (MDTS del Identify + lista PRP + rebote persistente; antes 4 KiB
  por comando y `map_dma_uc` fugaba VA en cada uno) y live/USB
  (`read_sectors10`). Faltas de página: racimo de 128 KiB en
  `task/mod.rs::racimo`, con recorte parcial al final de región/fichero, buffer
  de tránsito estático (**no** frames contiguos: `allocate_contiguous` sólo
  avanza el cursor bump y trituraría el pool de 2 MiB) y caída al camino de
  4 KiB ante cualquier fallo. Los shards de sosomfs abren siempre `Fd::LazyFile`.
  Medido: `bench` 72 304 → 2 270 peticiones y 12,9 s → 0,7 s de disco;
  `tiny` 579 → 82 peticiones y 176 → 42 ms.
- **Contadores de E/S**: `kernel/src/drivers/blkstat.rs` (TSC, no PIT),
  `SYS_IOSTAT = 36` → `abi::IoStat`, comando `io` / `io reset` del kshell, líneas
  `soso-llm: disco —` y `carga en frío —`, eco en `bench-llm` y `xtask test`.
  **`uptime_ms()` subcuenta durante el polling de disco**: no juzgues E/S por
  tok/s, usa estos contadores o el reloj del host.
- **Staging asíncrono** (`user/soso-llm/src/staging.rs`): un hilo hace el
  prefetch de shards sobre el `MmapTensorSource` del hilo principal. Dos reglas
  que costó sangre aprender: (1) `SOURCE_PTR` se republica **en cada kick**, no
  una vez en `enable_worker` — el `StagedSource` se mueve dentro de
  `ModelBundle` justo después y un puntero crudo entregado a otro hilo no
  sobrevive a un move; (2) `sincroniza()` solo en `release_shards_except`;
  `load_*`/`tensor_view` usan `CacheLock` en `source.rs` (insert con
  double-check). El worker solo hace `prefetch_shards_sync`. Síntoma de puntero
  muerto: page fault con pinta de cadena (p. ej. `…20.attn`). Host:
  `ThreadStagedSource` con hilo std.
- **Caché de bloques O(1)** (`sosomfs/src/cache.rs`): índice abierto
  `lba → entrada` con hash de Fibonacci (los LBA de un shard son consecutivos y
  el módulo directo los amontona) y **lápidas** para las bajas; recompacta sólo
  al pasar de 1/4 de tabla. Evicción por reloj de segunda oportunidad, con la
  misma semántica que el LRU exacto al que sustituye (nunca `PIN`; `STREAM` sólo
  desaloja `STREAM`, y `None` antes que robarle el sitio a otra política). Con
  esto el racimo puede poblar la caché (`read_range_cacheado`), que sin el
  índice colgaba el banco de 128 MiB. Medido en `tiny`: 82 → **46 peticiones**,
  1986 → **1122 bloques**, 42 → **25 ms**.
  - **Cómo se prueba** (`crates/sosomfs/tests/cache.rs`, 9 tests): con cachés
    diminutas para que haya desalojo real, y comprobando invariantes en cada
    paso. Aviso ganado a pulso: **medir aciertos no vale**. `buscar` verifica
    `entries[v].lba == lba`, así que una ranura obsoleta da la respuesta
    correcta, y una tabla saturada sigue acertando barriéndola entera. La
    propiedad que hay que afirmar es el **número de sondeos** (`sondeos()`,
    sólo en host). Validado por sabotaje: anular `desindexar` dispara el test
    con «10 aciertos han costado 225 sondeos».
- Ficheros `.som` con cabecera común (magic+crc+versión+payload_len, `pack_som`/`parse_som` en sosomodel): `manifest.som` (v4: tabla `LayerSpec` por capa — `AttnKind` Gqa/Mla/Kda/Gated/Gdn, `FfnKind` Dense/Moe/LatentMoe, overrides MLA/MoE/Qwen; v3: MoE global `num_experts`, `num_experts_per_tok`, `moe_ffn_dim`; v2: GQA `num_kv_heads`, `rope_theta`, `rms_eps`; parse v1–v3 sintetiza layers uniformes), `index.som` (shape `[filas,columnas]` row-major, dtype F32/Q8_0/Q4_K), `tokenizer.som` (vocabulario SentencePiece-ish, opcional), shards `.tensor`
- **MoE (Mixtral-style, manifest v3):** `num_experts > 0` activa `forward_moe_ffn` en `layer.rs`: router `L{i}.ffn_gate_inp` → `topk_softmax` → SwiGLU por experto `L{i}.E{e}.ffn_{gate,up,down}` (un shard `.tensor` por tensor); prefetch de capa solo attn+router; expertos fríos vía `plan.rs::touch_moe_experts` + `source.prefetch_shards`; `keep_all_shards_after` retiene cache LRU de expertos calientes junto al working set de capas
- Runtime (`soso-llm-core`): llama denso o **MoE** — RoPE, GQA, **Wo (`attn_output`)**, SwiGLU (`ffn_gate` opcional o por experto), `output_norm`, Q8_0 y Q4_K (layout GGML passthrough, matvec fusionado); pesos zero-copy (`TensorView` sobre mmap), KV en `kv.rs` (f16 o int8 KIVI-lite), sampling temp/top-p (`sample.rs`), streaming (`generate_stream` / `generate_stream_planned` + `StreamDecoder`); buffers reutilizados (`LayerScratch`, incl. `router`/`moe_acc` en MoE) — libsoso libera solo bloques ≥1 MiB (mmap anónimo), no reservar por token
- **Planificador de recursos** (`plan.rs` + `ResourcePlanner`): lee `SYS_MEMINFO`, presupuesto de pesos (70 % libre+reclaimable), **split trunk-first** (tronco pin+anillo antes que caché MoE; presets `auto|tight|balanced|max-pin`), clasificación genérica `trunk|routed_expert|always_resident`, EWMA por capa/destino, replanifica cada 8 tokens; elige `KvDtype`, H2O y sparse según presión; **pin prefix + anillo 1–2 slots** (`pinned_layers`, `ring_slots`); **cache LRU de expertos MoE** con telemetría resident vs JIT; **prefetch MoE especulativo** (`last_experts`); **staging AirLLM** (`stage.rs` kick/wait + `stage_wait_ms`); **feedback I/O-bound** (`io_bound` si `stage_wait` ≫ matvec+attn → preferir remoto, mantener anillo=2; cap double-buffer si 2×capa > RAM libre → `prefetch_single_buffered`; embed oversized → gather-only `embed_gather_only`); stats `trunk_hits/misses`, `trunk_bytes_read`, `moe_resident_hits`, `moe_jit_hits`; **offload GPU trunk-first + pool MoE** (atención/router/FFN denso/Sxx pinneados por capa; expertos `Lxx.Eyy` en pool LRU de VRAM con tamaño on-device Q4_K/Q8_0, no ×8 f32)
- **KV cache** (`kv.rs` + `LayerKv`): `append` f16 o int8+escala/token; `load_k_head`/`load_v_head`; masa H2O; `slide_window_h2o(keep, sink, recent, …)`; decode vía `attention_decode_kv`
- **Atención** (`attn.rs`): decode FlashAttention-style tiled (tiles 64, path f16 clásico); `attention_decode_kv` (f16/I8 + masa); **Quest-lite** sparse si `seq > 256` (bloques 32, top-4 + sink/recent); **AVX2+FMA** f16→f32; prefetch shards stride 2 MiB
- **Prompt Lookup Decoding** (`prompt_lookup_draft_hinted`): greedy; hint de n autotuneado (`tune_pld` por tasa de aceptación) + fallback max→min; stats `pld_*` / `pld_prefer_n` / `pld_max_draft`
- **Hot path** (`LayerTiming`): EWMA matvec vs attn por capa (`observe_hotpath`); `soso-llm` imprime `hot path — matvec/attn ms/capa`. Decode: si KV f16 + denso + sin H2O → `attention_decode_f16_tiled` (SIMD); si no, `attention_decode_kv`. `LayerScratch.mass_buf` reutilizado (sin alloc por token)
- **Prefill**: `prefill_prompt` prefetch del embed N+1; residuales `add_f32`/`add_assign_f32` AVX2; SwiGLU helper
- **Reclaim kernel** (`mm/reclaim.rs`): clock (segunda oportunidad) sobre páginas mmap RO; marca de agua 4 MiB; TLB shootdown IPI (`0x42`) en lote — modelos > RAM degradan a I/O de disco
- **Optimizaciones paper → código** (mantener al día en cada etapa de `/loop` inferencia):

| Técnica | Origen | Módulo |
|--------|--------|--------|
| Layer streaming + release | LayerKV / FlexGen | `plan.rs`, `source.rs`, `runtime.rs` |
| Double-buffer staging (kick/wait) | AirLLM | `stage.rs`, `source.rs` kick/wait, `runtime.rs` |
| Prefetch MoE especulativo (hint token previo) | AirLLM | `plan.rs::last_experts`, `layer.rs` kick_moe |
| Streaming por experto (MoE) | AirLLM | `layer.rs::forward_moe_ffn`, `plan.rs::touch_moe_experts` |
| Prefetch layer-ahead / 2 MiB | ScoutAttention-style | `source.rs` |
| Ventana sink+recientes | StreamingLLM | `kv.rs::slide_window` |
| Eviction por masa attn | H2O | `kv.rs::slide_window_h2o`, masa en decode |
| KV int8 + escala/token | KIVI-lite | `kv.rs` `KvDtype::I8` |
| Attn sparse por bloques | Quest-lite | `attn.rs` `SPARSE_*` + planner |
| Online softmax tiled | FlashAttention decode | `attn.rs` |
| Draft n-gramo + autotune | Prompt Lookup Decoding | `attn.rs` hinted, `plan::tune_pld` |
| Verificación del borrador PLD en un solo `forward_bloque` + rollback del KV rechazado (`truncate_tokens`); `Runtime::borrador_por_bloques`, contadores `forwards_decode`/`borrador_*` | DeepInfer (verificación especulativa) | `runtime.rs`, `kv.rs`; se rechaza con H2O, MoE con planner y KV no recortable (MLA/GDN) |
| Longitud del borrador por coste (`k* = argmax (1+Σ Πp_i)/coste(k+1)`, mediana de 9 muestras, exploración cada 16 rondas) | DSpark (simplificado) | `runtime.rs` política de coste |
| Higiene de tokens de control: el texto del usuario/herramientas que imita marcadores especiales se tokeniza como texto (`encode_marcado`/`decode_marcado` con rangos «ajenos»; `textos_especiales`) | DeepSeek Recipe | `tokenizer.rs`, `conversation/render.rs` |
| Tool calls restringidas por gramática (autómata byte a byte por familia qwen2/mellum, gemma4, qwen3coder; `Restriccion` + `Sampler::sample_restringido`) | structured outputs de DeepInfer | `conversation/gramatica.rs`, `sample.rs`; solo en el camino host `soso-llm-api` (el servidor invitado `soso-llm` no lo cablea) |
| Inferencia distribuida pipeline v4 (handshake `Assign`; `Step` con `prefix_hash`; journal en head; `NodoPipeline`/`EstrellaHead` en core) | cluster soso | `pipeline.rs` v4, `remoto.rs`, `cluster/{nodo,estrella}.rs`, `user/soso-llm/src/distributed.rs`, `cluster.rs` (`netinfo` + sondeo /24) |
| Perfil matvec vs attn | — (telemetría) | `LayerTiming`, `observe_hotpath` |
| Fast path attn f16 | Flash decode | `attention_decode_f16_tiled` si !H2O/!sparse |
| Capacidad KV pre-reservada | espíritu PagedAttention | `LayerKv::with_capacity_*` |
| Clock reclaim + shootdown | OS / vLLM-like | `kernel/src/mm/reclaim.rs` |
| Trunk-first split (pin antes que expert cache) | kimi-k3-in-c | `plan.rs::compute_trunk_first_split`, CLI `--mem-*` |
| Pin prefix + ring streaming | kimi-k3-in-c trunk | `plan.rs::keep_shards_after`, `pinned_layers` |
| Packed trunk por capa (`Lxx.trunk.tensor`) | kimi-k3-in-c pack | `gguf2som --pack-trunk`, offsets en `index.som` |
| True-resident hits (tronco/MoE) | kimi-k3-in-c telemetría | `plan.rs` stats, líneas `soso-llm` |
| Arquitecturas MLA/KDA/LatentMoE/shared/MXFP4 | Kimi K3 | `arch.rs`, `manifest.rs` v4, `mkmodel-soso --attn/--ffn-kind/--shared-experts`; MLA cache latente en `kv.rs` + `attention_decode_mla_latent` |
| Gated attn + Gated DeltaNet (Qwen3.5/3.8) | Qwen3.8 | `arch.rs` `forward_gated_attn`/`forward_gdn_attn`, `AttnKind::Gated/Gdn`, `gguf2som` arch `qwen35`/`qwen38`; KV recurrente O(1) en `LayerKv::gdn_s` |
| RoPE NeoX + bias QKV (Qwen2) | Qwen2.5-Coder | `gemm.rs::rope_inplace_neox`, `layer.rs` `add_optional_bias`, `FLAG_ROPE_NEOX`; `gguf2som` arch `qwen2` |
| GQA `head_dim` + QK-norm (Qwen3) | Qwen3-4B | `layer.rs` `effective_head_dim`/`FLAG_QK_NORM`, logits sobre `residual`; `gguf2som` arch `qwen3` |
| Ventana 3:1 + YaRN en capas globales | Mellum 2.1 | `gemm.rs::rope_neox_yarn`, `layer.rs` (`layer_window`), `gguf2som` arch `mellum` |
| Gemma 4: normas sándwich, V=K global, ventana 1024, softcap, Q4_0 nativo | Gemma 4 12B QAT | `gemma.rs`, `attn_gemma.rs`, `conversation/gemma4.rs`, `gguf2som` arch `gemma4`; plan en `docs/PLAN-GEMMA4.md` |
| Capa entera en la GPU del host (KV residente, Gemma y MoE tipo Qwen3/Mellum) | llama.cpp / vLLM | `soso-llm-api/src/cuda.rs`, `cuda/capa/{,moe}.rs`, `lxdde/ports/nouveau/gemma_capa.cu`, `moe_gpu.rs`; skill `soso-dev` («Modelos en la GPU del host») |
| Shard cache lock (staging ∥ compute) | — | `source.rs::CacheLock` (TOCTOU-safe insert), `staging.rs` wait en release |
| Offload GPU trunk-first + pool MoE | — | `plan.rs` pack `TRUNK_GPU_PROJ` + `gpu_experts`, VRAM Q4_K crudo |

- **Cierre de etapa `/loop` (obligatorio):** al terminar cada pase, actualizar el skill de dominio (esta tabla si es inferencia; `soso-gpu`/`soso-wifi`/`soso-live` si tocan esos stacks), `soso-dev` si cambian tests/comandos, y `MANUAL-USUARIO.md` si hay strings o UX visible. Mantener en sync `.claude/skills/`, `.cursor/skills/` y `.agents/skills/`. No dejar docs aplazados al “final del loop”.
- **SIMD**: userspace compila con target propio `user/x86_64-soso-user.json` (SSE..AVX2+FMA, build-std); kernels AVX2 en `gemm.rs::avx2` con dispatch por `target_feature` (escalar = referencia para tests). **Estado FPU**: el kernel preserva x87/XMM/YMM con **xsave64** (`arch/fpu.rs`; fxsave NO basta — pierde las mitades altas YMM entre procesos): timer_isr guarda a `TIMER_FPU` antes de net::poll, `timer_tick` lo copia a `Process.fpu` al desalojar, `schedule_inner` restaura al reanudar, `irq::dispatch` preserva en `net_poll_shim` si bomba la red al salir a ring 3 (no usa `TIMER_FPU`), el page fault handler preserva en `mmap_fault_shim`; syscalls no preservan (los wrappers de libsoso llevan `clobber_abi("C")`). `init test` estresa YMM con dos hijos "fpu" concurrentes
- Harness rápido de calidad en host: `cargo run --release -p soso-llm-core --features std --example hostrun -- <modelo-dir> "<prompt>" <n>` (velocidad nativa, SOSO_DEBUG=1 para estadísticas por capa)
- `Runtime::validate_shapes()` comprueba index↔manifest antes de inferir
- Host: `cargo xtask convert-gguf` (GGUF **llama**, **deepseek2** MLA, **qwen2**, **qwen3**, **qwen35/qwen38**, **gemma4** o **mellum** → `.som` v4; `--pack-trunk` empaqueta attn+FFN por capa; trocea `ffn_*_exps` por experto; `ffn_*_shexp` → `Sxx` con `num_shared_experts`; Qwen: capas `attn_q` → Gated, el resto GDN; GGUF `blk.N.post_attention_norm` → `Lxx.ffn_norm`, aborta si falta), `mkfs-sosomfs` (multi-modelo: `mkfs-sosomfs dir1 dir2 … imagen.img`), `mkmodel-soso` (`tiny` denso + `--moe` → `tiny-moe` + `--attn mla` → `tiny-mla` + `--moe --ffn-kind latent-moe` → `tiny-latent-moe` en imagen por defecto; flags `--attn mla|kda`, `--ffn-kind latent-moe`, `--shared-experts`, `--pack-trunk`, …). Offload GPU userspace: F32/Q8_0/Q4_K/**MXFP4** dequant-on-upload en `user/soso-llm/src/gpu.rs`
- Tests host arquitecturas: `cargo test -p soso-llm-core --features std --test arch_ext` (MLA/LatentMoE/shared/MXFP4/Gated/GDN)
- Tests host MoE: `cargo test -p soso-llm-core --features std --test moe`
- `SOSO_MODELS_DIR=<dir> cargo xtask run` empaqueta un modelo propio en vez de tiny
- Userspace: `soso-llm run <modelo> --prompt <texto>` vía mmap + greedy decode; mmap pagina bajo demanda (`handle_mmap_fault` — ojo: `map_page` toma `FRAME_ALLOC`, no llamarla con ese lock tomado)

## Capa lxdde + GPU (L6) + WiFi

- **lxdde** (`lxdde/`): capa DDE estilo `lx_emul` que compila C a `liblxdde.a`
  y lo enlaza al kernel Rust. Ports: `spike`, `testdrv`, `e1000e`, `nouveau`,
  **`iwlwifi`**. Build: `cargo xtask lx-build <port>` lee `source.list`, clang
  freestanding, dummies `lx_emul_trace_and_stop` para undefined no provistos.
  WiFi: skill **`soso-wifi`**. Live USB / xHCI / OTA: **`soso-live`**.
- **Port nouveau/nvkm** (`lxdde/ports/nouveau/`): bring-up de la GPU NVIDIA (GB205
  Blackwell y Ampere GA10x/**RTX 3060**, chip-aware). **62 fuentes nvkm/lib reales**
  de Linux 6.6.32 integradas (core, falcon, nvfw, ACR, mmu, fb, instmem, engine
  gr/fifo/dma base) vía shims mínimos en `lxdde/shim/include/` (slab/pci/mutex/... que
  cortan la avalancha de cabeceras arch del kernel). El **grafo de objetos nvkm real
  se construye en runtime** (`nvkm_bringup_lx.c` → `ga102_gsp_new`). El boot GSP
  efectivo y el compute en GB205 van por la ruta lx-native (`fmc_lx`/`gsp_*`).
- **Syscalls GPU** (`soso-abi`): `SYS_GPU_INFO=17`, `SYS_GPU_ALLOC=18`,
  `SYS_GPU_MAP=19`, `SYS_GPU_SUBMIT=20`, `SYS_GPU_READ=33`, `SYS_GPU_FREE=34`,
  `SYS_MEMINFO=35` (frames totales/libres/reclaimable).
- **Puente Rust↔C**: `kernel/src/lxdde/gpu.rs` (`lx_nouveau_*`), drivers en
  `kernel/src/drivers/{gpu,nvidia_probe,nvidia_compute}.rs`. Modo por
  `SOSO_LXDDE=1 SOSO_LXDDE_MODE=nouveau`.
- Detalle completo (roadmap G1→G5 **GO** en GB205, VFIO/IOMMU, firmware, workflow de port nvkm):
  skill **`soso-gpu`**.

## Instalación nativa, OTA y USB

Detalle (particiones, ESP 8.3, shim, TRB 17 bits, buzón `SOSOUPD`, meta
`SOSOKRN.MET`): skill **`soso-live`**. Límites publicados: [`docs/ESTADO.md`](../../docs/ESTADO.md).
Resumen: `soso-install` escribe tabla, ESP y raíz v12 nuevas; NVRAM la toca
el shim. Kernel OTA: backup en `SOSOKRN.BIN`, fases durable en `SOSOKRN.MET`
(staged/backup/applying/probando); init confirma `OK` tras rootfs + `/tmp/sosh-ready`
con `pid=<pid>` de esa instancia de sosh (prefault + write/close ok).
Rootfs OTA: parcial por hash, reintento vía `/etc/actualiza.estado`, sin rollback
automático de binarios viejos. Transferencias USB: Normal TRB 17 bits → **no enviar 128 KiB en un TRB**
(`mass_storage` trocea a 64 KiB). Bounce xHCI persistente. Tests:
`test-install`, `test-update` (incl. recovery simulado), `test-usb`, host
`cargo test -p soso-update-core --features std --tests`. `VERSION` → `/etc/soso-release`.

## Hilos de usuario: join por futex

`thread_spawn` crea **procesos** del scheduler que comparten el `AddrSpace`.
Al salir, el kernel escribe `1` en la palabra `join_uaddr` y hace `futex_wake`
(`libsoso::thread::JoinHandle::join`). Los hilos ya no pasan por `wait()` del
padre. Cada hilo es un solo `mmap` —guarda sin acceso, pila bajo demanda y una
página con TCB, argumento y palabra de `join`— que `join` devuelve entero;
soltar el handle sin `join` lo pierde. `spawn_con_pila` elige el tamaño (256 KiB
por defecto) y `thread::{ranura,fijar_ranura}` es el estado por hilo, sin
`PT_TLS`. Para C/Sal, `sal-runtime` exporta `sal_os_thread_{spawn,join}`,
`sal_os_futex_{wait,wake}` y `sal_os_tls_{get,set}`. `ThreadPool::Drop` sigue poniendo `shutdown` y esperando `vivos`.
Regla: cualquier cosa que lance hilos los apaga antes de morir.

Lo que es del proceso va en `AddrSpace`, no en `Process` (hay uno por hilo): así
`mmap`, `elf_tls` y, desde 2026-12-14, el `brk` (`AddrSpace::mover_brk`). Con una
copia por hilo, cuatro hilos que pedían `sbrk` a la vez recibían los mismos
trozos (issue #95). `munmap` avisa a las demás CPUs si hay más hilos.

## Self-hosting (ruta A)

Ver [`docs/SELF-HOSTING.md`](../../docs/SELF-HOSTING.md). Syscalls 70–82,
`sosofs` v11 (`NAME_MAX` 255), `soso-ed`, `soso-forja`, `soso-std`, scaffolding
`config/rust-soso/` + `tools/sosoas` + `tools/wild-soso`. Forja remota: el
cliente exige HTTP 2xx; el servidor lee cuerpos binarios por `Content-Length`
y construye en `target/forja-work` (no en el checkout). `local` solo planifica;
`build-local` copia `/var/forja-out`.

## Estado FPU y excepciones de CPU

`xrstor` **carga MXCSR siempre** desde la imagen si la máscara incluye SSE/AVX,
ignore lo que ignore `XSTATE_BV`: un `FpuArea` a ceros deja **MXCSR=0** = las seis
excepciones SIMD desenmascaradas, y la primera operación inexacta levanta #XM.
`FpuArea::inicial()` escribe MXCSR=0x1F80 y MXCSR_MASK=0xFFBF a mano
(`arch/fpu.rs`). Los `FpuArea::empty()` que quedan son buffers de save→restore,
donde el contenido inicial da igual.

La IDT instala **todas** las excepciones 0..31 que soso puede ver, no solo
#UD/#GP/#PF/#DF (`instalar_excepciones_restantes` en `arch/interrupts.rs`): con la
IDT incompleta, cualquier excepción sin entrada se convierte en un `double fault`
mudo y se pierde el diagnóstico. Pasó dos veces —la IRQ1 del teclado y #XM— y en
las dos costó una sesión entera.

**QEMU no entrega #XM**: esta clase de fallo solo sale en silicio. `init test`
comprueba el *registro* con `stmxcsr` en vez de esperar la excepción.

## Candados y contexto de interrupción

El asignador global protege con `without_interrupts` la operación completa,
incluida la tabla de centinelas y el historial, tanto en `alloc` como en `dealloc`.
Reservar desde IRQ1 (`input::push`, crecimiento de la cola) o xHCI (informe del
puntero) podía interrumpir `heap::revisar` y volver a esperar su mismo `TABLA`:
bloqueo reproducido en QEMU con PS/2/1 CPU y USB/2 CPU. No basta proteger talc
si los candados auxiliares del asignador siguen expuestos a reentrada.
`with_talc_audit` protege también todo el recorrido: su `try_lock` evita esperar
al entrar, pero una IRQ que reserve memoria tampoco puede interrumpir mientras
la auditoría sostiene talc. Se reprodujo ese segundo bloqueo tras cerrar pestañas.

`PROCS`, `HOSTS` (usb_storage) y la consola son `spin::Mutex` **no reentrantes**, y
`with_current`/`with_fd` toman `PROCS` con las interrupciones ABIERTAS. Regla: todo lo
que corra dentro de un handler de IRQ usa `try_lock`, nunca `lock`, y **no imprime**.
Se saltó tres veces en el camino de la IRQ 1 del teclado y la placa se clavaba en la
primera tecla (2026-08-16): `kick_if_tty_waiting` (PROCS), `usb_storage::poll_keyboard_scancode`
(HOSTS — el mismo candado que tiene cogido cualquier lectura del disco live, o el flush
de `fatlog` cada 2 s) y `log_scancode_raw` (consola). **QEMU no lo ve**: las pruebas
entran por SSH y la IRQ 1 nunca se dispara. Los scancodes de diagnóstico se leen ahora
con `kbd` en la kernel-shell.

## Consola GOP: el coste es el tipo de memoria, no el rasterizado

El bootloader mapea el framebuffer con PTEs limpios (PAT 0 = WB) y la MTRR de
la apertura de la GPU en placa es **UC**: cada store es una transacción de bus
serializada. En la ROG (GOP AMD `1002:1638`, 1920×1080×4 = 8 MiB por pantalla,
sin serie) un scroll eran dos millones de stores `u32` UC ≈ 100 ms, y las trazas
de arranque se arrastraban línea a línea (2026-09-11). Tres capas, en orden de
impacto:

1. **PAT WC** (`arch/pat.rs`): sólo la entrada 1 (PWT=1) pasa de WT a WC —
   nadie la usaba, e `ensure_mmio_mapped`/`map_dma_uc` (índice 3 = UC) siguen
   igual. PAT WC + MTRR UC → WC en Intel y AMD (es lo que hace `ioremap_wc` en
   Linux). BSP en `fb::init`, cada AP en `ap_entry` (el SDM exige el mismo PAT
   en todos los cores). `mm::set_write_combining(va, len)` cambia sólo los bits
   de tipo de los PTEs ya mapeados (4 KiB o 2 MiB) y hace `wbinvd`. Log:
   `fb: fís=0x… WC N páginas`; si dice `sin WC`, la CPU no anuncia PAT.
2. **`copy_to_gop`**: alinea el destino a 16 a mano y va con `movntdq`
   (`_mm_stream_si128`) + `sfence` al cerrar cada `flush_rect`. Un `memcpy`
   normal mete `movaps` y en el GOP AMD era #GP por alineación (el cuelgue en
   el primer scroll antes de `fatlog`); el `u32` volátil que lo sustituyó era
   correcto pero lento.
3. **Jump scroll** (`filas_salto`): si el scroll anterior fue hace <200 ms
   (`RAFAGA_NS`, ráfaga: arranque, `ls`, `dmesg`) se saltan `rows/4` filas y
   las siguientes líneas sólo pintan su fila; interactivo sigue de una en una.
   `sync_rows_after_scroll` hace el memmove, rasteriza sólo las filas con
   texto y vuelca **una vez** (`flush_all`), no banda + fila a fila. Cada
   `write` sigue volcándose en el acto: el último `boot:` visible sigue
   acotando dónde se colgó el arranque. QEMU no mide nada de esto (KVM ignora
   el tipo de memoria del guest); la prueba visual es `cargo xtask fb-shot`.

## Consola: pantalla vs log del kernel

`println!` (`drivers/serial.rs`, `DualConsole`) escribe en el ring `logbuf`,
serie y framebuffer. **`klog!` / `klogln!`** van al mismo ring y a serie, **sin**
pintar en pantalla. `lx_printk` (nouveau, iwlwifi, …) usa ese canal.

En placa sin COM1, la pantalla debe quedar legible: **`boot:`**, versión, una línea
de resultado (`net: dhcp …`, `gpu: … detectada`, `wifi: conectado`) y fallos
visibles. Progreso de drivers, EAPOL, hwscan línea a línea, etc. → `klogln!`.
`hwscan: RED SIN DRIVER` sigue en pantalla. El detalle completo está en `dmesg`,
`/var/log/kernel.log` y `SOSOLOG.TXT`. El fd 3 de userspace (`log`, `logln!`) es
otro ring (`applog`), no sustituye al log del kernel.

## PCI: enumerar el bus no es una lectura pasiva

`pci::enumerate()` mide cada BAR0 por el método estándar — escribe `0xffff_ffff`,
lee la máscara y restaura (`bar_size`, drivers/pci.rs). Durante ese instante el
BAR decodifica en una dirección falsa: con las colas de un dispositivo ya en
marcha, cualquier MMIO o DMA en vuelo cae en el hueco. En `pci::init()` es
inocuo (nadie ha programado nada); **después de levantar los drivers, no**.

Regla: todo lo que sólo quiera *mirar* el bus usa **`pci::devices()`**, la foto
que `init()` toma una vez y cachea. El hwscan lee de ahí. Se aprendió haciendo
que `print_hwscan()` corriera en todos los arranques (2026-08-31): cuatro
barridos con virtio-blk y virtio-net vivos colgaban el shard `llm-dense` de la
suite a los pocos minutos, con la máquina respondiendo al ping pero no al disco.
Quedan seis llamantes de `enumerate()` post-arranque (usb_storage, nvme, gpu,
nvidia_probe, e1000e, lxdde/pci): corren en secuencia durante el boot y sin
tráfico, pero son la misma clase de bug.

## Protección de memoria

Separación estricta código/datos/procesos (W^X, aislamiento de recursos compartidos, SMEP/SMAP).

### W^X en espacios de usuario

- `UserProt` en `kernel/src/task/addrspace.rs`: hojas `R`/`Rw` llevan `NO_EXECUTE`; `Rx` no es escribible. Tablas intermedias usan `PARENT_FLAGS` **sin** NX (el NX de un nivel superior afecta a todo el subárbol).
- `elf::load` / `load_lazy` aplican permisos por `PT_LOAD`; rechazan W+X en un mismo segmento; páginas compartidas W+X entre segmentos → `Rwx` transitorio + `klogln!` (rootfs antiguo en OTA).
- Fallo por ejecución en página NX: `handle_mmap_fault` / `#PF` con fetch → `kill_current("ejecución en página no ejecutable")`.
- `user/link.ld`, `wild-soso`, Sal y `rust-soso`: segmentos alineados a página. `cargo xtask check` → `xtask/src/elf_wx.rs` rechaza ELF del rootfs con W+X o solape W/X en la misma página.

### `PROT_EXEC` y cargador dinámico

- `soso-abi`: `PROT_EXEC = 4`. `sys_mprotect`: acepta `R|X`; `W|X` → `EINVAL`; `EXEC` sólo en regiones anónimas privadas (no SHM ni fichero).
- `config/rust-soso/.../dl.rs`: tras reubicar cada `.so`, `mprotect` por `PT_LOAD` antes de ejecutar init.

### Aislamiento entre procesos

- `AddrSpaceInner.id`: contador monotónico; identifica el «proceso» (hilos comparten espacio).
- **SHM**: `creador_as`, `concedidos`; `SYS_SHM_GRANT`, `SYS_TCP_PEER_PID`; `shm::map` → `EPERM` sin concesión. WM/comp: `tcp_peer_pid` + `shm_grant` al conectar (p. ej. `wm.sal`, `soso-comp.sal`).
- **GPU**: `owners` por handle; `free`/`map`/`upload`/`submit` comprueban `current_space_id()`.
- **Import SOM**: `owner_as` en sesión activa y scratch; otro espacio → `EBUSY`.

### SMEP / SMAP

- CPUID leaf 7 → SMEP/SMAP en BSP (`arch/mod.rs`) y AP (`smp::ap_entry`); log `cpu: SMEP=… SMAP=…`.
- **SMAP**: el kernel no desreferencia VA de ring 3; copias vía `task/uaccess.rs` y `AddrSpace::read`/`write` (física mapeada). `user_slice`/`user_str` devuelven copias; buffers grandes por trozos.
- `SFMask` incluye `ALIGNMENT_CHECK` en syscalls (el usuario no puede desactivar SMAP con `popf` durante syscall).
- `clac` al entrar en timer, IRQ (`irq::dispatch`), excepciones y `#PF` de usuario si SMAP está activo.

Regla: cualquier acceso nuevo a buffers de usuario debe pasar por `uaccess` o `AddrSpace::read`/`write`, nunca puntero crudo en ring 0.

## Coding constraints

1. **Minimize scope** — smallest correct diff; match existing style
2. **Kernel is `no_std`** — userspace uses `libsoso`, not std
3. **sosofs changes**: test on host first (`BlockDevice` over `File`)
4. **Do not break** `cargo xtask test` ni `cargo xtask check` — son la puerta E2E/CI
5. **QEMU fixed**: `-machine q35`, `-cpu max`, virtio PCI (not mmio)
6. **Spanish** for user-facing strings and docs in this repo

## Verification paths

| Layer | Command |
|-------|---------|
| All host checks + builds | `cargo xtask check` |
| sosofs unit + crash | `cargo test -p sosofs --features std` |
| GPT del instalador | `cargo test -p gptdisk` (sin features) |
| OTA recovery (host) | `cargo test -p soso-update-core --features std --tests` |
| Syscall regression | `/bin/init test` in QEMU |
| Full system | `cargo xtask test` (debe quedar en verde; sin fallos «conocidos» en ask) |
| Instalación nativa live→disco | `cargo xtask test-install` (3 arranques OVMF) — **`soso-live`** |
| OTA E2E | `cargo xtask test-update` (apply + recovery + manifiesto inválido) |
| USB/xHCI | `cargo xtask test-usb` |
| Matriz hardware A8 | Tras SOSOLOG de placa: `parse-logs` (`gb205-dgpu`, `ax211-wifi`); no `ok` sin evidencia. `hw-matrix show`. **`soso-dev`** |
| Teclado/tty, hilos con SMP | Sólo con `-smp >1` y `sendkey` por el monitor de QEMU; ver `soso-dev` → Debugging |
| Parser firmware iwl | `./scripts/l6-iwl-fw-hostcheck.sh` |

## Out of scope (by design)

Multi-user, permissions, SFTP, IPv6, fork, synchronous CPU signals (SIGSEGV…), SA_RESTART, snapshots/compression in sosofs.
