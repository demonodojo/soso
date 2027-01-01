//! Wrappers finos sobre la instrucción `syscall`.

use core::arch::asm;
use soso_abi as abi;

/// Syscall cruda, para poder pasar punteros que un `&[u8]` no permite construir.
/// La usa la suite de regresión para comprobar que el kernel contesta EFAULT en vez
/// de tocar una dirección que no es del proceso.
pub fn raw4(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    syscall4(nr, a1, a2, a3, a4)
}

fn syscall4(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    let ret: i64;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr => ret,
            inlateout("rdi") a1 => _,
            inlateout("rsi") a2 => _,
            inlateout("rdx") a3 => _,
            inlateout("r10") a4 => _,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("r8") _,
            lateout("r9") _,
            // El kernel usa SSE (cripto, memcpy): los registros vectoriales
            // NO sobreviven a una syscall. Sin esto, con el userspace
            // compilado con AVX2 el compilador asumiría que sí.
            clobber_abi("C"),
        );
    }
    ret
}

/// Syscall de 5 argumentos: el quinto va en `r8` (socker C1: `cpu_pct` de
/// `SYS_SPAWN_IO`). El kernel preserva `r8`/`r9` en la entrada, así que
/// basta `inlateout("r8")`.
fn syscall5(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    let ret: i64;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr => ret,
            inlateout("rdi") a1 => _,
            inlateout("rsi") a2 => _,
            inlateout("rdx") a3 => _,
            inlateout("r10") a4 => _,
            inlateout("r8") a5 => _,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("r9") _,
            clobber_abi("C"),
        );
    }
    ret
}

fn syscall1(nr: u64, a1: u64) -> i64 {
    syscall4(nr, a1, 0, 0, 0)
}

/// Termina **sólo el hilo que llama** (el idioma de los hilos de `thread`).
/// Para acabar el programa, [`exit_group`].
pub fn exit(code: u8) -> ! {
    syscall1(abi::SYS_EXIT, code as u64);
    unreachable!()
}

/// Termina el programa entero: todos sus hilos y luego éste. Es la salida de
/// `main`; con `exit` a secas los hilos sobrevivían al programa y, como
/// comparten la tabla de descriptores, le retenían ficheros y sockets.
pub fn exit_group(code: u8) -> ! {
    syscall1(abi::SYS_EXIT_GROUP, code as u64);
    unreachable!()
}

/// Sale como panic de usuario y deja al kernel la rsp del contexto original
/// para incluir palabras de pila en el informe de diagnóstico.
pub fn exit_panic(rsp: u64) -> ! {
    syscall4(abi::SYS_EXIT, 101, rsp, 0, 0);
    unreachable!()
}

pub fn read(fd: u64, buf: &mut [u8]) -> i64 {
    syscall4(abi::SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64, 0)
}

/// Lee hasta `len` bytes con límite de espera (`timeout_ms`; 0 = bloqueante).
pub fn read_timeout(fd: u64, buf: &mut [u8], timeout_ms: u64) -> i64 {
    syscall4(
        abi::SYS_READ_TIMEOUT,
        fd,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        timeout_ms,
    )
}

pub fn write(fd: u64, buf: &[u8]) -> i64 {
    syscall4(abi::SYS_WRITE, fd, buf.as_ptr() as u64, buf.len() as u64, 0)
}

pub fn open(path: &str, flags: u64) -> i64 {
    syscall4(abi::SYS_OPEN, path.as_ptr() as u64, path.len() as u64, flags, 0)
}

pub fn close(fd: u64) -> i64 {
    syscall1(abi::SYS_CLOSE, fd)
}

pub fn seek(fd: u64, off: i64, whence: u64) -> i64 {
    syscall4(abi::SYS_SEEK, fd, off as u64, whence, 0)
}

pub fn stat(path: &str, out: &mut abi::Stat) -> i64 {
    syscall4(
        abi::SYS_STAT,
        path.as_ptr() as u64,
        path.len() as u64,
        out as *mut abi::Stat as u64,
        0,
    )
}

pub fn getdents(fd: u64, buf: &mut [abi::Dirent]) -> i64 {
    syscall4(
        abi::SYS_GETDENTS,
        fd,
        buf.as_mut_ptr() as u64,
        (buf.len() * abi::DIRENT_SIZE) as u64,
        0,
    )
}

pub fn mkdir(path: &str) -> i64 {
    syscall4(abi::SYS_MKDIR, path.as_ptr() as u64, path.len() as u64, 0, 0)
}

pub fn unlink(path: &str) -> i64 {
    syscall4(abi::SYS_UNLINK, path.as_ptr() as u64, path.len() as u64, 0, 0)
}

pub fn chdir(path: &str) -> i64 {
    syscall4(abi::SYS_CHDIR, path.as_ptr() as u64, path.len() as u64, 0, 0)
}

pub fn getcwd(buf: &mut [u8]) -> i64 {
    syscall4(
        abi::SYS_GETCWD,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
    )
}

pub fn spawn(path: &str, args: &str) -> i64 {
    syscall4(
        abi::SYS_SPAWN,
        path.as_ptr() as u64,
        path.len() as u64,
        args.as_ptr() as u64,
        args.len() as u64,
    )
}

/// Lanza un programa a partir de una **línea** de argumentos.
///
/// La línea se parte por espacios, porque eso es lo que una línea significa.
/// Antes se metía entera como **un solo** argumento, y funcionaba sólo porque
/// `entry!` la volvía a juntar al otro lado; al quitar ese juntado (T62),
/// `spawn_io("/bin/soso-improve", "eco-servidor 9460")` pasó a lanzar una orden
/// llamada literalmente «eco-servidor 9460». El síntoma fue un
/// `ECONNREFUSED` en el puerto: nadie llegó a escuchar.
///
/// Quien tenga que pasar un argumento **con** espacios usa [`spawn_io_ex`],
/// que lleva argv de verdad y no pasa por aquí.
pub fn spawn_io(path: &str, args: &str, stdin: u64, stdout: u64, stderr: u64) -> i64 {
    let piezas: alloc::vec::Vec<&str> = args.split_whitespace().collect();
    let mut argv: alloc::vec::Vec<&str> = alloc::vec::Vec::with_capacity(piezas.len() + 1);
    argv.push(path);
    argv.extend(piezas);
    spawn_io_ex(path, &argv, &[], stdin, stdout, stderr)
}

