# Plan — socker: contenedores («tipo Docker») en soso

**soso 0.4.0 · 2026-12-13 · C0–C17 implementadas y aceptadas en QEMU.**

Esta versión reúne el cliente **socker**, el soporte del kernel y el
[ejemplo de Socker Compose](../rootfs/share/socker/socker-compose.yml).
Para pasar desde 0.3.91 hay que actualizar juntos el kernel y el sistema de
archivos. El cliente usa las extensiones de `SYS_SPAWN_IO` para montar
volúmenes, registrar redes privadas y ejecutar órdenes en servicios activos.

La suite `cargo xtask test -- --guest sys --only socker` superó los 16 pasos
sin reintentos. La prueba `scripts/test-socker-udp-forward.py` verificó la
publicación UDP desde el host. La evidencia detallada figura en el §6.

Relacionado: [`PLAN-PAQUETES.md`](PLAN-PAQUETES.md) (packs, índices, `soso-pkg`),
[`PLAN-ACTUALIZACIONES.md`](PLAN-ACTUALIZACIONES.md) (OTA, que no se mezcla con
esto), [`SELF-HOSTING.md`](SELF-HOSTING.md) (toolchain nativa),
[manual de Socker Compose](../MANUAL-USUARIO.md#socker-compose-c12).

## 1. Objetivo

Poder lanzar un programa con **su propio árbol de ficheros**, sus variables de
entorno y sus límites, sin tocar el sistema, y borrarlo sin residuos. La
experiencia de usuario imita a Docker en lo que importa (`ejecutar`, `logs`,
`parar`, `borrar`, imágenes base), pero el aislamiento se construye sobre el
modelo de procesos de soso, no sobre el de Linux.

Lo que **no** es:

- No es un runtime OCI. No se descargan imágenes de Docker Hub ni se ejecutan
  binarios Linux: el ABI es propio (`SYS_*` + `soso-std`), y no hay traducción de
  syscalls Linux en el kernel.
- No es una máquina virtual. Un contenedor es un proceso (o un grupo de
  procesos) con raíz propia; comparten kernel, pila de red y pantalla.
- No introduce usuarios: soso es **monousuario** ([`MANUAL-USUARIO.md`](../MANUAL-USUARIO.md)),
  así que no hay uid/gid que bajar ni user namespace que montar. Un contenedor
  corre con los mismos privilegios que la shell que lo lanzó.

## 2. Punto de partida

Lo que ya está y se reutiliza tal cual:

| Pieza | Dónde | Qué aporta |
|---|---|---|
| Espacio de direcciones por proceso | `kernel/src/task/addrspace.rs` | **Aislamiento de memoria ya existe**: PML4 propio con las mitades altas del kernel compartidas |
| Modelo de procesos | `kernel/src/task/mod.rs:327` (`Process`) | `space`, `fds`, `cwd`, `env`, `pgid`, `sid`, señales, hilos, futex |
| `spawn` con entorno, cwd y stdio | `crates/soso-abi/src/lib.rs:1268` (`SpawnIo`), `kernel/src/task/mod.rs:1398` | El hijo ya puede arrancar en otro directorio, con otro entorno y con fds elegidos por el padre |
| Un único punto de normalización de rutas | `kernel/src/task/path.rs`, usado por `resolve_user_path` (`kernel/src/task/syscall.rs:713`) | Toda ruta de usuario pasa por ahí antes de llegar a `vfs::resolve` |
| Packs e índice de paquetes | `crates/soso-pkg-core`, `docs/PLAN-PAQUETES.md` | Formato de «imagen», manifiesto, dependencias, varios orígenes |
| sosofs CoW con commit | `crates/sosofs/src/lib.rs` | Árbol B+ con raíz publicada por transacción: base para capas y para `borrar` sin residuos |
| ELF estático | `kernel/src/task/elf.rs` (no hay `PT_INTERP`) | Una imagen no necesita `/lib` para correr coreutils: basta el binario |
| Pruebas de invitado | `xtask/src/test.rs` (`paso_ssh_sys`, `--guest sys --only`) | Criterios de aceptación ejecutables en QEMU, como los de `soso-pkg` |

## 3. Huecos

| Hueco | Estado hoy | Fase |
|---|---|---|
| No hay raíz por proceso | `vfs::resolve` resuelve contra la raíz global; `Process` sólo tiene `cwd` | **C0** |
| No hay manifiesto ni layout de contenedor | — | **C0** |
| Sin tope de memoria ni cuota de CPU | `AddrSpace` gana contador `paginas`; el tope vive por `Process`/grupo. CPU: ventana 1000 ms, el planificador salta al que agota su presupuesto | **C1 hecha** |
| PIDs globales | `Process.contenedor` + `pid_vista`; `getpid`, `waitpid`, `kill`, `pslist` y `SYS_TCP_PEER_PID` traducen vista↔real; fuera del contenedor → `ESRCH` | **C1 hecha** |
| Sin tabla de montajes ni capas | `kernel/src/fs.rs` monta un sosofs (raíz) y un sosomfs (`/models`) fijos; `vfs.rs` los enruta por bit alto del inodo; las capas viven en `kernel/src/task/capas.rs` y son por proceso | **C2 hecha** |
| Pila de red única | `kernel/src/net/mod.rs:108`: `static NET: Once<Mutex<NetStack>>`; NIC compartida y una sola `Interface`, pero el bucle local va etiquetado (C3), con `--ip` el contenedor tiene una IP alias en la misma subred (C5) y con `--red propia` una subred virtual suya fuera de la LAN, con NAT de salida y puertos publicados (C7) | **C3 + C5 + C7 hechas**; NIC propia (segunda `Interface`) fuera de alcance (§7) |
| Sin uid/gid, capabilities ni seccomp | monousuario | Fuera de alcance (§7) |
| Sin cuota de disco | el árbol del contenedor vive en el mismo sosofs que el sistema | **C4 hecha**: `--disco MiB`, `ENOSPC` duro en el kernel |

## 4. Fases

### C0 — raíz propia por proceso

Objetivo: `socker ejecutar demo` lanza `/bin/sosh` con `/var/contenedores/demo/rootfs`
como `/`, y nada de lo que haga se ve fuera.

**Kernel.**

1. `Process.raiz: String` (absoluta, normalizada, `/` = sin raíz). Se rellena en
   `spawn_console_io_cwd` y en los demás sitios que construyen `Process`
   (`init`, hilos: heredan la del padre).
2. **Hecho distinto a lo propuesto:** la raíz va en los argumentos 2 y 3 de
   `SYS_SPAWN_IO` (`raiz_ptr`, `raiz_len`), **no** al final de `SpawnIo`.
   Los tres clientes (libsoso, la libstd de rust-soso y el runtime de Sal)
   ya pasan ahí ceros explícitos, mientras que alargar la estructura hace que
   el kernel lea basura de la pila de un binario viejo (lo que pasó con
   `log_fd` y `cwd_len`). `raiz_len == 0` = heredar. libsoso:
   `sys::spawn_io_raiz`.
3. Validación al arrancar: la raíz pedida tiene que ser absoluta, existir, ser
   directorio y caber en `PATH_MAX` (`ENOENT` / `ENOTDIR` / `EINVAL`).
4. Prefijado en **un solo punto**: `resolve_user_path` aplica la raíz a la ruta
   ya normalizada por `abs_path`. Prefijar después de normalizar es lo que
   impide escapar con `cd /..`: `abs_path` ya recorta en `/`, así que la ruta
   virtual nunca sale de su raíz.
5. El ejecutable de `spawn` se resuelve contra la raíz **del hijo** cuando se
   pidió una (si no, la del padre): `spawn_console_io_cwd` hace
   `vfs::resolve(&ejecutable)` antes de crear el espacio, y `buscar_en_path`
   recorre `PATH` con el entorno del hijo. Si esto se olvida, el contenedor
   ejecuta binarios del host y el aislamiento es mentira.
6. Excepción explícita y documentada: **`/models` no se prefija**. Vive en
   sosomfs, es otro montaje y son varios GiB de pesos; un contenedor que no lo
   pida no debe duplicarlo. La tabla de excepciones vive junto a la función que
   aplica la raíz, no repartida por las llamadas.
7. `SYS_GETCWD` sigue devolviendo la ruta **virtual** (el `cwd` se guarda ya en
   forma virtual); `SYS_CHDIR` valida dentro de la raíz.

**Userspace.**

- `crates/socker-core`: manifiesto, layout, validación y resolución de
  nombres. `no_std` + feature `std` para prueba en host, igual que
  `soso-pkg-core`.
- `user/socker`: cliente. Crea el árbol, escribe `estado/pid`, abre
  `estado/log` como fd 3 del hijo (`log_fd` de `SpawnIo`), espera con
  `SYS_WAITPID` y devuelve el código de salida del hijo.
- `user/Cargo.toml` gana el miembro; `build_user` (`xtask/src/main.rs:947`) lo
  copia a `rootfs/bin` como el resto.

**Imagen base de C0.** Dos formas, sin formato nuevo todavía:

- `--base minima` (alias `sistema`, por defecto): copia la shell y las
  coreutils (`socker_core::BASE_MINIMA`) al `rootfs/bin` del contenedor (los
  ELF son estáticos: no hace falta `/lib`) y escribe `/etc/socker` con el
  nombre. **No** copia `/bin` entero: con `soso-llm`, `soso-rustc` y compañía
  son cientos de MiB por contenedor, que es justo lo que resuelve C2.
- `--base vacia`: árbol vacío (`bin/ etc/ tmp/ var/`).
- `--imagen <paquete>`: descomprime un pack de `soso-pkg` ya instalado en
  `rootfs/`. Reutiliza el contrato `paquete.pack` sin extenderlo.

**No se hace en C0:** límites, vista de PIDs, capas, red propia, usuarios.

### C1 — límites y vista de procesos ✅ hecha (2026-12-10)

Objetivo: que un contenedor no pueda ahogar al sistema y que `ps` dentro vea
sólo los suyos. Aceptada en QEMU (`--guest sys --only socker`: `vista de pids`,
'tope de memoria', 'cuota de cpu' y 'parar mata el grupo' en verde; ver §6).

1. **Memoria.** El tope (`mem_tope_paginas`) y su contador viven en cada
   `Process`/grupo contenedor, no sólo en `AddrSpace`: los hilos comparten
   `AddrSpace` y el límite es por contenedor. `AddrSpace.paginas: AtomicU64`
   siempre activo (suma al mapear, resta al desmapear). Se comprueba en
   `sys_sbrk`, `sys_mmap` (reserva perezosa: se cobra al reservar y al
   fault-in), `sys_mremap`, `sys_shm_map` (`shm::paginas(id)`) y en el
   fault-in de pila/mmap. Manifiesto: `mem_mib=` (0 = sin tope).
2. **CPU.** `Process.cpu_pct`/`presupuesto_cpu`: ventana de 1000 ms
   (`VENTANA_CPU_MS`), presupuesto en ms (`presupuesto_cpu_total`, tick a
   1 kHz). El planificador salta a los procesos con presupuesto agotado y
   recarga al cambiar de ventana (con fallback a elegirlos si no queda nadie
   elegible). Manifiesto: `cpu_pct=` (0 = sin cuota). Los topes viajan en los
   args 4 (`r10`) y 5 (`r8`) de `SYS_SPAWN_IO` (0 = heredar/sin tope);
   libsoso los expone con `spawn_io_raiz_topes`/`syscall5`.
3. **Vista de PIDs.** `Process` gana `contenedor: u32` y `pid_vista: u64`.
   `contenedor` = pid real del primer proceso con raíz nueva y su
   `pid_vista = 1`; los demás reciben el siguiente libre por orden de
   nacimiento. Traducen vista↔real: `getpid`, `waitpid`/`esperar_hijo`,
   `sys_pslist`, `sys_tcp_peer_pid`, `sys_shm_grant`, los retornos de
   spawn/thread_spawn y `tcsetpgrp`. `kill` a un PID del host desde dentro
   devuelve `ESRCH`. Sin raíz nueva se heredan identidad y topes enteros.
4. **Ciclo de vida.** Con raíz nueva el proceso semilla nace líder de su
   propio grupo y sesión (`pgid = sid = pid`), para que `socker parar` mate
   su grupo entero (`kill(-pid)`, con fallback a `kill(pid)`) sin tocar el de
   la shell lanzadora. `socker ps [<nombre>]`: sin argumento lista todo el
   sistema (`sys::pslist`); con nombre filtra por descendencia `ppid` desde
   el pid principal. `logs` lee `estado/log`.
5. **Limitación declarada:** la NIC y la IP son compartidas. Dos contenedores
   no pueden escuchar el mismo puerto hacia fuera (un solo socket smoltcp
   por puerto); el bucle local sí es propio desde C3. Se documenta en el
   manual y en el propio `socker --ayuda`; una red propia completa es §7.
6. **Cuota de disco (C4, cerrada):** `disco_mib` en el manifiesto y `--disco
   MiB` en CLI; el kernel devuelve `ENOSPC` al llenar la capa de escritura
   (ver §C4). Sin `--disco` sigue sin límite, como el host.

### C2 — imágenes y capas ✅ hecha (2026-12-10)

Objetivo: una imagen base compartida por N contenedores sin copiarla N veces,
con las escrituras de cada uno aisladas. Aceptada en QEMU (`--guest sys --only
socker`: paso `socker: capas` en verde; ver §6).

Hecho, distinto a lo propuesto en dos puntos:

1. **Formato `SOCKER v2`**: `contenedor.txt` gana `capa=<dir>` repetible, en
   orden de abajo arriba, validada en `socker_core::capa_valida` (absoluta,
   normalizada, sin barra final). `v1` (C0/C1) sigue leyéndose y escribiéndose
   cuando no hay capas, byte a byte.
2. **Resolución por capas en `kernel/src/task/capas.rs`**, no en `vfs.rs`
   (`vfs.rs` enruta por inodo sosofs/sosomfs sin saber de procesos):
   `Process.capas: Vec<String>` heredable; se prueba escritura → capas de
   arriba abajo y gana la primera; `getdents` fusiona con la de arriba
   tapando por nombre. El transporte al kernel va codificado en el argumento
   de raíz ya existente de `SYS_SPAWN_IO` (escritura en la línea 1, capas en
   las siguientes; `spawn_io_raiz_topes_capas` en libsoso), sin registro
   nuevo: un cliente viejo pasa una sola línea y no ve diferencia.
3. **Copy-up al escribir**: la primera escritura sobre un fichero de una capa
   inferior lo copia a la capa de escritura (creando los directorios
   intermedios); la capa compartida no se toca.
4. **Borrado en capas**: `unlink` de un fichero de capa inferior no puede
   borrarlo (la capa es compartida); se anota `.socker-ocultos/.w-<nombre>`
   dentro de la capa de escritura y la resolución lo salta. El directorio no
   se enseña en los listados.
5. **Publicar imágenes**: `socker imagen instalar <fuente>` copia un árbol
   (directorio) a `/var/imagenes/<nombre>`; `--imagen <capa>` (repetible, o el
   nombre corto de una imagen allí instalada) la pone de solo lectura debajo
   de la raíz escribible. Con imagen, la raíz de escritura nace vacía salvo
   `--base` explícita: dedup real, sin copiar `/bin` encima. `borrar` solo
   toca la capa de escritura, nunca la imagen.

**No se hace en C2:** imagen por contenedor en un sosofs propio con tabla de
montajes. Sería el camino «duro» (dispositivo de bloques respaldado por fichero
+ tabla de montajes en `vfs`), y sólo compensa si más adelante se quiere
aislamiento a nivel de bloque o cuotas por contenedor.

### C3 — bucle local propio ✅ hecha (2026-12-10)

Objetivo: cada contenedor ve su propio `127.0.0.1`, sin montar un namespace
de red completo. Aceptada en QEMU (`--guest sys --only socker`: paso
`socker: red` en verde; ver §6).

1. **Etiqueta por contenedor en el kernel.** `Process.contenedor` (id del
   proceso semilla con raíz nueva, 0 = el sistema) ya existía desde C1 para
   la vista de PIDs; C3 lo reutiliza. `current_contenedor()` se lee **antes**
   de coger el candado de red (orden PROCS → red) y viaja como parámetro a
   `net::tcp_listen`/`tcp_connect`/`udp_bind`.
2. **TCP loopback.** `UserTcp.contenedor` etiqueta cada entrada;
   `find_listener(puerto, contenedor)` sólo empareja dentro del mismo
   contenedor, y `tcp_listen` da `EADDRINUSE` sólo si ya escucha ese
   contenedor. Dos contenedores (o uno y el host) pueden escuchar el mismo
   puerto en su bucle local a la vez: el segundo `listen` de smoltcp falla y
   queda sólo-loopback, sin tocar la pila.
3. **UDP local.** `udp_user::UserUdp.contenedor` etiqueta cada ligado;
   `entregar` sólo cruza dentro del mismo contenedor (remitente = dueño del
   socket que envía), y el `bind` a 127.x sólo compite dentro del
   contenedor. Hacia fuera (0.0.0.0 o la IP de la interfaz) la unicidad
   sigue siendo global, reforzada por el `bind` de smoltcp.
4. **Lo que NO cambia.** La NIC, la IP, el DHCP y la tabla de sockets de
   smoltcp siguen siendo únicos: dos contenedores no pueden escuchar el
   mismo puerto **hacia fuera** a la vez, y un servicio dentro de un
   contenedor sigue siendo alcanzable desde la LAN por la IP del host si
   consigue el puerto. Red propia «de verdad» (IP distinta por contenedor)
   queda fuera de alcance (§7): haría falta una segunda `Interface` de
   smoltcp o NAT, sin necesidad real que lo pida.

### C4 — cuota de disco dura en el kernel ✅ hecha (2026-12-10)

Objetivo: que un contenedor no pueda llenar el volumen comúnmente compartido
sin que nadie se entere. Aceptada en QEMU (`--guest sys --only socker`: paso
`socker: disco` en verde; ver §6).

1. **Manifiesto y CLI.** `disco_mib` en `socker-core` (0 = sin cuota, sólo se
   escribe si ≠0) y `--disco MiB` en `socker` (`crear_topes`, persistencia
   sobre contenedor existente, ayuda). Transporte al kernel codificado en el
   bloque de raíz como línea final `disco=<bytes>` tras las capas (sin 6º
   argumento en `SYS_SPAWN_IO`); `sys_spawn_io` la separa antes de validar
   las capas.
2. **Kernel.** Campo `Process.disco_tope_bytes: u64` heredable como
   `mem`/`cpu` (con raíz nueva manda el pedido y si no, el del padre; en
   spawn sin raíz y en hilos se hereda). Conteo del árbol escribible con
   `vfs::resolve`/`stat_inode`/`read_dir` en `capas::ocupado` (suma `size` de
   `FT_FILE`, ignora `.socker-ocultos`).
3. **Puertas (devolviendo `ENOSPC`, -28).** Publicación de `WriteBuf`
   (corte parcial al hueco que quede al cerrar el último descriptor),
   `StreamWrite` (chunks al vaciar y al aceptar bytes), conversión
   `WriteBuf`→stream (el prefijo publicado) y `pwrite`/`truncate`/
   `ftruncate` crecientes. Sólo el crecimiento neto contra lo que el inodo
   ocupa hoy en disco se cobra. La foto de la cuota se toma fuera de
   `with_current`/`with_fd` y se pasa como `(tope, raíz)` — ver §8, abrazo
   `PROCS`.
4. **Lo que NO cuenta.** Las capas de solo lectura (la imagen) no se cobran:
   la cuota mide la capa de escritura. Sin `--disco`, cero coste: la puerta
   sale antes de recorrer nada.

## 5. Contrato de CLI

Implementado en C0 (cada orden acepta también su nombre de Docker):

```text
socker ejecutar|run [-d] [--base minima|vacia] [--imagen CAPA]... [--env K=V]... [--cwd DIR]
                    [--mem MiB] [--cpu PCT] [--disco MiB] <nombre> [--] [programa args...]
socker crear|create [--base minima|vacia] [--imagen CAPA]... [--mem MiB] [--cpu PCT] [--disco MiB] <nombre>
socker imagen instalar <fuente>
socker ls|ps [<nombre>]
socker parar|stop [--forzar] <nombre>
socker logs [-f] <nombre>
socker borrar|rm [--forzar] <nombre>
```

Hecho en C1: `--mem MiB`, `--cpu PCT` y `socker ps <nombre>` (procesos del
contenedor por descendencia `ppid`). Hecho en C2: `--imagen CAPA...` y
`socker imagen instalar <fuente>`. Hecho después de C2: `logs [-f]` sigue la
salida en vivo. Cómo: el fd de lectura ve el contenido que el escritor tiene
todavía en `fcache` (`Fd::File` lee de la caché por inodo), así que `logs -f`
sondea el mismo fd con `read`/`sleep_ms` y sale cuando el proceso muere,
tras drenar lo que quede. Sin kernel nuevo.

- `ejecutar` **crea si no existe** (como `docker run`). Si existe, reutiliza
  raíz y manifiesto; pedir otra `--base` es un error (125).
- Sin programa, lanza `comando=` del manifiesto (`/bin/sosh`). Un nombre sin
  `/` se busca en el `PATH` del contenedor, **dentro** de su raíz.
- `-d`: stdin cerrado, stdout a `estado/log`, sin esperar; imprime el pid.
  stderr va cerrado (el kernel *mueve* el fd del padre al hijo y no puede
  ocupar dos ranuras). El log sólo tiene contenido al cerrar el fichero,
  o sea cuando el programa termina.
- En primer plano, stdio heredado (tty) o el fd tal cual si es tubería.
- `parar` manda SIGTERM al **grupo** del contenedor (`kill(-pid)`, con
  fallback a `kill(pid)`), `--forzar`: SIGKILL. El proceso semilla nace líder
  de su grupo/sesión, así que no se toca el de la shell lanzadora.
- `borrar` se niega si hay algo en marcha, salvo `--forzar`.
- Códigos de salida: el del hijo (0–255); **127** si el programa no existe
  dentro; **125** para errores de `socker` (manifiesto inválido, nombre no
  válido, base distinta), de modo que un 125 nunca se confunda con un fallo
  del programa de dentro. Un error al crear no deja directorio a medias.
- El hijo lleva `SOCKER=<nombre>` en el entorno, y la base mínima trae
  `/etc/socker` con el nombre.

Layout en disco:

```text
/var/contenedores/<nombre>/
  contenedor.txt      # manifiesto
  rootfs/             # raíz del contenedor (C0) o capa de escritura (C2)
  estado/pid          # pid del proceso principal (se borra al terminar en primer plano)
  estado/log          # stdout con -d
```

Manifiesto (`clave=valor`, `#` comentarios, mismo estilo que `paquete.txt`;
claves desconocidas se ignoran, para que un manifiesto de C1/C2 no rompa un
socker de C0):

```text
SOCKER v1                        # v2 si hay capa= (C2)
nombre=demo
base=minima
comando=/bin/sosh
arg=...               # repetible
env=HOME=/            # repetible
env=PATH=/bin:/sbin
mem_mib=256           # C1
cpu_pct=50            # C1
capa=/var/imagenes/base   # C2, repetible, abajo→arriba
```

## 6. Criterios de aceptación

Cada fase cierra con host + invitado; el invitado usa el mismo harness que
`soso-pkg` (`xtask/src/test.rs`, `paso_ssh_sys`).

**C0 — host**

- `cargo test -p socker-core --features std`: manifiesto válido, inválido,
  `raiz` relativa, nombre con `/`, `v1` sin `capa=`.
- `cargo check -p soso-abi` con la prueba nueva de offsets de `SpawnIo`.
- `cargo xtask check` en verde.

**C0 — invitado** (`cargo xtask test -- --guest sys --only "socker"`)

| Paso | Comprobación |
|---|---|
| `socker: raíz propia` | `socker ejecutar demo --base sistema -- echo hola` sale 0 y escribe `hola`; `ls /` del host **no** muestra el fichero que el contenedor creó en `/` |
| `socker: no escapa de la raíz` | Dentro: `cd /..`, `cat ../../etc/motd` → `ENOENT`; `/etc/motd` del host no se ve |
| `socker: código de salida` | `-- /bin/falso` sale con 127 dentro del contenedor; `socker` devuelve 127, no 125 |
| `socker: error de manifiesto` | Nombre repetido con `--imagen` distinta → 125 y mensaje en stderr, sin dejar directorio a medias |

**C1 — invitado ✅** (`cargo xtask test -- --guest sys --only socker`, EXIT 0)

Binario de prueba: `user/socker-prueba` (`vista`/`mem`/`cpu`/`nieto`/`hijo`/
`duerme`/`espera`), incluido en la base mínima y copiado a `rootfs/bin`.

- `socker: vista de pids`: dentro, `getpid = 1`, el hijo interior recibe
  vista 2 y se recoge con su código (7); `kill(3)` (pid del host) → `ESRCH`
  (`VISTA kill-host=-3`).
- `socker: tope de memoria`: con `--mem 32` la prueba toca páginas hasta
  `ENOMEM` dentro del contenedor; el sistema sigue respondiendo.
- `socker: cuota de cpu`: se **mide** con dos bucles `cpu` de igual duración:
  libre 603 712 vueltas vs `--cpu 25` 215 552 (≈64 % menos; el paso exige
  <55 % del libre).
- `socker: parar mata el grupo`: `socker-prueba nieto` dentro deja un hijo
  dormido; `socker parar` lo mata a él y a su grupo, sin tocar la shell.

**C2 — invitado ✅** (`cargo xtask test -- --guest sys --only socker`)

Paso único `socker: capas` (`socker-prueba capas` dentro): dos contenedores
de la misma imagen (`/var/imagenes/img-base` con `bin/sosh`, `bin/cat`,
`bin/socker-prueba`, `base.txt`, `borrable.txt`).

- Copy-up: el primero sobrescribe `/base.txt` (`editado`) y el segundo sigue
  viendo `desde-la-capa`; el host tampoco ve el cambio.
- Borrado en capa: `rm /borrable.txt` dentro deja whiteout (`.socker-ocultos/`
  en la escritura); `stat` da `ENOENT` ahí y la imagen conserva el original.
- Dedup real: con imagen la escritura nace sin `/bin` propio (sin
  `bin/sosh` en `rootfs/`); solo contiene lo escrito y el whiteout.
- Listado fusionado: `/` no enseña `.socker-ocultos` ni el borrado.

**`logs -f` — invitado ✅** (`cargo xtask test -- --guest sys --only socker`)

Paso `socker: logs -f`: `socker-prueba emite` (una línea, espera 1,5 s, otra)
en `-d`; `socker logs -f` ve ambas sin que el escritor cierre su stdout y
termina solo cuando el proceso muere.

**C3 — invitado ✅** (`cargo xtask test -- --guest sys --only socker`)

Paso `socker: red` (`socker-prueba red`/`red-escucha`/`red-conecta`):

- Dos contenedores escuchan el mismo puerto 18500 en `-d` a la vez;
  cada uno hace eco en su bucle local (`RED_OK`); re-listen dentro del
  mismo contenedor da `EADDRINUSE` (`RED relisten=-98`).
- Conectar a 18500 desde un contenedor no alcanza ni al otro contenedor
  ni al host (`REDCONECTA_RECHAZADO`), y al revés tampoco.

**C4 — invitado ✅** (`cargo xtask test -- --guest sys --only socker`)

Paso `socker: disco` (`socker-prueba disco` dentro, contenedor con base
vacía y `--disco 1`):

- Escribe en bloques de 64 KiB hasta que el kernel responde `ENOSPC`
  (`DISCO_OK`); el `stat` desde el host muestra `/relleno` al tope sin pasar
  la cuota menos el binario de prueba.
- Los pasos anteriores (raíz, memoria, CPU, capas, red) siguen en verde: la
  puerta no añade coste sin cuota y no rompe los caminos sin contenedor.

**C5 — invitado ✅** (`cargo xtask test -- --guest sys --only socker`)

Paso `socker: redext` (`socker-prueba redext`/`redext-conecta`):

- Dos contenedores (`--ip 10.0.2.16` y `10.0.2.17`) escuchan el **mismo
  puerto** (18501) a la vez en `-d`, sin colisión; `netinfo` dentro enseña
  la IP propia de cada uno.
- El host conecta a `10.0.2.16:18501` con eco, y el contenedor `.16`
  conecta a `10.0.2.17:18501` con eco (exactamente dos `REDEXTCONECTA_OK`).
- Al final, sin servidor en `.17`, conectar da `REDEXTCONECTA_RECHAZADO`
  y nunca un tercer eco (la condición que cierra el paso).
- Los pasos anteriores (raíz, memoria, CPU, capas, red C3, disco C4)
  siguen en verde.

**C6 — invitado ✅** (`cargo xtask test -- --guest sys --only socker`)

Paso `socker: nombre` (`socker-prueba redext-nombre`/`resuelve`):

- `nombruno` (`--ip 10.0.2.16`) y `nombredos` (`--ip 10.0.2.17`) se alcanzan
  **por nombre** con eco: desde dentro (`.16` → `nombredos`) y desde el host
  (→ `nombruno`); el resolver responde desde la tabla del kernel antes que
  al DNS externo.
- Un nombre sin contenedor (`noexiste12345`) no se responde en local:
  `dns_resolve` devuelve timeout y el paso marca `RESUELVE_SIN_LOCAL`.
- Los pasos anteriores (raíz, memoria, CPU, capas, red C3, disco C4,
  redext C5) siguen en verde.

**C7 — invitado ✅ (2026-12-12)**

| Comando | Resultado | Evidencia |
|---|---|---|
| `cargo test -p socker-core` | 0, 10 pruebas | `target/socker-c7-host.log` |
| `cargo xtask test -- --guest sys --only socker` | 0, 12 pasos de socker. C7 comprobó la subred /30, las conexiones internas y a puertos publicados, UDP local y eco TCP/UDP desde el contenedor a un servicio fuera de la VM | `target/socker-c7-qemu.log` |
| `python3 target/socker-c7-entrada.py` | 0, eco desde el host por el puerto publicado y rechazo por el puerto interno. QEMU con reenvío TCP de slirp | `target/socker-c7-entrada.log` |

Pruebas con QEMU/KVM, UEFI y virtio-net. Base `daa8514a9`. SHA-256 del
diff de código y pruebas
`06a3494ce4fe0cf56ccfe248320196d3ba05db0ca410d35194d5bd1a1de71a74`.

### C5 — IP propia por contenedor ✅ hecha (2026-12-10)

Objetivo: que dos contenedores puedan escuchar el **mismo puerto hacia
fuera** a la vez, cada uno en su dirección. Aceptada en QEMU
(`--guest sys --only socker`: paso `socker: redext` en verde; ver §6).

1. **Manifiesto y CLI.** `ip: [u8; 4]` en `socker-core` (0.0.0.0 = sin IP
   propia, sólo se escribe si ≠0) con `parsear_ip`/`texto_ip` (rechaza
   0.0.0.0, 127.x, ≥224 y 255.255.255.255, y octetos con cero a la
   izquierda). `--ip A.B.C.D` en `socker` (`crear_topes`, persistencia
   sobre contenedor existente). Transporte como línea `ip=<a.b.c.d>` tras
   `disco=` en el bloque de raíz; `sys_spawn_io` la separa con
   `parsear_ip_bloque`.
2. **Kernel: alias en la única `Interface`.** `Process.ip_contenedor`
   se hereda. Al nacer la semilla, el kernel registra la IP y añade un
   `IpCidr` con el prefijo del sistema. Si la interfaz espera una IP,
   `poll` aplica los alias al configurarse por DHCP, dirección estática
   o fallback de QEMU. C8 define cuándo se retira cada alias.
3. **Bind forzado.** Dentro de un contenedor con IP propia, `listen` y
   `bind` ligan a esa dirección (aunque pidan 0.0.0.0): TCP con
   `UserTcp.bind_ip`/`alloc_ip`/`endpoint_escucha` (el `ip` que se pasa a
   `tcp_listen` se ignora si hay IP propia) y UDP con la misma regla en
   `udp_bind`. Sin IP propia, comportamiento de C3.
4. **Alcance por la IP alias.** `tcp_connect` a una IP alias registrada va
   al par loopback de usuario (`tcp_connect_alias`) con la IP destino
   como identidad del dueño (el listen de ese contenedor, en su puerto);
   UDP entrega por alias en `udp_send_to` (`cont_destino` desde la tabla)
   con el origen etiquetado por `ip_de_contenedor`. `netinfo` devuelve la
   IP del llamante si tiene IP propia.
5. El alias usa la subred del sistema, con una sola `Interface`, un
   solo DHCP y una sola tabla de sockets smoltcp. El modo predeterminado
   usa el bucle local de C3.

### C6 — nombre de contenedor resoluble ✅ hecha (2026-12-10)

Objetivo: alcanzar un contenedor con IP propia **por su nombre**, desde
otro contenedor y desde el host, sin saber su dirección. Aceptada en QEMU
(`--guest sys --only socker`: paso `socker: nombre` en verde; ver §6).

1. **Transporte.** Como `ip=` (C5): línea `nombre=<nombre>` tras `ip=` en
   el bloque de raíz; el cliente la escribe sólo si el contenedor tiene
   IP propia (sin IP no hay dirección que resolver). `sys_spawn_io` la
   separa con `nombre_valido_bloque` (mismo criterio que
   `socker_core::nombre_valido`). Sin registro nuevo.
2. **Kernel.** `Process.nombre_contenedor` se hereda junto con la IP.
   El registro de red asocia el nombre a la IP mientras haya procesos
   vivos, según C8.
3. **Resolver local.** `dns::resolve_hostname` responde desde esa tabla
   **antes** de consultar el DNS externo (y después de IPv4 literal). Un
   nombre sin contenedor registrado no se responde en local: sigue el
   camino DNS normal. Sólo resuelven contenedores **con IP propia**:
   sin `--ip` no hay entrada que registrar.
4. **Alcance TCP por la IP alias.** `find_listener_ip` busca al
   listener por `bind_ip`. Así, otro `socker run` con la misma red puede
   alcanzarlo aunque su vista de PIDs tenga otro identificador.

### C7 — subred virtual por contenedor ✅ hecha (2026-12-12)

`--red propia` asigna una IPv4 y una puerta de enlace en una subred /30.
Desde soso se llega a los servicios del contenedor por su nombre o su
dirección privada. Desde la LAN se entra por puertos publicados en la IP
del sistema con `--publicar HOST:CONT` (TCP) o `--publicar-udp HOST:CONT` (UDP).

1. El manifiesto `SOCKER v3` guarda `red=propia` y los mapeos
   `publicar=HOST:CONT` y `publicar_udp=HOST:CONT`, con puertos únicos en
   ambos extremos y protocolo. La lectura
   y escritura de v1/v2 sigue disponible para la configuración anterior.
   `--red compartida` elimina los mapeos. El cliente rechaza publicar en
   red compartida o combinar `--red propia` con `--ip`.
2. `socker_core::ip_de_red` deriva una IPv4 privada del nombre con FNV-1a.
   El cliente la envía junto con `red=propia` en el bloque de raíz de
   `SYS_SPAWN_IO`. `NetStack.redes_contenedor` registra la subred para resolución y
   entrega en el kernel. Las colisiones entre nombres se rechazan con
   `EADDRINUSE`.
3. TCP busca los listeners privados por dirección y puerto interno. UDP
   entrega por la IP a la que se ligó el socket. En ambos casos se puede
   alcanzar un servidor lanzado por una ejecución anterior de `socker run`
   sobre el mismo contenedor.
4. Los listeners publicados usan la IP del sistema en smoltcp. El kernel
   comprueba conflictos de puertos y vuelve a ligar la escucha si cambia
   la dirección de la interfaz. Los listeners privados usan la entrega
   interna.
5. TCP de salida usa la IP del sistema. UDP de salida crea un socket con
   un puerto efímero en esa misma IP y entrega las respuestas al socket
   privado. La interfaz física y DHCP se comparten.

### C8 — ciclo de vida de las direcciones ✅ hecha (2026-12-12)

La IP y el nombre pertenecen a los procesos vivos del contenedor. Al salir
la última semilla o descendiente se libera el registro. En C5 se retira
también el alias de la interfaz. Otro contenedor puede reclamar esa
dirección desde ese momento. Varios lanzamientos del mismo contenedor
comparten dirección y nombre mientras quede alguna semilla viva.

Cada semilla mantiene una referencia fuerte que heredan sus hijos e hilos.
La tabla de red conserva una referencia débil y retira las entradas vencidas
en el sondeo y al acceder a ellas. La salida normal y la terminación por señal
sueltan la referencia aunque el proceso quede zombi. Cada alta comprueba que
el nombre y la IP estén libres o pertenezcan a la misma red.

Si una ejecución en primer plano coincide con un proceso anterior registrado,
`socker` conserva el PID anterior para que el grupo siga accesible mediante
`socker parar`. La prueba del ciclo de vida cubre el alias C5 hasta la salida
de un huérfano y dos redes C7 cuyos nombres producen el mismo hash.

Verificación del 2026-12-12 con QEMU/KVM, UEFI y virtio-net. Base
`daa8514a9` con C7 en la copia de trabajo. SHA-256 del diff de código y pruebas
`0a9dfc0bc51bea2e39b48b1ecdecf18cbba482e587c7584991dbbc1177e7b14b`.

| Comando | Resultado | Evidencia |
|---|---|---|
| `cargo test -p socker-core` | 0, 10 pruebas | `target/socker-c8-host.log` |
| `cargo xtask test -- --guest sys --only socker` | 0, 13 pasos de socker, incluido el ciclo de vida de red | `target/socker-c8-qemu.log` |
| `SOSO_QEMU_SMP=4 cargo xtask test -- --guest sys --only 'ciclo de vida de red'` | 0, C8 con cuatro vCPU | `target/socker-c8-qemu-smp4.log` |
| `python3 target/socker-c7-entrada.py` | 0, eco TCP por el puerto publicado desde fuera de QEMU y rechazo por el puerto interno | `target/socker-c8-entrada.log` |

La primera pasada detectó que un `run` en primer plano reemplazaba el
PID registrado del grupo anterior. La corrección conserva el PID vivo y
la prueba final verifica que `socker parar` libera la subred.

### C9 — publicación UDP desde la interfaz compartida ✅ hecha (2026-12-12)

`--publicar-udp HOST:CONT` se guarda en el manifiesto y llega por el bloque
de `SYS_SPAWN_IO` a los procesos del contenedor. Al ligar `CONT` dentro de
la subred privada, el kernel crea un listener UDP de smoltcp en `HOST`, entrega
datagramas al socket del contenedor y usa el peer más reciente para devolver
las respuestas. Aceptada desde el host con `hostfwd=udp` de QEMU.

| Comando | Resultado | Evidencia |
|---|---|---|
| `python3 scripts/test-socker-udp-forward.py` | 0, eco UDP desde el host a `--publicar-udp 18603:18504`; QEMU/KVM, UEFI, virtio-net y slirp UDP | `target/socker-c9-udp-host.log` |
| `cargo xtask test -- --guest sys --only socker` | 0, todos los pasos C0–C8 guest con el servidor UDP C9 incluido en `socker-prueba` | `target/socker-c9-qemu.log` |

### C10 — construcción de imágenes con Sockerfile ✅ hecha (2026-12-13)

`socker build -t nombre [-f fichero] contexto` analiza un dialecto de una
etapa: `FROM`, `COPY`, `RUN`, `ENV`, `WORKDIR` y `CMD`. Las imágenes se
construyen en un directorio temporal y se publican mediante rename solo cuando
todas las instrucciones terminan bien. `COPY` queda confinado al contexto;
`RUN` ejecuta `/bin/sosh -c` dentro de la raíz de construcción. El sidecar de
la imagen conserva comando, argumentos, entorno y directorio de trabajo para
`socker run --imagen nombre`. No pretende compatibilidad Docker/OCI; directivas
desconocidas, stages múltiples y expansiones de shell no implementadas quedan
fuera del dialecto.

| Comando | Resultado | Evidencia |
|---|---|---|
| `cargo test -p socker-core` | 0, parser y validación del dialecto | `target/sockerfile-host.log` |
| `cargo xtask test -- --guest sys --only 'socker: Sockerfile'` | 0, `FROM minima`, `COPY`, `RUN`, `ENV`, `WORKDIR`, `CMD` y ejecución de la imagen | `target/sockerfile-c10-qemu.log` |
| `cargo xtask test -- --guest sys --only socker` | 0, suite guest completa de contenedores C0–C10 | `target/sockerfile-qemu.log` |

### C11 — volúmenes persistentes gestionados por socker ✅ aceptada en QEMU (2026-12-13)

`socker volumen crear|ls|borrar nombre` administra árboles persistentes bajo
`/var/volumenes/<nombre>/datos`, sin depender de una ruta seleccionada del host.
`--volumen nombre:/ruta` registra la asociación en el manifiesto del
contenedor. El kernel mantiene el montaje por proceso y enruta las operaciones
de archivos del punto de montaje directamente al árbol del volumen, incluso
con imágenes en capas; los hijos e hilos heredan el montaje. Borrar un
contenedor no borra el volumen, y borrarlo se rechaza mientras quede asociado
a un manifiesto de contenedor. No se ofrece cuota individual del volumen:
comparte el espacio del sosofs del sistema.

| Comando | Resultado | Estado/evidencia |
|---|---|---|
| `cargo check --manifest-path user/Cargo.toml -p socker --target x86_64-unknown-none` | 0 | compilación userspace |
| `cargo check --manifest-path kernel/Cargo.toml --target x86_64-unknown-none` | 0 | compilación kernel |
| `cargo xtask test -- --guest sys --only 'socker: compose'` | 0 | `target/socker-c12.log`. Rechaza borrar el volumen asociado a un contenedor parado. Lo monta en otra ruta tras borrar el contenedor y recupera el fichero. |

### C12 — Socker Compose ✅ aceptada en QEMU (2026-12-13)

Base `c126caef1` del 2026-12-13. Usa las imágenes C2/C10, la red C7–C9 y
los volúmenes C11. El lector de `socker-core` admite el subconjunto de YAML
documentado en el [manual](../MANUAL-USUARIO.md#socker-compose-c12).
Valida las referencias, las colisiones de nombres, subredes y puertos
y ordena los servicios por dependencias antes de crear recursos.

`socker compose` lee `socker-compose.yml` o el fichero indicado con `-f`.
Las órdenes de escritura se coordinan con `flock`. La marca en
`estado/compose` vincula cada contenedor con el fichero, proyecto y servicio.
Al repetir `up` se conservan los grupos activos. Si falla un lanzamiento se
intenta parar en orden inverso lo arrancado en esa llamada. Se conservan
los contenedores para consultar sus logs. `down` actúa sobre los servicios
declarados y conserva las imágenes y los volúmenes. La shell de un servicio
sin terminal mantiene su grupo y pasa la salida al log del contenedor.

| Comando y entorno | Resultado |
|---|---|
| `cargo check -p socker-core` en host | 0 |
| `cargo build --release -p socker -p sosh -p socker-prueba --target-dir ../target/user` desde `user/` | 0, ELF para `x86_64-soso-user` |
| `cargo xtask test -- --guest sys --only 'socker: compose'` | 0, `target/socker-c12.log`. El [ejemplo](../rootfs/share/socker/socker-compose.yml) conserva el servidor en el segundo `up` y ambas escrituras tras `down`. El borrado de un contenedor ajeno falla. |

### C13 — reinicio automático ✅ aceptada en QEMU

`restart: always` inicia un supervisor por servicio fuera del grupo de la
semilla y de la sesión SSH. El supervisor recoge los hijos que lanza y
reintenta con demora creciente hasta 30 s. Revalida el permiso de ejecución
y la propiedad del contenedor bajo el cerrojo de Compose. `stop`, `down`
y la reversión de un arranque cancelan la supervisión antes de parar los
grupos. El arranque tras reiniciar el sistema sigue siendo manual.

### C14 — salud y dependencias ✅ aceptada en QEMU

`healthcheck.test` acepta texto, `CMD` o `CMD-SHELL`. El supervisor entra
en el contenedor con C17 y cancela el grupo de la sonda al vencer el plazo.
Aplica `interval`, `timeout`, `retries` y `start_period`. `ps` vincula la
salud al PID actual. `depends_on` con `condition: service_healthy` espera al
primer éxito y aborta el arranque si la dependencia queda en `unhealthy`.
La política de C13 se aplica al terminar el grupo de procesos.

### C15 — redes privadas y DNS de servicios ✅ aceptada en QEMU

Cada servicio de red propia usa `proyecto:default` o las redes declaradas
en `networks`. El bloque de raíz lleva `servicio=` y una línea `privada=`
por red. El registro C8 asocia las redes a la semilla. DNS, TCP y UDP
comprueban la pertenencia a una red común antes de permitir el acceso
directo a un destino privado. El nombre corto del servicio tiene prioridad
en la red local. Se mantienen los puertos publicados y la salida NAT.

### C16 — variables de Compose ✅ aceptada en QEMU

El lector combina el `.env` del directorio del YAML con el entorno del
proceso, que tiene prioridad. Expande `${CLAVE}` y `${CLAVE:-defecto}` en
escalares una vez separados los elementos, con `$$` y comillas simples
para literales. Una variable obligatoria ausente falla antes de crear recursos.

### C17 — ejecución en caliente ✅ aceptada en QEMU

`socker exec nombre [--] programa args...` usa la línea `exec=PID` de
`SYS_SPAWN_IO`. El kernel sólo acepta al llamante del sistema, comprueba
que la semilla viva tenga la raíz esperada y reutiliza su contexto, incluida
la referencia de red. Reserva el PID de vista bajo el cerrojo de procesos.
El cliente conserva la paternidad para esperar el resultado y no modifica
`estado/pid`. La variante `sonda=PID` crea un grupo cancelable.
El supervisor drena la salida por una tubería para que escribir en ella
no falsee el resultado de la comprobación.

**Evidencia compartida del 2026-12-13**, sobre la base `c126caef1` con los
cambios C12–C17. Perfil QEMU UEFI, guest `sys`, acceso SSH por clave.

| Comando | Salida | Cobertura |
|---|---|---|
| `cargo xtask test -- --guest sys --only socker` | 0, `target/socker-c17-aceptacion.log` | Los 16 pasos de socker pasaron sin reintentos. Incluye la recuperación de salud sin cambiar de PID, la cancelación de sondas, el reinicio manual y la limpieza de conexiones entre servicios. |
| `cargo xtask test -- --guest sys --only 'socker: compose'` | 0, `target/socker-c17.log` | `compose y volumenes` y `compose supervision`. Segundo SSH, PID nuevo tras SIGKILL, parada explícita, salud correcta y timeout, resolución del alias y aislamiento TCP/UDP por IP, valor de .env, PID de vista 2 sobre imagen en capas, datos compartidos y rechazo de exec en parado. |
| `cargo test -p socker-core` | 0, `target/socker-c17-core.log` | 16 pruebas. Cobertura de precedencia, literales, interpolación de listas, errores de YAML, dependencias, tiempos, redes y colisiones. |
| `cargo check --manifest-path kernel/Cargo.toml --target x86_64-unknown-none` | 0, `target/socker-c17-kernel.log` | Kernel con cinco avisos previos. |
| `cargo check --manifest-path user/Cargo.toml --target x86_64-unknown-none -p socker -p socker-prueba -p sosh` | 0, `target/socker-c17-user.log` | Clientes y shell. |
| `cargo check -p xtask` | 0, `target/socker-c17-xtask.log` | Ejecutor de la suite. |
| `python3 scripts/test-socker-udp-forward.py` | 0, `target/socker-c17-udp-final.log` | Eco desde el host por el puerto UDP publicado en la imagen actual. |

Comprobación adicional con dos proyectos simultáneos en otra VM sobre la
misma imagen (`python3 target/socker-c17-extra.py`, salida 0, registro local
`target/socker-c17-extra.log`). Ambos ejecutaron `motor` con `restart: always`
y una sonda `[CMD, cat, /listo]`. Tras crear `/listo` mediante `exec` sólo en
`uno-motor`, pasó de `unhealthy` a `healthy` con el mismo PID 22. `dos-motor`
siguió en `unhealthy`. Al resolver `motor` desde cada contenedor se obtuvo
`10.143.23.2` y `10.67.97.2`, respectivamente. SSH recibió el código 7 de
`socker exec uno-motor socker-prueba hijo` y 127 al pedir un programa ausente.

Se comprobó también el fallo de una dependencia en una VM limpia
(`python3 target/socker-c17-rollback.py`, salida 0, registro local
`target/socker-c17-rollback.log`). Tras dos fallos de `cat /ausente`,
`up` devolvió 125. El servicio `bd` con `restart: always` quedó parado y
el cliente que exigía `service_healthy` quedó sin crear.

Durante la validación, `redext` encontró en el primer intento una conexión
pendiente de un servicio anterior. El cierre del listener ahora libera los
extremos pendientes antes de reutilizar su índice. Al terminar por señal,
los hijos pasan al recolector de huérfanos. El paso `compose supervision`
comprueba que el puerto quede limpio y que no queden procesos zombi de socker.

## 7. Fuera de alcance

Se listan para no prometerlas por omisión:

| Cosa | Por qué | Condición para retomarla |
|---|---|---|
| Imágenes Linux / OCI | ABI propio; haría falta traducción de syscalls o un Linux bajo `lxdde` | Que se decida priorizar compatibilidad sobre nativo |
| NIC virtual por contenedor y rutas configurables | C7 usa subredes virtuales y salida NAT sobre la interfaz compartida | Priorizar esos requisitos de red en una fase posterior |
| Usuarios, capabilities, seccomp | soso es monousuario | Que existan cuentas de usuario |
| Aislamiento de GPU | `SYS_GPU_*` opera el único dispositivo | Que haya más de una GPU o reparto de VRAM por proceso (ver [`PLAN-VRAM-16G-ROG.md`](PLAN-VRAM-16G-ROG.md)) |
| Aislamiento de SHM y FB | `SYS_SHM_*` y `SYS_FB_*` son globales por diseño | No es un objetivo a corto plazo: compartir pantalla es lo que se quiere |

## 8. Trampas conocidas (leer antes de tocar el kernel)

- **Los ceros de `SpawnIo` no son libres.** `log_fd` tuvo que redefinirse porque
  su `0` ya significaba otra cosa; `cwd_len` se diseñó para que el cero fuera
  «como antes». `raiz_len == 0` **tiene** que ser herencia, o un cliente viejo
  encerraría al hijo en una raíz inventada.
- **Una sola reserva por ruta.** `path::abs_path` existe tal cual para no hacer
  cinco reservas por llamada: cada `alloc` del kernel cuesta ~243 000 ciclos
  (N-013). Prefijar la raíz no puede añadir una segunda reserva: se construye la
  cadena final en el mismo recorrido.
- **Prefijar antes de normalizar es un agujero.** `..` debe resolverse en el
  espacio virtual; si se concatena la raíz primero, `../../..` sale del
  contenedor por la vía normal.
- **`PROCS` se bloquea en cada `spawn`.** Nada de trabajo pesado (recorridos de
  árbol, validaciones de manifiesto) con ese cerrojo tomado.
- **El ejecutable se resuelve dos veces de dos maneras**: por ruta en
  `spawn_console_io_cwd` y por `PATH` en `buscar_en_path`. Las dos tienen que
  usar la raíz del hijo, o el contenedor corre binarios de fuera.
- **`/models` es otro montaje.** `vfs.rs` enruta por el bit alto del inodo; una
  ruta prefijada que apunte a `/models` acabaría en sosofs y no en sosomfs. De
  ahí la excepción explícita de C0 en vez de un prefijado ciego.

- **Todo el árbol de un contenedor está bajo `/var/`.** `sys_open` trata
  distinto lo que empieza por `/var/` o `/tmp/` (con `O_APPEND` no carga el
  fichero). Mira la ruta **real**, así que dentro de un contenedor cualquier
  fichero abierto con `O_APPEND` sigue ese camino. Es correcto, pero no es lo
  mismo que fuera.
- **Lo que no pasa por una ruta no está encerrado.** `SYS_DISK_*`,
  `SYS_FS_RESIZE`, la red, el framebuffer, la GPU, `kill` a PIDs globales y
  el import de `/models` funcionan igual dentro que fuera. En C0 un contenedor
  aísla **ficheros**, no privilegios: soso es monousuario.
- **La cuota de disco no puede pedir `PROCS` desde dentro de `with_fd` (C4).**
  `PROCS` no es reentrante y `with_fd` ya lo tiene cogido: la primera versión
  de C4 colgaba la máquina en el primer write con cuota. La foto
  `(tope, raíz)` se toma **fuera** de todo `with_current`/`with_fd` y se pasa
  a las puertas; `disco_actual()` usa `try_lock` y devuelve «sin cuota» si no
  puede cogerlo al momento (el volcado al cerrar recorta, así que la cuota
  dura no se escapa). Al morir un proceso, `soltar_fds` corre con `PROCS`
  cogido: ahí no hay foto posible y el volcado publica tal cual — los
  `write` ya cortaron con `ENOSPC` al escribir.

## 9. Orden de trabajo

1. C0 kernel: `raiz` en `Process`, campos en `SpawnIo`, prefijado en
   `resolve_user_path` y en el ejecutable. Prueba de offsets.
2. C0 userspace: `socker-core` + `socker`, `--base sistema`, `ls`, `logs`,
   `borrar`.
3. C0 aceptación en QEMU y entrada en [`MANUAL-USUARIO.md`](../MANUAL-USUARIO.md).
4. ~~C1 (límites y PIDs)~~ ✅ hecha y aceptada en invitado (2026-12-10).
5. ~~C2 (capas)~~ ✅ hecha y aceptada en invitado (2026-12-10): manifiesto
   `SOCKER v2` con `capa=`, resolución en `kernel/src/task/capas.rs`,
   copy-up y whiteouts en `.socker-ocultos`, `--imagen` e `imagen instalar`.
   Hecho después: `logs [-f]` en vivo (sondeo de `fcache`, sin kernel nuevo) y
   C3 (bucle local propio).
5. ~~C3 (bucle local propio)~~ ✅ hecha y aceptada en invitado (2026-12-10):
   sockets TCP/UDP de usuario etiquetados con `Process.contenedor`;
   `find_listener`/`entregar` local sólo dentro del mismo contenedor. NIC e
   IP compartidas.
6. ~~C4 (cuota de disco dura)~~ ✅ hecha y aceptada en invitado (2026-12-10):
   `disco_mib`/`--disco`, `Process.disco_tope_bytes` heredable, puertas
   `ENOSPC` en publicación/escritura; foto de cuota fuera de `with_fd`
   (abrazo `PROCS`, §8).
7. ~~C5 (IP propia por contenedor)~~ ✅ hecha y aceptada en invitado
   (2026-12-10): `ip`/`--ip`, `Process.ip_contenedor` heredable, alias en
   la única `Interface`, bind forzado y alcance por la IP alias.
8. ~~C6 (nombre resoluble)~~ ✅ hecha y aceptada en invitado (2026-12-10):
   línea `nombre=` en el bloque de raíz, `Process.nombre_contenedor`
   heredable, `(ip, cont, nombre)` en `NetStack` y `resolve_hostname`
   respondiendo en local antes que al DNS externo; `tcp_connect_alias`
   busca al listener por su `bind_ip`.
9. ~~C7 (subred virtual, salida TCP/UDP y publicación TCP)~~ ✅ hecha y
   aceptada en invitado (2026-12-12). Manual y skill de arquitectura
   actualizados.
10. ~~C8 (ciclo de vida de las direcciones)~~ ✅ hecha y aceptada en
    invitado (2026-12-12).
11. ~~C9 (publicación UDP)~~ ✅ hecha y aceptada desde el host contra QEMU
    (2026-12-12).
12. ~~C10 (construcción con Sockerfile)~~ ✅ hecha y aceptada en guest
    (2026-12-13).
13. C11 ✅ Volúmenes gestionados, persistencia y protección contra borrado.
14. C12 ✅ Proyectos con Socker Compose y `socker-compose.yml`.
15. C13 ✅ Reinicio automático del servicio.
16. C14 ✅ Comprobaciones de salud y dependencias.
17. C15 ✅ Redes privadas y DNS por servicio.
18. C16 ✅ Interpolación de variables y fichero `.env`.
19. C17 ✅ Ejecución en contenedores activos mediante `socker exec`.

20. C18 ⏳ `socker` sobre una raíz SosoFS v12 (2026-12-25): implementado, sin
    aceptar en QEMU. Ver §«Contenedores sobre SosoFS v12».

Fases C0–C17 cerradas. La NIC dedicada y las rutas configurables siguen
fuera de alcance (§7).

## Contenedores sobre SosoFS v12 (C18)

Hasta aquí todo lo aceptado era sobre raíces v11. En una raíz v12 instalada
`socker` no podía lanzar nada: las sesiones no tienen `ContainerAdmin`, el
registro de capas sólo existía en la build de prueba y los registros de un
contenedor en segundo plano no podían cruzar de raíz.

Implementado, tras la función del kernel `v12-containers` (**ningún perfil de
release la lleva** hasta que pasen las suites):

- **Permiso.** `socker` está en la tabla de `elevacion.rs` con `ContainerAdmin`,
  sólo para uid 0 y sólo para el binario exacto de la imagen. `sosh` lo pide al
  lanzar `/bin/socker`; ni la sesión ni los procesos del contenedor lo tienen.
- **Capas y volúmenes** por el registro de capas de v12, también sin imagen. Las
  capas de una imagen quedan congeladas mientras algún contenedor la use.
- **Registros.** Los descriptores 1 y 2 pueden cruzar a la raíz del contenedor
  si son ficheros regulares abiertos sólo para escribir.
- **Señales.** Quien tiene `ContainerAdmin` en el host puede señalar procesos de
  contenedores (`stop`, `rm -f`, supervisor de Compose).
- **Modos.** `socker` conserva el modo al copiar y al extraer: en v12 el permiso
  de ejecución sólo lo da `chmod`. El setuid y el setgid no se conservan.
- **`flock`** funciona sobre ficheros v12 del host, no dentro de contenedores.

- **Volúmenes compartidos.** Varios contenedores pueden montar el mismo volumen a
  la vez. Sólo lectura es una propiedad de cada montaje: el que lo tiene así ve
  lo que escriben los demás.
- **Programas de Linux dinámicos.** El intérprete (`ld-musl`, `ld-linux`) se lee
  de la raíz del contenedor y tiene que ser ejecutable, en el lanzamiento y en
  `execve`. Como en v11, las bibliotecas que el intérprete carga aparte, además
  de libc, no están acreditadas.
- **Modos por `scp`.** `sftp-server` aplica en v12 los permisos que manda el
  cliente, sin setuid ni escritura para otros en lo que crea. El importador OCI
  del host conserva el modo de cada fichero.

- **`configs` y `secrets` de Compose.** Cada uno monta un solo fichero de
  `/var/socker-projects`, de sólo lectura y sin copiarlo en el contenedor. El
  origen no puede ser un enlace ni tener otro nombre. Mientras está montado, el
  host puede cambiar el contenido, pero no borrarlo, renombrarlo ni enlazarlo.

- **Cuota de disco.** `--disco` limita la capa propia del contenedor. Los
  volúmenes quedan fuera, como en v11.
- **Permisos de directorios.** `socker` los conserva al copiar y al extraer; el
  dueño mantiene siempre el acceso completo.

Límites: la opción `v12_storage` no se combina con un volumen escribible; no se
admite un fichero v12 como entrada estándar; los registros no cuentan para la
cuota.

Pruebas: `test-v12-overlay` (raíz sintética, con `sosh` y `socker` reales y la
denegación sin permiso) y `test-install-v12-contenedores` (por SSH, raíz
instalada, red propia, un volumen compartido, Alpine 3.22 y Compose con
`configs` y `secrets`). Para lanzar sólo esas dos en el CI:
`gh workflow run sosofs-migration.yml --ref <rama> -f solo_contenedores=true`.
