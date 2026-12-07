# Plan — contenedores («tipo Docker») en soso

Estado (2026-12-06): **propuesta**. C0–C2 sin empezar; no hay código ni contrato
en el árbol todavía.
Relacionado: [`PLAN-PAQUETES.md`](PLAN-PAQUETES.md) (packs, índices, `soso-pkg`),
[`PLAN-ACTUALIZACIONES.md`](PLAN-ACTUALIZACIONES.md) (OTA, que no se mezcla con
esto), [`SELF-HOSTING.md`](SELF-HOSTING.md) (toolchain nativa),
[`MANUAL-USUARIO.md`](../MANUAL-USUARIO.md) (sección de usuario al terminar C0).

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
| Sin tope de memoria ni cuota de CPU | `AddrSpace` crece sin contador; el reparto es round-robin puro (`RR_NEXT`/`REMAINING`) | **C1** |
| PIDs globales | `PROCS: Mutex<Vec<Process>>` es una lista única; `kill`, `waitpid` y `SYS_TCP_PEER_PID` hablan de PID global | **C1** |
| Sin tabla de montajes ni capas | `kernel/src/fs.rs` monta un sosofs (raíz) y un sosomfs (`/models`) fijos; `vfs.rs` los enruta por bit alto del inodo | **C2** |
| Pila de red única | `kernel/src/net/mod.rs:108`: `static NET: Once<Mutex<NetStack>>`; puertos y loopback globales | Fuera de alcance (§7) |
| Sin uid/gid, capabilities ni seccomp | monousuario | Fuera de alcance (§7) |
| Sin cuota de disco | el árbol del contenedor vive en el mismo sosofs que el sistema | Limitación declarada en C1 |

## 4. Fases

### C0 — raíz propia por proceso

Objetivo: `soso-ctr ejecutar demo` lanza `/bin/sosh` con `/var/contenedores/demo/rootfs`
como `/`, y nada de lo que haga se ve fuera.

**Kernel.**

1. `Process.raiz: String` (absoluta, normalizada, `/` = sin raíz). Se rellena en
   `spawn_console_io_cwd` y en los demás sitios que construyen `Process`
   (`init`, hilos: heredan la del padre).
2. `SpawnIo` gana **al final** dos campos, `raiz_ptr` y `raiz_len`, con
   `raiz_len == 0` = heredar la raíz del padre. La regla no es estética: es la
   misma convención que ya documentan `cwd_ptr`/`cwd_len`, y existe porque un
   cliente anterior escribe una estructura más corta y el kernel lee el resto
   como ceros. `0` **tiene** que significar «lo de antes». Añadir a
   `crates/soso-abi` una prueba de offsets como `pad_field_offsets`
   (`gpu_info_pad_tests`).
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

- `crates/soso-ctr-core`: manifiesto, layout, validación y resolución de
  nombres. `no_std` + feature `std` para prueba en host, igual que
  `soso-pkg-core`.
- `user/soso-ctr`: cliente. Crea el árbol, escribe `estado/pid`, abre
  `estado/log` como fd 3 del hijo (`log_fd` de `SpawnIo`), espera con
  `SYS_WAITPID` y devuelve el código de salida del hijo.
- `user/Cargo.toml` gana el miembro; `build_user` (`xtask/src/main.rs:947`) lo
  copia a `rootfs/bin` como el resto.

**Imagen base de C0.** Dos formas, sin formato nuevo todavía:

- `--base sistema`: copia `/bin` completo al `rootfs/` del contenedor (los ELF
  son estáticos: no hace falta `/lib`) y un `/etc` mínimo. Es el equivalente a
  «imagen base del sistema» y sirve para probar hoy.
- `--imagen <paquete>`: descomprime un pack de `soso-pkg` ya instalado en
  `rootfs/`. Reutiliza el contrato `paquete.pack` sin extenderlo.

**No se hace en C0:** límites, vista de PIDs, capas, red propia, usuarios.

### C1 — límites y vista de procesos

Objetivo: que un contenedor no pueda ahogar al sistema y que `ps` dentro vea
sólo los suyos.

1. **Memoria.** `AddrSpace` gana contador de páginas y tope; se comprueba en
   `ensure_mapped`, `sys_mmap` y `sys_sbrk`. Superar el tope devuelve
   `ENOMEM` al contenedor y no afecta al resto. Manifiesto: `mem_mib=` (0 = sin
   tope).