/// `argv[0]` suele ser el nombre del binario; el resto son argumentos.
pub fn spawn_io_ex(
    path: &str,
    argv: &[&str],
    env: &[&str],
    stdin: u64,
    stdout: u64,
    stderr: u64,
) -> i64 {
    spawn_io_full(
        path,
        argv,
        env,
        [stdin, stdout, stderr, abi::FD_KERNEL_LOG],
    )
}

/// Spawn con control explícito de los cuatro descriptores estándar (0–3).
pub fn spawn_io_full(path: &str, argv: &[&str], env: &[&str], fds: [u64; 4]) -> i64 {
    spawn_io_cwd(path, argv, env, fds, "")
}

/// Como [`spawn_io_full`], lanzando al hijo **en** `cwd` (N-003).
///
/// `cwd` vacío hereda el del padre. Existe porque el `chdir` es del **proceso**
/// y no de la llamada: sin esto, lanzar dos herramientas a la vez en
/// directorios distintos obligaba a serializarlas o a que un hilo viera el
/// directorio cambiado por debajo.
pub fn spawn_io_cwd(
    path: &str,
    argv: &[&str],
    env: &[&str],
    fds: [u64; 4],
    cwd: &str,
) -> i64 {
    spawn_io_raiz(path, argv, env, fds, cwd, "")
}

/// Como [`spawn_io_cwd`], encerrando al hijo en `raiz` (socker): esa ruta
/// pasa a ser su `/`, y `path` y `cwd` se resuelven **dentro** de ella.
/// `raiz` vacía hereda la del padre. El kernel la recibe en los argumentos 2
/// y 3 de `SYS_SPAWN_IO`, no en `SpawnIo` (ver `sys_spawn_io`).
pub fn spawn_io_raiz(
    path: &str,
    argv: &[&str],
    env: &[&str],
    fds: [u64; 4],
    cwd: &str,
    raiz: &str,
) -> i64 {
    use alloc::string::String;
    use alloc::vec::Vec;

    let args_joined = if argv.len() > 1 {
        argv[1..].join(" ")
    } else if argv.len() == 1 {
        String::new()
    } else {
        String::new()
    };

    let mut argv_table: Vec<u64> = Vec::with_capacity(argv.len() * 2);
    for a in argv {
        argv_table.push(a.as_ptr() as u64);
        argv_table.push(a.len() as u64);
    }
    let mut env_table: Vec<u64> = Vec::with_capacity(env.len() * 2);
    for e in env {
        env_table.push(e.as_ptr() as u64);
        env_table.push(e.len() as u64);
    }

    let opts = abi::SpawnIo {
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u64,
        args_ptr: args_joined.as_ptr() as u64,
        args_len: args_joined.len() as u64,
        stdin_fd: fds[0],
        stdout_fd: fds[1],
        stderr_fd: fds[2],
        log_fd: fds[3],
        argv_ptr: if argv.is_empty() {
            0
        } else {
            argv_table.as_ptr() as u64
        },
        argv_count: argv.len() as u64,
        envp_ptr: if env.is_empty() {
            0
        } else {
            env_table.as_ptr() as u64
        },
        envp_count: env.len() as u64,
        cwd_ptr: cwd.as_ptr() as u64,
        cwd_len: cwd.len() as u64,
    };
    syscall5(
        abi::SYS_SPAWN_IO,
        &opts as *const abi::SpawnIo as u64,
        raiz.as_ptr() as u64,
        raiz.len() as u64,
        0,
        0,
    )
}

/// Como [`spawn_io_raiz`], con los topes C1 de socker: `mem_tope_paginas`
/// (0 = sin tope) en el 4º argumento y `cpu_pct` (0 = sin cuota) en el 5º
/// (`r8`). Sin raíz nueva se heredan los topes del padre.
#[allow(clippy::too_many_arguments)]
pub fn spawn_io_raiz_topes(
    path: &str,
    argv: &[&str],
    env: &[&str],
    fds: [u64; 4],
    cwd: &str,
    raiz: &str,
    mem_tope_paginas: u64,
    cpu_pct: u64,
) -> i64 {
    // Reutiliza la construcción de `spawn_io_raiz` duplicando su cuerpo
    // mínimo: extraer un helper exigiría tocar la ruta caliente de spawn.
    use alloc::string::String;
    use alloc::vec::Vec;

    let args_joined = if argv.len() > 1 {
        argv[1..].join(" ")
    } else {
        String::new()
    };
    let mut argv_table: Vec<u64> = Vec::with_capacity(argv.len() * 2);
    for a in argv {
        argv_table.push(a.as_ptr() as u64);
        argv_table.push(a.len() as u64);
    }
    let mut env_table: Vec<u64> = Vec::with_capacity(env.len() * 2);
    for e in env {
        env_table.push(e.as_ptr() as u64);
        env_table.push(e.len() as u64);
    }
    let opts = abi::SpawnIo {
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u64,
        args_ptr: args_joined.as_ptr() as u64,
        args_len: args_joined.len() as u64,
        stdin_fd: fds[0],
        stdout_fd: fds[1],
        stderr_fd: fds[2],
        log_fd: fds[3],
        argv_ptr: if argv.is_empty() { 0 } else { argv_table.as_ptr() as u64 },
        argv_count: argv.len() as u64,
        envp_ptr: if env.is_empty() { 0 } else { env_table.as_ptr() as u64 },
        envp_count: env.len() as u64,
        cwd_ptr: cwd.as_ptr() as u64,
        cwd_len: cwd.len() as u64,
    };
    syscall5(
        abi::SYS_SPAWN_IO,
        &opts as *const abi::SpawnIo as u64,
        raiz.as_ptr() as u64,
        raiz.len() as u64,
        mem_tope_paginas,
        cpu_pct,
    )
}

