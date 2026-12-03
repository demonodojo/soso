# Programas de Rust portados a soso

Cada subdirectorio es un programa de terceros con su receta y, si hace falta,
su parche. `pruebas/` son programas propios que comprueban partes de la std.

## Cómo portar un programa

```sh
scripts/port-rust.sh RUTA/Cargo.toml [--bin X …]
```

Compila en cruzado desde el host con la std de soso (`x86_64-unknown-soso`):
las proc macros y los `build.rs` corren en Linux, todo lo demás va para soso. Los
ELF quedan en `target/ports/out/<dir>/x86_64-unknown-soso/release/`. Para
probarlo, cópialo a `rootfs/bin/` (no versionado) y arranca con
`cargo xtask run`.

- **No pases `strip`.** La std de soso lee las cabeceras de sección desde la
  imagen cargada; `strip`/`objcopy` las mueven fuera y el programa muere con un
  page fault en `soso_entry_from_kernel`. El script ya compila sin debuginfo y
  lo comprueba.
- Tras cambiar la std (`config/rust-soso/tree`): `bash config/rust-soso/apply-patches.sh`
  (debe acabar en `apply-patches: OK`), `cargo xtask rust-build-std`, y borrar
  `target/ports/out/<dir>/x86_64-unknown-soso` para que cargo no reutilice nada
  compilado contra la std anterior.
- soso **no es `cfg(unix)`**: los crates toman su rama genérica («ni Unix ni
  Windows»), que a veces es más pobre que lo que soso puede hacer. Esa es la
  causa habitual de un parche (ver `ripgrep/`).

## Qué cubre la std de soso

| Área | Estado |
|---|---|
| Ficheros, directorios, entorno, hora, aleatoriedad | Funciona |
| Hilos, `Mutex`, canales (futex), `thread::sleep`, `yield_now` | Funciona |
| `std::process` | Funciona (`SYS_SPAWN_IO`, tuberías) |
| `IsTerminal` | Funciona (`SYS_ISATTY`) |
| `std::os::soso::io` (`AsRawFd`, `FromRawFd`, `IntoRawFd` de los sockets) | Funciona |
| `std::net` TCP (IPv4) | Funciona: `connect[_timeout]`, `bind` (también puerto 0), `accept`, direcciones, plazos de lectura/escritura, `lookup_host` (DNS, una IPv4) |
| `std::net` UDP (IPv4) | Funciona: `bind` (también puerto 0), `send_to`/`recv_from`, `connect` + `send`/`recv`, plazo de lectura, no bloqueante, `try_clone`. Hacia la red, como mucho 1472 bytes por datagrama (no se fragmenta); en local, 65507 |
| IPv6, multicast | `Unsupported` |
| `try_clone` (sockets y ficheros), modo no bloqueante | Funciona (`SYS_DUP`; `SYS_ESPERAR` con plazo 0) |
| `shutdown(Write)` | Funciona (`SYS_TCP_SHUTDOWN`) |
| `File::lock`, `lock_shared`, `try_lock*`, `unlock` | Funciona (`SYS_FLOCK`): espera de verdad; el dueño es el **proceso** (en Linux, la descripción abierta: dos `open` del mismo proceso no se excluyen en soso); se suelta al cerrar el último descriptor del proceso sobre el fichero o al morir. Directorios, no |
| `peek` | `Unsupported` |
| `set_current_dir`, `temp_dir` (`$TMPDIR` o `/tmp`), `home_dir` | Funciona |
| `current_exe`, `set_permissions`, `set_times`, `readlink` | `Unsupported` |
| `mmap` de ficheros, termios (modo crudo) | No hay |

`pruebas/std-flock` prueba los cerrojos con procesos hijos (7 casos, entre
ellos la espera y un contador que suman 4 procesos: 160 de 160 con cerrojo,
40 sin él con `--sin-cerrojo`).

Lo comprueba `pruebas/std-net` (17 casos en el guest, 2026-12-03: entre
ellos un servidor con un hilo por conexión, 20 conexiones a la vez, modo no
bloqueante y UDP local). Con `std-net 10.0.2.2:PUERTO_HTTP 10.0.2.2:PUERTO_UDP`
hace además un GET a un servidor HTTP del host y habla con un eco UDP del host
(cualquier eco vale, p. ej. un `recvfrom`/`sendto` en bucle de Python).

## Límites del kernel que hay que conocer

- **Los hilos comparten la tabla de descriptores** (desde 2026-12-03, como en
  POSIX): un socket o fichero abierto en un hilo vale en los demás, y la tabla
  se cierra cuando sale el último. Volver de `main` termina todos los hilos.
- **32 sockets UDP en todo el sistema** (`MAX_USER_UDP`); 64 datagramas en
  cola por socket, y lo que no cabe se pierde. El puerto 49152 es del DNS del
  kernel.
- **64 entradas TCP en todo el sistema** (`MAX_USER_TCP`); una conexión
  loopback gasta dos.
- **`SYS_ESPERAR` avisa por nivel** (lectura, o escritura con
  `ESPERAR_ESCRITURA`), hasta 256 entradas. Para `mio`/`tokio`, ver
  [tokio/](tokio/).
- **`connect` no tiene modo no bloqueante**: espera a que la conexión se
  establezca.
- **Búfer TCP de 64 KiB.** En un solo hilo, escribir más de eso a una conexión
  loopback que nadie lee bloquea para siempre.

## Portados

| Programa | Versión | Parche | Notas |
|---|---|---|---|
| [ripgrep](ripgrep/) | 14.1.1 | 8 líneas (stdin) | Mismos resultados que en Linux |
| [tokio](tokio/) | 1.54.1 (mio 1.2.5) | selector propio en mio; `socket2` fuera | `pruebas/tokio-net`: 5 de 5 en el guest |
| [bore](bore/) | 0.6.0 | ninguno (con el tokio de arriba) | túnel TCP; probado como cliente contra un servidor en el host |