2. **CPU.** `Process` gana peso/cuota; el round-robin (`RR_NEXT`/`REMAINING`)
   salta al proceso que agotó su cuota en la ventana. Manifiesto: `cpu_pct=`
   (0 = sin cuota). Criterio honesto: se **mide** dejando dos contenedores
   compitiendo y comprobando que el que no está limitado avanza más.
3. **Vista de PIDs.** `Process` gana `contenedor: u32` y `pid_vista: u64`;
   `SYS_KILL`, `SYS_WAITPID` y `SYS_TCP_PEER_PID` traducen entre vista y PID
   real, y `SYS_KILL` de un PID fuera del contenedor devuelve `ESRCH`. Dentro,
   el primer proceso es PID 1.
4. **Ciclo de vida.** `soso-ctr parar` mata el **grupo** (`pgid`), no sólo el
   hijo; `logs` lee `estado/log`; `ps` lista los procesos del contenedor.
5. **Limitación declarada:** la red es compartida. Dos contenedores que pidan el
   mismo puerto colisionan, porque `NET` es una pila única. Se documenta en el
   manual y en el propio `soso-ctr --ayuda`; arreglarlo es §7.
6. **Limitación declarada:** sin cuota de disco. El árbol vive en el sosofs del
   sistema; contar lo que ocupa es un recorrido bajo demanda (lo que ya hace
   `soso-pkg listar`), no un límite duro.

### C2 — imágenes y capas

Objetivo: una imagen base compartida por N contenedores sin copiarla N veces,
con las escrituras de cada uno aisladas.

1. **Formato `SOSOCTR v2`**: `contenedor.txt` gana `capa=<dir>` repetible, en
   orden de abajo arriba. Las capas son directorios con el mismo layout que un
   pack (`bin/`, `share/`, `etc/`). `v1` (C0) sigue leyéndose: sin `capa=`, la
   raíz es un solo directorio.
2. **Resolución por capas** en `kernel/src/vfs.rs`: para una ruta virtual, se
   prueba de la capa de arriba abajo y gana la primera que la tenga; los
   directorios que existen en varias se fusionan en `getdents`, con la de arriba
   tapando a la de abajo por nombre.
3. **Copy-up al escribir**: la primera escritura sobre un fichero de una capa
   inferior lo copia al directorio de escritura del contenedor antes de
   modificarlo. El binario en marcha no se rompe porque `vfs.rs` ya conserva el
   contenido de un ELF en uso cuando su inodo se reemplaza (`EN_USO`).
4. **Borrado en capas**: `unlink` de un fichero de capa inferior no puede
   borrarlo (la capa es compartida); se anota en `.sosoctr-ocultos` dentro de la
   capa de escritura y la resolución lo salta.
5. **Publicar imágenes**: `soso-ctr imagen instalar <fuente>` acepta un
   directorio o un `.pack`, y `cargo xtask` puede empaquetar una capa base igual
   que hoy empaqueta `soso-pkg` (misma receta, otro manifiesto).

**No se hace en C2:** imagen por contenedor en un sosofs propio con tabla de
montajes. Sería el camino «duro» (dispositivo de bloques respaldado por fichero
+ tabla de montajes en `vfs`), y sólo compensa si más adelante se quiere
aislamiento a nivel de bloque o cuotas por contenedor.

## 5. Contrato de CLI

```text
soso-ctr ejecutar <nombre> [--imagen NOMBRE | --base sistema] [--comando CMD]
                            [--mem MiB] [--cpu PCT] [--] [args...]
soso-ctr ls
soso-ctr ps <nombre>
soso-ctr parar <nombre>
soso-ctr logs <nombre> [-f]
soso-ctr borrar <nombre>
soso-ctr imagen listar | instalar <fuente> | borrar <nombre>
```

- `ejecutar` **crea si no existe** (como `docker run`). Si existe, reutiliza
  raíz y manifiesto y sólo aplica `--comando` y los argumentos.
- `borrar` se niega si hay procesos vivos del contenedor (`EBUSY`), salvo
  `--forzar`.
- Códigos de salida: el del hijo (0–255); **125** para errores de `soso-ctr`
  (manifiesto inválido, raíz inexistente, nombre repetido), de modo que un 125
  nunca se confunda con un fallo del programa de dentro.

Layout en disco:

```text
/var/contenedores/<nombre>/
  contenedor.txt      # manifiesto
  rootfs/             # raíz del contenedor (C0) o capa de escritura (C2)
  estado/pid          # pid del proceso principal
  estado/log          # fd 3 del hijo
```