/// Como [`spawn_io_raiz_topes`], con capas de solo lectura C2: el argumento
/// de raíz viaja como bloque multilínea `raiz\ncapa…` (escritura en la
/// primera línea, capas de abajo arriba en las siguientes). Un cliente sin
/// capas pasa una sola línea y el kernel no ve diferencia. Sin raíz nueva
/// (`raiz` vacía) se heredan — y este bloque se ignora igual que la raíz.
#[allow(clippy::too_many_arguments)]
pub fn spawn_io_raiz_topes_capas(
    path: &str,
    argv: &[&str],
    env: &[&str],
    fds: [u64; 4],
    cwd: &str,
    raiz: &str,
    capas: &[&str],
    mem_tope_paginas: u64,
    cpu_pct: u64,
) -> i64 {
    use alloc::string::String;
    let mut bloque = String::from(raiz);
    for c in capas {
        bloque.push('\n');
        bloque.push_str(c);
    }
    spawn_io_raiz_topes(path, argv, env, fds, cwd, &bloque, mem_tope_paginas, cpu_pct)
}

pub fn pipe() -> Result<(u64, u64), i64> {
    let v = syscall1(abi::SYS_PIPE, 0);
    if v < 0 {
        Err(v)
    } else {
        let read_fd = v as u64 & 0xffff_ffff;
        let write_fd = (v as u64) >> 32;
        Ok((read_fd, write_fd))
    }
}

/// «sudo de capacidades»: pide `mask` (`abi::CAP_*`) para el **siguiente**
/// spawn de este proceso. El kernel decide en ese spawn contra su política.
pub fn cap_request(mask: u64) -> i64 {
    syscall1(abi::SYS_CAP_REQUEST, mask)
}

pub fn wait() -> Result<(u64, u8), i64> {
    let v = syscall1(abi::SYS_WAIT, 0);
    if v < 0 { Err(v) } else { Ok(abi::wait_decode(v)) }
}

/// `waitpid(pid, flags)`: `Ok(None)` con `WNOHANG` y nada que recoger; si no,
/// `(pid, tipo, código)` con `tipo` en `abi::WAIT_EXIT/STOP/CONT`.
pub fn waitpid(pid: i64, flags: u64) -> Result<Option<(u64, u8, u8)>, i64> {
    let v = syscall4(abi::SYS_WAITPID, pid as u64, flags, 0, 0);
    if v < 0 {
        Err(v)
    } else if v == 0 {
        Ok(None)
    } else {
        Ok(Some(abi::waitpid_decode(v as u64)))
    }
}

pub fn getpid() -> u64 {
    syscall1(abi::SYS_GETPID, 0) as u64
}

pub fn kill(pid: i64, sig: u64) -> i64 {
    syscall4(abi::SYS_KILL, pid as u64, sig, 0, 0)
}

pub fn setpgid(pid: u64, pgid: u64) -> i64 {
    syscall4(abi::SYS_SETPGID, pid, pgid, 0, 0)
}

pub fn setsid() -> i64 {
    syscall1(abi::SYS_SETSID, 0)
}

pub fn tcsetpgrp(pgid: u64) -> i64 {
    syscall1(abi::SYS_TCSETPGRP, pgid)
}

pub fn sbrk(delta: i64) -> i64 {
    syscall1(abi::SYS_SBRK, delta as u64)
}

pub fn sleep_ms(ms: u64) -> i64 {
    syscall1(abi::SYS_SLEEP_MS, ms)
}

pub fn halt() -> i64 {
    syscall1(abi::SYS_HALT, abi::HALT_APAGAR)
}

pub fn reboot() -> i64 {
    syscall1(abi::SYS_HALT, abi::HALT_REINICIAR)
}

/// Mapea un fichero o región anónima. `fd == u64::MAX` para anónimo.
pub fn mmap(addr: u64, len: u64, fd: u64, offset: u64) -> i64 {
    syscall4(abi::SYS_MMAP, addr, len, fd, offset)
}

pub fn munmap(addr: u64, len: u64) -> i64 {
    syscall4(abi::SYS_MUNMAP, addr, len, 0, 0)
}

pub fn gpu_info(out: &mut abi::GpuInfo) -> i64 {
    syscall4(abi::SYS_GPU_INFO, out as *mut abi::GpuInfo as u64, 0, 0, 0)
}

pub fn gpu_alloc(size: u64) -> i64 {
    syscall4(abi::SYS_GPU_ALLOC, size, abi::GPU_ALLOC_GART, 0, 0)
}

/// Reserva en VRAM del dispositivo (pesos residentes G6). Si no hay GSP, cae a
/// heap del kernel como TTM fallback.
pub fn gpu_alloc_vram(size: u64) -> i64 {
    syscall4(abi::SYS_GPU_ALLOC, size, abi::GPU_ALLOC_VRAM, 0, 0)
}

pub fn gpu_map(handle: u64, ptr: u64, len: u64) -> i64 {
    syscall4(abi::SYS_GPU_MAP, handle, ptr, len, 0)
}

pub fn gpu_read(handle: u64, ptr: u64, len: u64) -> i64 {
    syscall4(abi::SYS_GPU_READ, handle, ptr, len, 0)
}

/// Como [`gpu_read`], desde `off` bytes dentro del búfer.
pub fn gpu_read_at(handle: u64, ptr: u64, len: u64, off: u64) -> i64 {
    syscall4(abi::SYS_GPU_READ, handle, ptr, len, off)
}

/// Libera un búfer del dispositivo. Devuelve sus bytes, que vuelven a la VRAM
/// contable: sin esto, cachear pesos en el dispositivo es una fuga garantizada.
pub fn gpu_free(handle: u64) -> i64 {
    syscall1(abi::SYS_GPU_FREE, handle)
}

pub fn gpu_submit(cmd: &[u8]) -> i64 {
    syscall4(abi::SYS_GPU_SUBMIT, cmd.as_ptr() as u64, cmd.len() as u64, 0, 0)
}

pub fn gpu_wait(fence: u64) -> i64 {
    syscall1(abi::SYS_GPU_WAIT, fence)
}

