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
| Hilos, `Mutex`, canales (futex) | Funciona |
| `std::process` | Funciona (`SYS_SPAWN_IO`, tuberías) |
| `IsTerminal` | Funciona (`SYS_ISATTY`) |
| `std::net` TCP (IPv4) | Funciona: `connect[_timeout]`, `bind` (también puerto 0), `accept`, direcciones, plazos de lectura/escritura, `lookup_host` (DNS, una IPv4) |
| `std::net` UDP, IPv6 | `Unsupported` |
| `TcpStream::try_clone`, `peek`, `shutdown(Write)`, no bloqueante | `Unsupported` |
| `set_permissions`, `set_times`, `readlink` | `Unsupported` |
| `mmap` de ficheros, termios (modo crudo) | No hay |

Lo comprueba `pruebas/std-net` (8 casos en el guest, 2026-12-03): con
`std-net 10.0.2.2:PUERTO` hace además un GET a un servidor HTTP del host.

## Límites del kernel que hay que conocer

- **Los descriptores son por hilo.** Un hilo nace con una copia de la tabla
  del proceso y **sin** sus sockets; lo que se abre después no lo ve nadie más.
  El servidor típico (`thread::spawn(move || atender(stream))`) no funciona
  todavía: atiende las conexiones en el hilo que las aceptó.
- **8 conexiones TCP en todo el sistema** (`MAX_USER_TCP`), contando las del
  propio soso.
- **Búfer TCP de 64 KiB.** En un solo hilo, escribir más de eso a una conexión
  loopback que nadie lee bloquea para siempre.

## Portados

| Programa | Versión | Parche | Notas |
|---|---|---|---|
| [ripgrep](ripgrep/) | 14.1.1 | 8 líneas (stdin) | Mismos resultados que en Linux |