Manifiesto (`clave=valor`, `#` comentarios, mismo estilo que `paquete.txt`):

```text
SOSOCTR v1
nombre=demo
imagen=soso-base/1.0.0
raiz=rootfs
comando=/bin/sosh
env=HOME=/
env=PATH=/bin:/sbin
mem_mib=256
cpu_pct=50
```

## 6. Criterios de aceptación

Cada fase cierra con host + invitado; el invitado usa el mismo harness que
`soso-pkg` (`xtask/src/test.rs`, `paso_ssh_sys`).

**C0 — host**

- `cargo test -p soso-ctr-core --features std`: manifiesto válido, inválido,
  `raiz` relativa, nombre con `/`, `v1` sin `capa=`.
- `cargo check -p soso-abi` con la prueba nueva de offsets de `SpawnIo`.
- `cargo xtask check` en verde.

**C0 — invitado** (`cargo xtask test -- --guest sys --only "soso-ctr"`)

| Paso | Comprobación |
|---|---|
| `soso-ctr: raíz propia` | `soso-ctr ejecutar demo --base sistema -- echo hola` sale 0 y escribe `hola`; `ls /` del host **no** muestra el fichero que el contenedor creó en `/` |
| `soso-ctr: no escapa de la raíz` | Dentro: `cd /..`, `cat ../../etc/motd` → `ENOENT`; `/etc/motd` del host no se ve |
| `soso-ctr: código de salida` | `-- /bin/falso` sale con 127 dentro del contenedor; `soso-ctr` devuelve 127, no 125 |
| `soso-ctr: error de manifiesto` | Nombre repetido con `--imagen` distinta → 125 y mensaje en stderr, sin dejar directorio a medias |

**C1 — invitado**

- `soso-ctr: tope de memoria`: con `--mem 32` un `soso-std-test` que reserve de
  más muere por `ENOMEM`; el sistema sigue respondiendo y `redmon` no se altera.
- `soso-ctr: cuota de cpu`: dos contenedores con el mismo bucle, uno a
  `--cpu 50`; se **mide** y el limitado avanza al menos un 30 % menos.
- `soso-ctr: vista de pids`: dentro `pid 1`; `kill <pid del host>` desde dentro
  → `ESRCH`.
- `soso-ctr: parar mata el grupo`: un hijo lanzado por `sosh` dentro muere con
  `parar`, y `ps` del host no deja zombis huérfanos.

**C2 — invitado**

- `soso-ctr: capas compartidas`: dos contenedores de la misma imagen; escribir
  en uno no se ve en el otro; la capa base no cambia de tamaño.
- `soso-ctr: copy-up`: modificar `/bin/sosh` dentro de un contenedor no cambia
  `/bin/sosh` del host ni el del otro contenedor.
- `soso-ctr: borrado en capa`: `rm` de un fichero de la base dentro de un
  contenedor → no existe ahí, sigue existiendo en la base.
- Medición de deduplicación: dos contenedores de una base de N MiB ocupan
  «N + escrituras», no «2·N». Se mide con `find` + `stat` sobre la capa de
  escritura de cada uno (sólo debe tener lo escrito) y con los bloques usados
  del volumen antes y después (no hay `du`; el dato se toma del host).

## 7. Fuera de alcance

Se listan para no prometerlas por omisión:

| Cosa | Por qué | Condición para retomarla |
|---|---|---|
| Imágenes Linux / OCI | ABI propio; haría falta traducción de syscalls o un Linux bajo `lxdde` | Que se decida priorizar compatibilidad sobre nativo |
| Red propia por contenedor | `NET` es una pila única global (`kernel/src/net/mod.rs:108`) | Necesidad real de dos servicios escuchando el mismo puerto |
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

## 9. Orden de trabajo

1. C0 kernel: `raiz` en `Process`, campos en `SpawnIo`, prefijado en
   `resolve_user_path` y en el ejecutable. Prueba de offsets.
2. C0 userspace: `soso-ctr-core` + `soso-ctr`, `--base sistema`, `ls`, `logs`,
   `borrar`.
3. C0 aceptación en QEMU y entrada en [`MANUAL-USUARIO.md`](../MANUAL-USUARIO.md).
4. C1 (límites y PIDs) y C2 (capas) en ese orden: cada una se acepta antes de
   empezar la siguiente.
5. Actualizar la skill `soso-architecture` con lo que sea operativo (dónde se
   aplica la raíz, qué no se prefija) cuando C0 esté cerrado, no antes.