/// Crea un hilo: `entry(arg)` con pila en `stack_top` (tope, alineado).
///
/// El hilo hereda la base FS del que llama. Lo normal es `thread::spawn`, que
/// le da TCB propio, pila con guarda y liberación en `join`.
pub fn thread_spawn(entry: u64, arg: u64, stack_top: u64, join_uaddr: u64) -> i64 {
    syscall4(abi::SYS_THREAD_SPAWN, entry, arg, stack_top, join_uaddr)
}

pub fn futex_wait(addr: *const u32, expected: u32) -> i64 {
    futex_wait_timeout(addr, expected, 0)
}

/// Como `futex_wait`, con plazo **relativo** en ms; `0` = sin plazo.
///
/// Devuelve `0` si despertó (por `futex_wake` o porque el valor ya había
/// cambiado) y `-ETIMEDOUT` si venció el plazo. Distinguir las dos cosas es el
/// motivo de T73: sin ello, quien pone un plazo no puede saber si comprobar la
/// condición o rendirse.
pub fn futex_wait_timeout(addr: *const u32, expected: u32, timeout_ms: u64) -> i64 {
    syscall4(
        abi::SYS_FUTEX,
        abi::FUTEX_WAIT,
        addr as u64,
        expected as u64,
        timeout_ms,
    )
}

pub fn futex_wake(addr: *const u32, n: u64) -> i64 {
    syscall4(abi::SYS_FUTEX, abi::FUTEX_WAKE, addr as u64, 0, n)
}

pub fn ncpu() -> i64 {
    syscall1(abi::SYS_NCPU, 0)
}

pub fn uptime_ms() -> i64 {
    syscall1(abi::SYS_UPTIME_MS, 0)
}

/// Si `fd` es una terminal (la consola o un PTY): ahí se puede reescribir una
/// línea de progreso con `\r`; en un fichero o una tubería, no.
pub fn isatty(fd: u64) -> bool {
    syscall1(abi::SYS_ISATTY, fd) > 0
}

pub fn meminfo(out: &mut abi::MemInfo) -> i64 {
    syscall4(
        abi::SYS_MEMINFO,
        out as *mut abi::MemInfo as u64,
        0,
        0,
        0,
    )
}

pub fn netinfo(out: &mut abi::NetInfo) -> i64 {
    syscall4(
        abi::SYS_NETINFO,
        out as *mut abi::NetInfo as u64,
        0,
        0,
        0,
    )
}

/// Batería y cargador (`SYS_BATERIA`). `-ENOSYS` con un kernel viejo. La
/// primera llamada tras arrancar carga las tablas ACPI y tarda.
pub fn bateria(out: &mut abi::Bateria) -> i64 {
    syscall4(abi::SYS_BATERIA, out as *mut abi::Bateria as u64, 0, 0, 0)
}

/// Como [`bateria`] pero sin cargar tablas ni esperar: `-EAGAIN` si aún no hay
/// ninguna lectura.
pub fn bateria_sin_esperar(out: &mut abi::Bateria) -> i64 {
    syscall4(abi::SYS_BATERIA, out as *mut abi::Bateria as u64, abi::BATERIA_SIN_ESPERAR, 0, 0)
}

/// Estado ampliado de la red: motivo de la dirección, lease, DNS.
pub fn net_detalle(out: &mut abi::NetDetalle) -> i64 {
    syscall4(
        abi::SYS_NETCFG,
        abi::NETCFG_ESTADO,
        out as *mut abi::NetDetalle as u64,
        0,
        0,
    )
}

/// `ip estatica`: `texto` es `<a.b.c.d/p> [gw <ip>] [dns <ip>]`.
pub fn net_estatica(texto: &str) -> i64 {
    syscall4(
        abi::SYS_NETCFG,
        abi::NETCFG_ESTATICA,
        texto.as_ptr() as u64,
        texto.len() as u64,
        0,
    )
}

/// `ip dhcp`.
pub fn net_dhcp() -> i64 {
    syscall4(abi::SYS_NETCFG, abi::NETCFG_DHCP, 0, 0, 0)
}

/// `ip medio auto`.
pub fn net_medio_auto() -> i64 {
    syscall4(abi::SYS_NETCFG, abi::NETCFG_MEDIO_AUTO, 0, 0, 0)
}

/// Ráfaga de la tarjeta: `(del driver, en uso)`, 0 = sin límite. `Err` con un
/// kernel anterior a 2026-12-03.
pub fn net_rafaga() -> Result<(u32, u32), i64> {
    let r = syscall4(abi::SYS_NETCFG, abi::NETCFG_RAFAGA_LEER, 0, 0, 0);
    if r < 0 {
        return Err(r);
    }
    Ok(((r as u64 >> 32) as u32, r as u32))
}

/// `shutdown(Write)` de un socket TCP: el otro extremo ve el fin de flujo y
/// este puede seguir leyendo.
pub fn tcp_shutdown(fd: u64) -> i64 {
    syscall1(abi::SYS_TCP_SHUTDOWN, fd)
}

/// Contadores de la tarjeta de red (`NETCFG_CONTADORES`). Cada lectura pone a
/// cero el hueco máximo de sondeo.
pub fn net_contadores() -> Result<abi::NetContadores, i64> {
    let mut c = abi::NetContadores::default();
    let r = syscall4(
        abi::SYS_NETCFG,
        abi::NETCFG_CONTADORES,
        &mut c as *mut abi::NetContadores as u64,
        core::mem::size_of::<abi::NetContadores>() as u64,
        0,
    );
    if r < 0 {
        return Err(r);
    }
    Ok(c)
}

/// `ip rafaga N` (0 = la del driver).
pub fn net_fijar_rafaga(n: u64) -> i64 {
    syscall4(abi::SYS_NETCFG, abi::NETCFG_RAFAGA, n, 0, 0)
}

/// ICMP Echo a `addr`. `timeout_ms == 0` → 1000 ms. Devuelve RTT en ms o -errno.
pub fn ping(addr: [u8; 4], timeout_ms: u64) -> i64 {
    syscall4(
        abi::SYS_PING,
        u32::from_be_bytes(addr) as u64,
        timeout_ms,
        0,
        0,
    )
}

pub fn iostat(out: &mut abi::IoStat) -> i64 {
    syscall4(abi::SYS_IOSTAT, out as *mut abi::IoStat as u64, 0, 0, 0)
}

pub fn fs_resize(op: u64, arg: u64, out: &mut abi::FsSpaceInfo) -> i64 {
    syscall4(
        abi::SYS_FS_RESIZE,
        op,
        arg,
        out as *mut abi::FsSpaceInfo as u64,
        0,
    )
}

pub fn pslist(out: &mut [abi::ProcInfo]) -> i64 {
    syscall4(
        abi::SYS_PSLIST,
        out.as_mut_ptr() as u64,
        out.len() as u64,
        0,
        0,
    )
}

pub fn disk_list(out: &mut [abi::DiskInfo]) -> i64 {
    syscall4(
        abi::SYS_DISK_LIST,
        out.as_mut_ptr() as u64,
        out.len() as u64,
        0,
        0,
    )
}

pub fn disk_read(id: u32, lba: u64, buf: &mut [u8]) -> i64 {
    syscall4(
        abi::SYS_DISK_READ,
        id as u64,
        lba,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    )
}

pub fn disk_write(id: u32, lba: u64, buf: &[u8]) -> i64 {
    syscall4(
        abi::SYS_DISK_WRITE,
        id as u64,
        lba,
        buf.as_ptr() as u64,
        buf.len() as u64,
    )
}

pub fn disk_flush(id: u32) -> i64 {
    syscall4(abi::SYS_DISK_FLUSH, id as u64, 0, 0, 0)
}

/// Ver `SYS_DISK_RETIRE`: después, el sistema de ese disco ya no arranca.
pub fn disk_retire(id: u32, disk_guid: &[u8; 16], nota: &[u8]) -> i64 {
    let (p, n) = (nota.as_ptr() as u64, nota.len() as u64);
    syscall4(abi::SYS_DISK_RETIRE, id as u64, disk_guid.as_ptr() as u64, p, n)
}

/// Deja la petición de entrada de arranque en `SOSOBOOT.TXT` de la ESP live,
/// para que el shim UEFI la registre en el siguiente arranque.
pub fn bootreq_write(buf: &[u8]) -> i64 {
    syscall4(
        abi::SYS_BOOTREQ_WRITE,
        buf.as_ptr() as u64,
        buf.len() as u64,
        0,
        0,
    )
}

/// Lee `SOSOBOOT.TXT`; `buf.len()` debe ser múltiplo de 512.
pub fn bootreq_read(buf: &mut [u8]) -> i64 {
    syscall4(
        abi::SYS_BOOTREQ_READ,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
    )
}

/// Volcado inmediato del log de consola a `SOSOLOG.TXT` en la ESP live.
pub fn fatlog_flush() -> i64 {
    syscall4(abi::SYS_FATLOG_FLUSH, 0, 0, 0, 0)
}

/// Lee el ring de registros de aplicaciones (offset 0 = byte más antiguo).
pub fn log_read(offset: u64, buf: &mut [u8]) -> i64 {
    syscall4(
        abi::SYS_LOG_READ,
        offset,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
    )
}

/// Versión del kernel (`version build`). Devuelve bytes escritos o errno.
pub fn version(buf: &mut [u8]) -> i64 {
    syscall4(
        abi::SYS_VERSION,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
    )
}

/// Escribe en el hueco de actualización de la ESP (offset múltiplo de 512).
pub fn upd_write(which: u64, offset: u64, buf: &[u8]) -> i64 {
    syscall4(
        abi::SYS_UPD_WRITE,
        which,
        offset,
        buf.as_ptr() as u64,
        buf.len() as u64,
    )
}

/// Lee del hueco de actualización (longitud múltiplo de 512).
pub fn upd_read(which: u64, offset: u64, buf: &mut [u8]) -> i64 {
    syscall4(
        abi::SYS_UPD_READ,
        which,
        offset,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    )
}

pub fn som_begin(name: &str) -> i64 {
    syscall4(
        abi::SYS_SOM_BEGIN,
        name.as_ptr() as u64,
        name.len() as u64,
        0,
        0,
    )
}

pub fn som_put(rel: &str, data: &[u8]) -> i64 {
    syscall4(
        abi::SYS_SOM_PUT,
        rel.as_ptr() as u64,
        rel.len() as u64,
        data.as_ptr() as u64,
        data.len() as u64,
    )
}

pub fn som_commit() -> i64 {
    syscall4(abi::SYS_SOM_COMMIT, 0, 0, 0, 0)
}

pub fn som_abort() -> i64 {
    syscall4(abi::SYS_SOM_ABORT, 0, 0, 0, 0)
}

/// Borra un modelo de `/models` (sólo en SosoFS v12).
pub fn som_remove(name: &str) -> i64 {
    syscall4(abi::SYS_SOM_REMOVE, name.as_ptr() as u64, name.len() as u64, 0, 0)
}

pub fn som_scratch_alloc(size: u64) -> i64 {
    syscall4(abi::SYS_SOM_SCRATCH_ALLOC, size, 0, 0, 0)
}

pub fn som_scratch_write(start_lba: u64, offset: u64, data: &[u8]) -> i64 {
    syscall4(
        abi::SYS_SOM_SCRATCH_WRITE,
        start_lba,
        offset,
        data.as_ptr() as u64,
        data.len() as u64,
    )
}

pub fn som_scratch_read(start_lba: u64, offset: u64, buf: &mut [u8]) -> i64 {
    syscall4(
        abi::SYS_SOM_SCRATCH_READ,
        start_lba,
        offset,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    )
}

pub fn som_scratch_free() -> i64 {
    syscall4(abi::SYS_SOM_SCRATCH_FREE, 0, 0, 0, 0)
}

pub fn tcp_connect(addr: &abi::SockAddr, timeout_ms: u64) -> i64 {
    syscall4(
        abi::SYS_TCP_CONNECT,
        addr as *const abi::SockAddr as u64,
        timeout_ms,
        0,
        0,
    )
}

pub fn tcp_listen(port: u16) -> i64 {
    tcp_listen_with_backlog(port, 0)
}

/// Listen with an explicit queue length (zero = kernel default).
pub fn tcp_listen_with_backlog(port: u16, backlog: u64) -> i64 {
    syscall4(abi::SYS_TCP_LISTEN, port as u64, backlog, 0, 0)
}

/// Immediate accept; EAGAIN if there is no queued connection.
pub fn tcp_try_accept(listener_fd: u64) -> i64 {
    syscall4(abi::SYS_TCP_ACCEPT, listener_fd, 0, abi::TCP_ACCEPT_NONBLOCK, 0)
}

pub fn tcp_accept(listener_fd: u64, timeout_ms: u64) -> i64 {
    syscall4(abi::SYS_TCP_ACCEPT, listener_fd, timeout_ms, 0, 0)
}

/// Lee exactamente `buf.len()` bytes o falla.
pub fn read_exact(fd: u64, buf: &mut [u8]) -> Result<(), i64> {
    let mut off = 0usize;
    while off < buf.len() {
        let n = read(fd, &mut buf[off..]);
        if n < 0 {
            return Err(n);
        }
        if n == 0 {
            return Err(-abi::EIO);
        }
        off += n as usize;
    }
    Ok(())
}

/// Escribe exactamente `buf` o falla.
pub fn write_all(fd: u64, buf: &[u8]) -> Result<(), i64> {
    let mut off = 0usize;
    while off < buf.len() {
        let n = write(fd, &buf[off..]);
        if n < 0 {
            return Err(n);
        }
        if n == 0 {
            return Err(-abi::EIO);
        }
        off += n as usize;
    }
    Ok(())
}

pub fn wifi_scan(out: &mut [abi::WifiBss]) -> i64 {
    syscall4(
        abi::SYS_WIFI_SCAN,
        out.as_mut_ptr() as u64,
        out.len() as u64,
        0,
        0,
    )
}

pub fn wifi_status(out: &mut abi::WifiStatus) -> i64 {
    syscall4(
        abi::SYS_WIFI_STATUS,
        out as *mut abi::WifiStatus as u64,
        0,
        0,
        0,
    )
}

pub fn wifi_connect(ssid: &str, psk: Option<&str>) -> i64 {
    let (psk_ptr, psk_len) = match psk {
        Some(p) if !p.is_empty() => (p.as_ptr() as u64, p.len() as u64),
        _ => (0, 0),
    };
    syscall4(
        abi::SYS_WIFI_CONNECT,
        ssid.as_ptr() as u64,
        ssid.len() as u64,
        psk_ptr,
        psk_len,
    )
}

pub fn dns_resolve(host: &str, out: &mut [u8; 4]) -> Result<(), i64> {
    let r = syscall4(
        abi::SYS_DNS_RESOLVE,
        host.as_ptr() as u64,
        host.len() as u64,
        out.as_mut_ptr() as u64,
        0,
    );
    if r < 0 {
        Err(r)
    } else {
        Ok(())
    }
}

/// IPv4 + puerto en formato de red.
pub fn sock_addr(a: u8, b: u8, c: u8, d: u8, port: u16) -> abi::SockAddr {
    abi::SockAddr {
        addr: [a, b, c, d],
        port,
        _pad: 0,
    }
}

pub fn audio_open(fmt: &abi::AudioFormat) -> i64 {
    syscall4(
        abi::SYS_AUDIO_OPEN,
        fmt as *const abi::AudioFormat as u64,
        0,
        0,
        0,
    )
}

pub fn audio_read(buf: &mut [u8], overrun: &mut u32) -> i64 {
    syscall4(
        abi::SYS_AUDIO_READ,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        overrun as *mut u32 as u64,
        0,
    )
}

pub fn audio_close() -> i64 {
    syscall4(abi::SYS_AUDIO_CLOSE, 0, 0, 0, 0)
}

pub fn fb_info(out: &mut abi::FbInfo) -> i64 {
    syscall4(
        abi::SYS_FB_INFO,
        out as *mut abi::FbInfo as u64,
        0,
        0,
        0,
    )
}

pub fn fb_set_mode(mode: u64) -> Result<(), i64> {
    let r = syscall1(abi::SYS_FB_SET_MODE, mode);
    if r < 0 { Err(r) } else { Ok(()) }
}

/// Vigilante del dueño del modo gráfico: si pasan `plazo_ms` sin otra
/// llamada, el kernel mata su grupo y devuelve la consola (0 lo apaga).
pub fn fb_keepalive(plazo_ms: u64) -> Result<(), i64> {
    let r = syscall1(abi::SYS_FB_KEEPALIVE, plazo_ms);
    if r < 0 { Err(r) } else { Ok(()) }
}

pub fn fb_present(ptr: u64, len: u64) -> Result<(), i64> {
    let r = syscall4(abi::SYS_FB_PRESENT, ptr, len, 0, 0);
    if r < 0 { Err(r) } else { Ok(()) }
}

pub fn fb_present_rect(buf: u64, len: u64, x: u32, y: u32, w: u32, h: u32) -> Result<(), i64> {
    let xy = (x as u64) | ((y as u64) << 16);
    let wh = (w as u64) | ((h as u64) << 16);
    let r = syscall4(abi::SYS_FB_PRESENT_RECT, buf, len, xy, wh);
    if r < 0 { Err(r) } else { Ok(()) }
}

/// Abre un pseudo-terminal. Devuelve `(fd_maestro, ranura_pty)`.
pub fn pty_open() -> Result<(u64, u8), i64> {
    let r = syscall1(abi::SYS_PTY_OPEN, 0);
    if r < 0 {
        return Err(r);
    }
    let fd = (r >> 32) as u64;
    let slot = (r & 0xff) as u8;
    Ok((fd, slot))
}

/// Ajusta el tamaño de un PTY a través de su descriptor maestro.
pub fn pty_resize(fd: u64, cols: u32, rows: u32) -> i64 {
    syscall4(abi::SYS_PTY_RESIZE, fd, cols as u64, rows as u64, 0)
}

/// Tamaño de la terminal actual, como `(columnas, filas)`.
pub fn tty_size() -> (u32, u32) {
    let value = syscall1(abi::SYS_TTY_SIZE, 0);
    if value < 0 {
        return (0, 0);
    }
    let packed = value as u64;
    (packed as u32, (packed >> 32) as u32)
}

pub fn shm_create(len: u64) -> Result<u64, i64> {
    let r = syscall1(abi::SYS_SHM_CREATE, len);
    if r < 0 { Err(r) } else { Ok(r as u64) }
}

pub fn shm_map(id: u64) -> Result<u64, i64> {
    let r = syscall1(abi::SYS_SHM_MAP, id);
    if r < 0 { Err(r) } else { Ok(r as u64) }
}

pub fn shm_grant(id: u64, pid: u64) -> Result<(), i64> {
    let r = syscall4(abi::SYS_SHM_GRANT, id, pid, 0, 0);
    if r < 0 { Err(r) } else { Ok(()) }
}

pub fn tcp_peer_pid(fd: u64) -> Result<u64, i64> {
    let r = syscall1(abi::SYS_TCP_PEER_PID, fd);
    if r < 0 { Err(r) } else { Ok(r as u64) }
}

pub fn shm_free(id: u64) -> Result<(), i64> {
    let r = syscall1(abi::SYS_SHM_FREE, id);
    if r < 0 { Err(r) } else { Ok(()) }
}

/// Stdio atado a `Console::Pty(slot)` para `spawn_io_full`.
pub fn fd_pty_stdio(slot: u8) -> u64 {
    abi::FD_PTY_TTY_BASE - slot as u64
}

pub fn input_poll(out: &mut [abi::InputEvent]) -> i64 {
    syscall4(
        abi::SYS_INPUT_POLL,
        out.as_mut_ptr() as u64,
        out.len() as u64,
        0,
        0,
    )
}

pub fn rename(old: &str, new: &str) -> i64 {
    syscall4(
        abi::SYS_RENAME,
        old.as_ptr() as u64,
        old.len() as u64,
        new.as_ptr() as u64,
        new.len() as u64,
    )
}

pub fn truncate(path: &str, size: u64) -> i64 {
    syscall4(
        abi::SYS_TRUNCATE,
        path.as_ptr() as u64,
        path.len() as u64,
        size,
        0,
    )
}

/// Pausa o reanuda el escritor de `/var/log`. Mientras está en pausa el ring
/// sigue capturando en RAM; al reanudar se vuelca. Lo usa `soso-install` para
/// que el sosofs de origen no cambie mientras se copia.
/// Confirma la pareja kernel+rootfs de una actualización aplicada.
pub fn txn_confirm() -> i64 {
    syscall4(abi::SYS_TXN_CONFIRM, 0, 0, 0, 0)
}

/// Publishes a staged native A2 Armado decision. Available only in disposable
/// OTA guest builds; production V12 remains read-only.
pub fn txn_arm_a2() -> i64 {
    syscall4(abi::SYS_TXN_ARM_A2,0,0,0,0)
}

/// Ver `SYS_TXN_ADMIT`. Con un manifiesto vacío sólo pregunta.
pub fn txn_admit(manifest: &[u8], release: &[u8; 32], out: &mut abi::TxnAdmission) -> i64 {
    syscall4(
        abi::SYS_TXN_ADMIT,
        manifest.as_ptr() as u64,
        manifest.len() as u64,
        release.as_ptr() as u64,
        out as *mut abi::TxnAdmission as u64,
    )
}

/// Exclusión de escritores de la actualización: `op` es una de las
/// `abi::TXN_LOCK_*`. `reserva` sólo lo mira `TOMAR`, en bloques de sosofs.
pub fn txn_lock(op: u64, reserva: u64) -> i64 {
    syscall4(abi::SYS_TXN_LOCK, op, reserva, 0, 0)
}

/// Espacio libre del sistema de ficheros raíz.
pub fn fsinfo(out: &mut abi::FsInfo) -> i64 {
    syscall4(abi::SYS_FSINFO, out as *mut abi::FsInfo as u64, 0, 0, 0)
}

pub fn log_quiesce(pausar: bool) -> i64 {
    syscall4(
        abi::SYS_FATLOG_FLUSH,
        if pausar { abi::LOG_QUIESCE } else { abi::LOG_REANUDAR },
        0,
        0,
        0,
    )
}

pub fn clock_gettime(clock_id: u64, out: &mut abi::Timespec) -> i64 {
    syscall4(
        abi::SYS_CLOCK_GETTIME,
        clock_id,
        out as *mut abi::Timespec as u64,
        0,
        0,
    )
}

pub fn dup2(oldfd: u64, newfd: u64) -> i64 {
    syscall4(abi::SYS_DUP2, oldfd, newfd, 0, 0)
}

/// Copia `fd` en el descriptor libre más bajo (lo que `dup` de POSIX).
///
/// Lo usa quien tiene que cambiar temporalmente un descriptor estándar —sosh
/// redirigiendo un builtin— y necesita devolverlo a su sitio después.
pub fn dup(fd: u64) -> i64 {
    syscall1(abi::SYS_DUP, fd)
}

pub fn fstat(fd: u64, out: &mut abi::Stat) -> i64 {
    syscall4(abi::SYS_FSTAT, fd, out as *mut abi::Stat as u64, 0, 0)
}

pub fn utime(path: &str, mtime: u64) -> i64 {
    syscall4(
        abi::SYS_UTIME,
        path.as_ptr() as u64,
        path.len() as u64,
        mtime,
        0,
    )
}

pub fn fsync(fd: u64) -> i64 {
    syscall1(abi::SYS_FSYNC, fd)
}

pub fn sched_yield() -> i64 {
    syscall1(abi::SYS_SCHED_YIELD, 0)
}

pub fn pwrite(fd: u64, buf: &[u8], offset: u64) -> i64 {
    syscall4(
        abi::SYS_PWRITE,
        fd,
        buf.as_ptr() as u64,
        buf.len() as u64,
        offset,
    )
}

pub fn getrandom(buf: &mut [u8]) -> i64 {
    syscall4(
        abi::SYS_GETRANDOM,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
    )
}

pub fn set_tls(base: u64) -> i64 {
    syscall1(abi::SYS_SET_TLS, base)
}

/// Cerrojo consultivo sobre un fichero abierto (N-004).
///
/// `op` es `LOCK_SH` o `LOCK_EX`; con `LOCK_NB` no espera y devuelve `EAGAIN`
/// si está cogido (sin ella, los kernels anteriores a 2026-12-03 contestan
/// `ENOSYS`). `LOCK_UN` suelta. El dueño es el proceso, no el hilo; se suelta
/// también al cerrar su último descriptor sobre el fichero y al morir.
///
/// Consultivo: no impide leer ni escribir a quien no lo pide. Coordina a los
/// que colaboran, que es lo que necesita una base de datos.
pub fn flock(fd: u64, op: u64) -> i64 {
    syscall4(abi::SYS_FLOCK, fd, op, 0, 0)
}

pub fn mprotect(addr: u64, len: u64, prot: u64) -> i64 {
    syscall4(abi::SYS_MPROTECT, addr, len, prot, 0)
}

pub fn mremap(addr: u64, old_len: u64, new_len: u64, flags: u64) -> i64 {
    syscall4(abi::SYS_MREMAP, addr, old_len, new_len, flags)
}

pub fn getenv(key: &str, buf: &mut [u8]) -> i64 {
    syscall4(
        abi::SYS_GETENV,
        key.as_ptr() as u64,
        key.len() as u64,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    )
}

/// `SYS_ESPERAR`: duerme hasta que alguna entrada de `lista` esté lista o
/// venza el plazo (`u64::MAX` = sin plazo). Cada entrada es un fd (con
/// [`abi::ESPERAR_ESCRITURA`] para esperar a poder escribir) o
/// [`abi::ESPERAR_ENTRADA`]. Al volver, las listas llevan
/// [`abi::ESPERAR_LISTO`]; devuelve cuántas (`0` = venció el plazo).
pub fn esperar(lista: &mut [u32], plazo_ms: u64) -> Result<u64, i64> {
    let r = syscall4(abi::SYS_ESPERAR, lista.as_mut_ptr() as u64, lista.len() as u64, plazo_ms, 0);
    if r < 0 { Err(r) } else { Ok(r as u64) }
}

/// `write` con plazo en ms (`SYS_WRITE_TIMEOUT`): `EAGAIN` si en ese tiempo no
/// cabe nada en el socket; con `0` no duerme.
pub fn write_timeout(fd: u64, buf: &[u8], plazo_ms: u64) -> i64 {
    syscall4(abi::SYS_WRITE_TIMEOUT, fd, buf.as_ptr() as u64, buf.len() as u64, plazo_ms)
}

/// Direcciones `[local, remota]` de un socket TCP (`SYS_TCP_ADDRS`).
pub fn tcp_addrs(fd: u64) -> Result<[abi::SockAddr; 2], i64> {
    let mut out = [abi::SockAddr { addr: [0; 4], port: 0, _pad: 0 }; 2];
    let r = syscall4(abi::SYS_TCP_ADDRS, fd, out.as_mut_ptr() as u64, 0, 0);
    if r < 0 { Err(r) } else { Ok(out) }
}

/// Open a local native DSO by basename under /lib. Negative errno on failure.
pub fn dlopen(name: &str) -> i64 {
    syscall4(abi::SYS_DLOPEN,name.as_ptr() as u64,name.len() as u64,0,0)
}

/// Resolve a symbol in a live handle. The caller must check the return value
/// and use the correct function/data type before dereferencing or calling it.
pub fn dlsym(handle: u64, name: &str) -> i64 {
    syscall4(abi::SYS_DLSYM,handle,name.as_ptr() as u64,name.len() as u64,0)
}

/// Drop one reference. The current native implementation retains mappings
/// until process exit (NODELETE); a closed handle is nevertheless invalid.
pub fn dlclose(handle: u64) -> i64 {
    syscall1(abi::SYS_DLCLOSE,handle)
}

pub fn symlink(target:&str,path:&str)->i64{
    syscall4(abi::SYS_SYMLINK,target.as_ptr() as u64,target.len() as u64,path.as_ptr() as u64,path.len() as u64)
}
pub fn readlink(path:&str,out:&mut [u8])->i64{
    syscall4(abi::SYS_READLINK,path.as_ptr() as u64,path.len() as u64,out.as_mut_ptr() as u64,out.len() as u64)
}
pub fn lstat(path:&str,out:&mut abi::Stat)->i64{
    syscall4(abi::SYS_LSTAT,path.as_ptr() as u64,path.len() as u64,out as *mut abi::Stat as u64,0)
}

/// SosoFS v12 permission bits. `-ENOSYS` on a v11 root, which has none.
pub fn chmod(path: &str, mode: u16) -> i64 {
    syscall4(abi::SYS_CHMOD, path.as_ptr() as u64, path.len() as u64, mode as u64, 0)
}

/// Native SosoFS v12 lstat with ownership, mode and link count; no legacy fallback.
pub fn stat_v12(path:&str,out:&mut abi::StatV12)->i64{
    syscall4(abi::SYS_STAT_V12,path.as_ptr() as u64,path.len() as u64,out as *mut abi::StatV12 as u64,0)
}

/// Read the kernel image measured by the bootloader (disposable A2 guest only).
pub fn ota_kernel_identity(out:&mut abi::OtaKernelIdentity)->i64{
    syscall4(abi::SYS_OTA_KERNEL_IDENTITY,out as *mut abi::OtaKernelIdentity as u64,0,0,0)
}

pub fn link(old:&str,new:&str)->i64{
    syscall4(abi::SYS_LINK,old.as_ptr() as u64,old.len() as u64,new.as_ptr() as u64,new.len() as u64)
}
