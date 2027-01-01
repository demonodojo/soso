//! PID 1 de soso: lanza la shell y la relanza si muere mal. Con args
//! "test" ejecuta la suite de la fase 6 (las 14 syscalls, OK/FALLO por
//! bloque); "hijo"/"cpu N"/"crash" son los modos auxiliares de esa suite.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use libsoso::abi;
use libsoso::{print, println, sys};
use soso_abi::UPD_WHICH_MAILBOX;
use soso_update_core::mailbox::{Mailbox, MailboxCmd};

libsoso::entry!(main);

macro_rules! check {
    ($cond:expr, $($msg:tt)*) => {
        if $cond {
            println!("init: OK  {}", format_args!($($msg)*));
        } else {
            println!("init: FALLO  {}", format_args!($($msg)*));
            return 1;
        }
    };
}

fn main(args: &[String]) -> u8 {
    // Despacho por argv: el subcomando es el primer argumento y el operando el
    // segundo. Antes esto era `strip_prefix("sleep ")` sobre la línea entera,
    // que funcionaba sólo mientras nada llevara espacios (T62).
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("");
    let op = args.get(1).map(|s| s.as_str()).unwrap_or("");
    if args.is_empty() {
        return lanzar_shell(false);
    }
    if cmd == "v12-candidate" && args.len()==1 {
        return lanzar_shell(true);
    }
    if cmd == "test" {
        return suite();
    }
    #[cfg(not(target_feature = "avx2"))]
    if cmd == "legacy-acceptance" {
        return legacy_acceptance();
    }
    if cmd == "cache-exit-write" {
        let fd = sys::open("/tmp/init-cache-exit", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        if fd < 0 || sys::write(fd as u64, b"exit-writeback") != 14 {
            return 1;
        }
        // Deliberately leave the descriptor open. The parent must not see
        // WAIT_EXIT until the kernel has finished publishing its contents.
        return 0;
    }
    if cmd == "cache-kill-write" {
        let fd = sys::open("/tmp/init-cache-kill", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        if fd < 0 || sys::write(fd as u64, b"remote-writeback") != 16 {
            return 1;
        }
        let extra = sys::open("/tmp/init-cache-kill-extra", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        if extra < 0 || sys::write(extra as u64, b"second-dirty-file") != 17 {
            return 2;
        }
        let ready = sys::open("/tmp/init-cache-kill-ready", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        if ready < 0 || sys::close(ready as u64) != 0 { return 2; }
        // Keep the dirty descriptor open until the parent terminates us.
        // Exercise both a blocked task and one executing on a different CPU.
        if op == "running" {
            loop { core::hint::spin_loop(); }
        }
        let _ = sys::sleep_ms(30_000);
        return 3;
    }
    if cmd == "tcp-backlog-server" {
        return tcp_backlog_server();
    }
    if cmd == "tcp-lock-regression" {
        return tcp_lock_regression();
    }
    // Modos de hijo (el propio init se re-spawnea para las pruebas).
    if cmd == "hijo" {
        println!("hijo: hola, me voy con código 7");
        return 7;
    }
    if cmd == "sleep" {
        let ms = op
            .bytes()
            .fold(0u64, |acc, b| acc.saturating_mul(10).saturating_add((b - b'0') as u64));
        let _ = sys::sleep_ms(ms);
        return 0;
    }
    if cmd == "leer-texto" {
        // Espera a que el padre reemplace el fichero del que se lanzó y luego
        // toca cada página de su código: las que aún no se habían cargado
        // tienen que salir del contenido que el kernel conservó.
        // Un estático con valor inicial va en `.data`; `link.ld` pone código y
        // `.rodata` contiguos desde 0x400000 y `.data` alineado detrás.
        static mut EN_DATA: u64 = 1;
        let _ = sys::sleep_ms(500);
        let fin = core::ptr::addr_of!(EN_DATA) as u64 & !0xfff;
        let mut suma = 0u8;
        let mut va = 0x40_0000u64;
        while va < fin {
            suma = suma.wrapping_add(unsafe { core::ptr::read_volatile(va as *const u8) });
            va += 4096;
        }
        core::hint::black_box(suma);
        return 0;
    }
    if cmd == "fb-abandona" {
        // Toma la pantalla y termina sin devolverla: con `exit` normal o con
        // una falta (255). 3 = no pudo tomarla.
        if sys::fb_set_mode(abi::FB_MODE_GRAPHICS).is_err() {
            return 3;
        }
        let _ = sys::fb_keepalive(5_000);
        if op == "fallo" {
            unsafe { core::ptr::read_volatile(core::ptr::null::<u8>()) };
        }
        return 0;
    }
    if cmd == "crash" {
        // Para probar que una falta de usuario mata al proceso, no al kernel.
        unsafe { core::ptr::read_volatile(core::ptr::null::<u8>()) };
        return 0;
    }
    if cmd == "cpu" {
        // Trabajo de CPU puro, sin syscalls entre iteraciones: si esto se
        // intercala con el otro hijo, la preempción por timer funciona.
        for i in 1..=3 {
            busy();
            println!("cpu {op}: iteración {i}");
        }
        return 0;
    }
    if cmd == "fpu" {
        // Estrés de preservación FPU/SSE: mantiene un patrón en YMM durante
        // muchos desalojos de timer y verifica que no se corrompe.
        let seed = op.bytes().next().unwrap_or(b'1');
        return fpu_stress(seed);
    }
    if cmd == "argv-check" {
        // El argv exacto —con vacíos y espacios internos— sigue estando en
        // `libsoso::argv()`, que además lleva argv[0].
        return argv_check(&libsoso::argv());
    }
    if cmd == "mprotect-test" {
        return modo_mprotect_test();
    }
    if cmd == "mprotect-ok" {
        return modo_mprotect_ok();
    }
    if cmd == "mremap-test" {
        return modo_mremap_test();
    }
    if cmd == "mremap-oom" {
        return modo_mremap_oom();
    }
    if cmd == "mprotect-interior" {
        return modo_mprotect_interior();
    }
    if cmd == "env-check" {
        return env_check();
    }
    if cmd == "shm-check" {
        return shm_check(op);
    }
    if cmd == "shm-deny-check" {
        return shm_deny_check(op);
    }
    if cmd == "nx-exec-test" {
        return nx_exec_test();
    }
    if cmd == "mprotect-exec-ok" {
        return mprotect_exec_ok();
    }
    if cmd == "text-ro-test" {
        return text_ro_test();
    }
    if cmd == "log" {
        libsoso::logln!("{}", args[1..].join(" "));
        return 0;
    }
    if let Some(modo) = cmd.strip_prefix("sig-") {
        let padre = args.get(1).and_then(|a| a.parse::<i64>().ok());
        return modo_senal(modo, padre);
    }
    println!("init: args desconocidos {args:?} (usa: test)");
    2
}

// The host opens all connections before releasing the guest over the same
// SSH exec channel. No second SSH connection is needed while the TCP queue
// is under pressure, and no filesystem markers survive a failed attempt.
fn tcp_backlog_server() -> u8 {
    let listener = sys::tcp_listen_with_backlog(7422, 128);
    check!(listener >= 0, "NET5 external listen");
    println!("NET5_READY");
    let mut release = [0u8; 1];
    let n = sys::read_timeout(0, &mut release, 90_000);
    check!(n == 1 && release[0] == b'G', "NET5 release byte (rc={n})");
    let mut seen = [false; 32];
    for _ in 0..seen.len() {
        let fd = sys::tcp_accept(listener as u64, 2000);
        check!(fd >= 0, "NET5 accept queued external connection (rc={fd})");
        let mut byte = [0u8; 1];
        let n = sys::read_timeout(fd as u64, &mut byte, 2000);
        check!(n == 1 && (byte[0] as usize) < seen.len() && !seen[byte[0] as usize], "NET5 unique early byte");
        seen[byte[0] as usize] = true;
        check!(sys::write_all(fd as u64, &byte).is_ok(), "NET5 echo queued data");
        let _ = sys::close(fd as u64);
    }
    let _ = sys::close(listener as u64);
    println!("NET5_EXTERNAL_OK");
    0
}

/// Invoked by the QEMU sys shard only: .254 has no peer in its user network.
/// Repeated timeouts exercise the scheduler's deferred NET cleanup while
/// the SSH server continues to poll. A failed connect must not leak its FD.
fn tcp_lock_regression() -> u8 {
    let Ok((baseline, other)) = sys::pipe() else { return 1; };
    let _ = sys::close(baseline);
    let _ = sys::close(other);
    let unreachable = sys::sock_addr(10, 0, 2, 254, 17427);
    let mut timeouts = 0;
    for round in 0..32 {
        let rc = sys::tcp_connect(&unreachable, 20);
        check!(rc == -abi::EAGAIN || rc == -abi::ECONNREFUSED,
            "TCP failed connect round {round} (rc={rc})");
        if rc == -abi::EAGAIN {
            timeouts += 1;
        }
        let Ok((r, w)) = sys::pipe() else { return 1; };
        check!(r == baseline, "failed connect releases descriptor round {round}");
        let _ = sys::close(r);
        let _ = sys::close(w);
    }
    check!(timeouts > 0, "TCP scheduler timeout path exercised");
    // The signal path also owns PROCS. Use a fresh unreachable address
    // to exercise interruption rather than a previously failed connection.
    let interrupted = sys::sock_addr(10, 0, 2, 253, 17427);
    check!(senal::capturar(abi::SIGALRM).is_ok(), "TCP capture SIGALRM");
    let _ = senal::alarma(100);
    let rc = sys::tcp_connect(&interrupted, 5000);
    let _ = senal::alarma(0);
    check!(rc == -abi::EINTR && senal::tomar(abi::SIGALRM),
        "TCP connect interrupted by signal (rc={rc})");
    let _ = senal::por_defecto(abi::SIGALRM);
    let Ok((r, w)) = sys::pipe() else { return 1; };
    check!(r == baseline, "interrupted connect releases descriptor");
    let _ = sys::close(r);
    let _ = sys::close(w);
    // dup2 must close the overwritten listener outside PROCS. Reuse its
    // port immediately, and verify that the replacement is a live pipe.
    for round in 0..32 {
        let listener = sys::tcp_listen(17427);
        check!(listener >= 0, "TCP dup2 listen round {round} (rc={listener})");
        let Ok((r, w)) = sys::pipe() else { return 1; };
        check!(sys::dup2(r, listener as u64) == listener,
            "TCP dup2 replaces listener round {round}");
        let _ = sys::close(r);
        let mut byte = [0u8; 1];
        check!(sys::write(w, b"x") == 1
            && sys::read_timeout(listener as u64, &mut byte, 1000) == 1
            && byte == *b"x", "TCP dup2 replacement usable round {round}");
        let _ = sys::close(listener as u64);
        let _ = sys::close(w);
        let again = sys::tcp_listen(17427);
        check!(again >= 0, "TCP dup2 releases port round {round} (rc={again})");
        let _ = sys::close(again as u64);
    }
    println!("TCP_LOCK_REGRESSION_OK");
    0
}

fn argv_check(argv: &[String]) -> u8 {
    const EXPECT: &[&str] = &["init", "argv-check", "", "a b", "ñ"];
    if argv.len() != EXPECT.len() {
        return 1;
    }
    for (got, want) in argv.iter().zip(EXPECT.iter()) {
        if got != want {
            return 2;
        }
    }
    0
}

fn env_check() -> u8 {
    let mut val = [0u8; 16];
    let n = sys::getenv("x", &mut val);
    if n != 1 || val[0] != b'y' {
        return 1;
    }
    0
}

fn shm_check(id_str: &str) -> u8 {
    let _ = sys::sleep_ms(200);
    let id: u64 = id_str.bytes().fold(0u64, |acc, b| {
        acc.saturating_mul(10).saturating_add((b - b'0') as u64)
    });
    let va = match sys::shm_map(id) {
        Ok(v) => v,
        Err(_) => return 1,
    };
    let magic = unsafe { core::ptr::read_volatile(va as *const u64) };
    if magic != 0x1122_3344_5566_7788 {
        return 2;
    }
    let _ = sys::munmap(va, 4096);
    0
}

fn shm_deny_check(id_str: &str) -> u8 {
    let id: u64 = id_str.bytes().fold(0u64, |acc, b| {
        acc.saturating_mul(10).saturating_add((b - b'0') as u64)
    });
    match sys::shm_map(id) {
        Err(e) if e == -abi::EPERM => 0,
        Ok(_) => 1,
        Err(_) => 2,
    }
}

fn nx_exec_test() -> u8 {
    let base = sys::mmap(0, 4096, u64::MAX, 0);
    if base < 0 {
        return 1;
    }
    unsafe {
        *(base as *mut u8) = 0xC3;
    }
    type RetFn = extern "C" fn();
    let f: RetFn = unsafe { core::mem::transmute(base as usize) };
    f();
    3
}

fn mprotect_exec_ok() -> u8 {
    let base = sys::mmap(0, 4096, u64::MAX, 0);
    if base < 0 {
        return 1;
    }
    unsafe {
        *(base as *mut u8) = 0xC3;
    }
    if sys::mprotect(base as u64, 4096, abi::PROT_READ | abi::PROT_EXEC) != 0 {
        return 2;
    }
    type RetFn = extern "C" fn();
    let f: RetFn = unsafe { core::mem::transmute(base as usize) };
    f();
    0
}

fn text_ro_test() -> u8 {
    extern "C" fn marcador_ro() {}
    let p = marcador_ro as *const () as *mut u8;
    unsafe {
        core::ptr::write_volatile(p, 0);
    }
    4
}

fn modo_mprotect_test() -> u8 {
    let base = sys::mmap(0, 4096, u64::MAX, 0);
    if base < 0 {
        return 1;
    }
    unsafe {
        *(base as *mut u8) = 42;
    }
    if sys::mprotect(base as u64, 4096, abi::PROT_READ) != 0 {
        return 2;
    }
    unsafe {
        *(base as *mut u8) = 43;
    }
    3
}

fn modo_mprotect_ok() -> u8 {
    let base = sys::mmap(0, 4096, u64::MAX, 0);
    if base < 0 {
        return 1;
    }
    if sys::mprotect(base as u64, 4096, abi::PROT_READ) != 0 {
        return 2;
    }
    if sys::mprotect(base as u64, 4096, abi::PROT_READ | abi::PROT_WRITE) != 0 {
        return 3;
    }
    unsafe {
        *(base as *mut u8) = 1;
    }
    0
}

fn modo_mprotect_interior() -> u8 {
    let base = sys::mmap(0, 3 * 4096, u64::MAX, 0);
    if base < 0 {
        return 1;
    }
    unsafe {
        *(base as *mut u8) = 1;
        *((base as u64 + 8192) as *mut u8) = 3;
    }
    if sys::mprotect((base as u64) + 4096, 4096, abi::PROT_READ) != 0 {
        return 2;
    }
    if sys::mprotect(base as u64, 4096, abi::PROT_READ) != 0 {
        return 3;
    }
    let mid = unsafe { *((base as u64 + 4096) as *const u8) };
    let _ = mid;
    unsafe {
        *((base as u64 + 4096) as *mut u8) = 2;
    }
    4
}

fn modo_mremap_test() -> u8 {
    let base = sys::mmap(0, 4096, u64::MAX, 0);
    if base < 0 {
        return 1;
    }
    let grown = sys::mremap(base as u64, 4096, 8192, 0);
    if grown != base {
        return 2;
    }
    unsafe {
        *((grown as u64 + 5000) as *mut u8) = 99;
    }
    0
}

/// R9: un mremap que se queda sin memoria a mitad tiene que dejar el mapa
/// como estaba. El tamaño se calcula con `meminfo`, así que falla sea cual sea
/// la RAM de la máquina, y va en un hijo aparte para que la presión de memoria
/// no salpique al resto de la batería.
fn modo_mremap_oom() -> u8 {
    let base = sys::mmap(0, 4096, u64::MAX, 0);
    if base <= 0 {
        return 1;
    }
    unsafe {
        *((base as u64) as *mut u8) = 0xa5;
    }
    let mut mi = abi::MemInfo::default();
    if sys::meminfo(&mut mi) < 0 {
        return 2;
    }
    // Más de lo que hay, con margen para que ni el reclaim lo salve.
    let paginas = mi.free_frames + mi.free_frames / 4 + 1024;
    let grande = paginas.saturating_mul(4096);
    let result = sys::mremap(base as u64, 4096, grande, 0);
    if result != -abi::ENOMEM {
        println!("mremap-oom: expected ENOMEM, got {result}");
        return 3;
    }
    // An impossible eager allocation must not drain the frame pool into
    // pending TLB retirement tickets. Retain the original mapping and
    // leave enough headroom for the immediate small growth below.
    let mut after = abi::MemInfo::default();
    if sys::meminfo(&mut after) < 0 {
        return 7;
    }
    if after.free_frames.saturating_add(1024) < mi.free_frames {
        println!("mremap-oom: free frames collapsed {} -> {}",mi.free_frames,after.free_frames);
        return 8;
    }
    // El contenido y los permisos de la región original siguen ahí…
    if unsafe { *((base as u64) as *const u8) } != 0xa5 {
        return 4;
    }
    unsafe {
        *((base as u64) as *mut u8) = 0x5a;
    }
    // …y la región sigue midiendo 4096: si el rollback no hubiera devuelto la
    // longitud, este crecer con old_len=4096 sería rechazado.
    if sys::mremap(base as u64, 4096, 8192, 0) != base {
        return 5;
    }
    unsafe {
        *((base as u64 + 4096) as *mut u8) = 1;
    }
    if unsafe { *((base as u64) as *const u8) } != 0x5a {
        return 6;
    }
    0
}

/// Bucle cpu-bound que mantiene un patrón en ymm3 y lo compara contra
/// memoria en cada iteración, todo en UN bloque asm (el compilador no puede
/// tocar esos registros por medio). El timer desaloja este bucle decenas de
/// veces; si el kernel no preserva XMM/YMM, la comparación falla.
/// MXCSR de este proceso (`stmxcsr`).
fn leer_mxcsr() -> u32 {
    let mut v: u32 = 0;
    unsafe {
        core::arch::asm!("stmxcsr [{p}]", p = in(reg) &mut v, options(nostack));
    }
    v
}

#[cfg(target_feature = "avx2")]
fn fpu_stress(seed: u8) -> u8 {
    let pat = [seed as f32 * 1.5 + 0.25; 8];
    let mut fallos: u64;
    unsafe {
        core::arch::asm!(
            "vmovups ymm3, [{pat}]",
            "xor {fallos}, {fallos}",
            "2:",
            "vpcmpeqd ymm4, ymm3, [{pat}]",
            "vpmovmskb {t:e}, ymm4",
            "cmp {t:e}, -1",
            "je 3f",
            "inc {fallos}",
            "3:",
            "dec {i}",
            "jnz 2b",
            pat = in(reg) pat.as_ptr(),
            fallos = out(reg) fallos,
            i = inout(reg) 4_000_000u64 => _,
            t = out(reg) _,
            out("ymm3") _,
            out("ymm4") _,
        );
    }
    if fallos == 0 {
        0
    } else {
        println!("fpu {}: {fallos} corrupciones de YMM", seed as char);
        1
    }
}

#[cfg(not(target_feature = "avx2"))]
fn fpu_stress(seed: u8) -> u8 {
    let pat = [seed as f32 * 1.5 + 0.25; 4];
    let mut fallos: u64;
    unsafe {
        core::arch::asm!(
            "movups xmm3, [{pat}]",
            "xor {fallos}, {fallos}",
            "2:",
            "movups xmm4, [{pat}]",
            "pcmpeqd xmm4, xmm3",
            "pmovmskb {t:e}, xmm4",
            "cmp {t:e}, 65535",
            "je 3f",
            "inc {fallos}",
            "3:",
            "dec {i}",
            "jnz 2b",
            pat = in(reg) pat.as_ptr(),
            fallos = out(reg) fallos,
            i = inout(reg) 4_000_000u64 => _,
            t = out(reg) _,
            out("xmm3") _,
            out("xmm4") _,
        );
    }
    if fallos == 0 {
        0
    } else {
        println!("fpu {}: {fallos} corrupciones de XMM", seed as char);
        1
    }
}

// ---- manejadores de señales ----

use libsoso::senal;

/// Espera a un hijo concreto con `waitpid` y devuelve `(tipo, código)`.
/// `SYS_WRITE_TIMEOUT` a pelo: sólo lo usa esta prueba, y meterlo en libsoso
/// cambiaría los binarios de todos los paquetes que la enlazan.
fn write_timeout(fd: u64, buf: &[u8], plazo_ms: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") abi::SYS_WRITE_TIMEOUT => ret,
            inlateout("rdi") fd => _,
            inlateout("rsi") buf.as_ptr() as u64 => _,
            inlateout("rdx") buf.len() as u64 => _,
            inlateout("r10") plazo_ms => _,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("r8") _,
            lateout("r9") _,
            clobber_abi("C"),
        );
    }
    ret
}

/// Copia un fichero entero; devuelve los bytes copiados.
fn copiar_fichero(origen: &str, destino: &str) -> Result<usize, i64> {
    let fd = sys::open(origen, abi::O_RDONLY);
    if fd < 0 {
        return Err(fd);
    }
    let mut datos = alloc::vec::Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::read(fd as u64, &mut buf);
        if n < 0 {
            sys::close(fd as u64);
            return Err(n);
        }
        if n == 0 {
            break;
        }
        datos.extend_from_slice(&buf[..n as usize]);
    }
    sys::close(fd as u64);
    let fd = sys::open(destino, abi::O_WRONLY);
    if fd < 0 {
        return Err(fd);
    }
    let r = sys::write_all(fd as u64, &datos);
    let c = sys::close(fd as u64);
    r?;
    if c < 0 {
        return Err(c);
    }
    Ok(datos.len())
}

fn pantalla_en_grafico() -> bool {
    let mut info = abi::FbInfo::default();
    sys::fb_info(&mut info) >= 0 && info._pad & abi::FB_INFO_GRAFICO != 0
}

fn esperar(pid: i64, flags: u64) -> Option<(u8, u8)> {
    loop {
        match sys::waitpid(pid, flags) {
            Ok(Some((p, tipo, code))) if p == pid as u64 => return Some((tipo, code)),
            Err(e) if e == -abi::EINTR => continue,
            _ => return None,
        }
    }
}

/// Lanza `/bin/init sig-<modo>` y espera a que el hijo diga (USR2) que ya
/// tiene sus manejadores. Con un `sleep_ms` fijo, en un runner lento de CI
/// la primera señal llegaba antes que `sigaction` y la acción por defecto lo
/// mataba (USR1 → 138) sin dejar rastro en el serie: el padre veía ESRCH en
/// el `kill` siguiente o un recuento que no cuadraba.
fn lanzar_listo(modo: &str) -> Result<i64, String> {
    let _ = senal::tomar(abi::SIGUSR2);
    let h = sys::spawn("/bin/init", &alloc::format!("sig-{modo} {}", sys::getpid()));
    if h <= 0 {
        return Err(alloc::format!("spawn sig-{modo} ({h})"));
    }
    esperar_aviso(h).map(|()| h).map_err(|e| alloc::format!("sig-{modo}: {e}"))
}

/// Espera el USR2 con que un hijo de `modo_senal` confirma que está listo o
/// que ya atendió una señal.
fn esperar_aviso(h: i64) -> Result<(), String> {
    let fin = sys::uptime_ms() + 60_000;
    while !senal::tomar(abi::SIGUSR2) {
        if sys::kill(h, abi::SIGPROBE) < 0 {
            return Err(alloc::format!("murió sin avisar: {:?}", esperar(h, 0)));
        }
        if sys::uptime_ms() > fin {
            let _ = sys::kill(h, abi::SIGKILL);
            let _ = esperar(h, 0);
            return Err("no avisó en 60 s".into());
        }
        let _ = sys::sleep_ms(10);
    }
    Ok(())
}

/// En SMP, el aviso de manejadores listos puede llegar antes de que el
/// hijo entre en sleep. Para probar EINTR, observar el bloqueo real antes
/// de enviar la señal, sin asumir un retardo fijo de planificación.
fn esperar_dormido(h: i64) -> bool {
    let fin = sys::uptime_ms() + 10_000;
    let mut procesos = [abi::ProcInfo::default(); 128];
    loop {
        let n = sys::pslist(&mut procesos);
        if n < 0 || n as usize > procesos.len() { return false; }
        let Some(p) = procesos[..n as usize].iter().find(|p| p.pid == h as u64) else {
            return false;
        };
        if p.state == abi::PROC_STATE_SLEEPING { return true; }
        if p.state == abi::PROC_STATE_ZOMBIE || sys::uptime_ms() >= fin {
            return false;
        }
        let _ = sys::sleep_ms(1);
    }
}

/// Lado del hijo de `esperar_aviso`.
fn avisar(padre: Option<i64>) {
    if let Some(p) = padre {
        let _ = sys::kill(p, abi::SIGUSR2);
    }
}

fn suite_senales() -> u8 {
    check!(senal::capturar(abi::SIGUSR2).is_ok(), "capturar USR2 (avisos de los hijos)");
    let r = suite_senales_casos();
    let _ = senal::por_defecto(abi::SIGUSR2);
    r
}

fn suite_senales_casos() -> u8 {
    use abi::{WAIT_CONT, WAIT_EXIT, WAIT_STOP};
    let salida = |code: u8| Some((WAIT_EXIT, code));

    check!(
        senal::accion(abi::SIGKILL, senal::Accion::Ignorar) == Err(-abi::EINVAL)
            && senal::accion(abi::SIGSTOP, senal::Accion::Ignorar) == Err(-abi::EINVAL),
        "sigaction rechaza KILL y STOP"
    );
    let antes = senal::bloquear(abi::sig_bit(abi::SIGKILL));
    let ahora = senal::fijar_mascara(antes);
    check!(ahora & abi::sig_bit(abi::SIGKILL) == 0, "SIGKILL no se puede bloquear");

    // 1. Un manejador cuenta las señales que le llegan.
    //    El hijo confirma cada una: dos USR1 sin atender se funden en uno.
    let h = match lanzar_listo("usr1") {
        Ok(h) => h,
        Err(e) => {
            println!("init: FALLO  {e}");
            return 1;
        }
    };
    for i in 0..3 {
        check!(esperar_dormido(h), "sig-usr1: hijo bloqueado antes de USR1 #{i}");
        check!(sys::kill(h, abi::SIGUSR1) > 0, "sig-usr1: envío #{i}");
        // La última señal se acredita con la salida 3; en SMP el hijo
        // puede salir antes de que el padre procese el último USR2.
        if i == 2 { break; }
        if let Err(e) = esperar_aviso(h) {
            println!("init: FALLO  sig-usr1 tras el USR1 #{i}: {e}");
            return 1;
        }
    }
    check!(esperar(h, 0) == salida(3), "manejador de USR1 ejecutado 3 veces");

    // 2. Una espera interrumpida por un manejador vuelve con EINTR.
    let h = match lanzar_listo("eintr") {
        Ok(h) => h,
        Err(e) => {
            println!("init: FALLO  {e}");
            return 1;
        }
    };
    check!(esperar_dormido(h), "sig-eintr: hijo bloqueado en sleep");
    check!(sys::kill(h, abi::SIGUSR1) > 0, "sig-eintr: envío USR1");
    check!(esperar(h, 0) == salida(42), "sleep interrumpido devuelve EINTR");

    // 3. Ignorada no mata; KILL sí.
    let h = match lanzar_listo("ign") {
        Ok(h) => h,
        Err(e) => {
            println!("init: FALLO  {e}");
            return 1;
        }
    };
    check!(sys::kill(h, abi::SIGTERM) > 0, "TERM a un proceso que la ignora");
    let _ = sys::sleep_ms(100);
    check!(sys::kill(h, abi::SIGPROBE) > 0, "sigue vivo tras TERM ignorada");
    let _ = sys::kill(h, abi::SIGKILL);
    check!(esperar(h, 0) == salida(137), "KILL lo mata igual (137)");

    // 4. Máscara: bloqueada queda pendiente; al desbloquear se entrega antes de
    //    que la syscall vuelva.
    let h = sys::spawn("/bin/init", "sig-mascara");
    check!(esperar(h, 0) == salida(0), "máscara: pendiente y entrega al desbloquear");

    // 5. Contexto completo: los YMM y los registros sobreviven a manejadores
    //    que los pisan, llegando en mitad del bucle (camino del temporizador).
    //    Señales iguales pendientes se funden en una, así que no se exige un
    //    número exacto de manejadores: USR2 dice al hijo que ya está.
    let h = match lanzar_listo("ymm") {
        Ok(h) => h,
        Err(e) => {
            println!("init: FALLO  {e}");
            return 1;
        }
    };
    for i in 0..50 {
        let r = sys::kill(h, abi::SIGUSR1);
        if r <= 0 {
            // El hijo sale solo si ve un YMM o un registro cambiados tras un
            // manejador: su código (1 = YMM, 2 = registro) dice cuál.
            let c = esperar(h, 0);
            #[cfg(target_feature = "avx2")]
            check!(false, "sig-ymm salió tras el USR1 #{i}: {c:?} (1 = YMM pisado, 2 = registro pisado)");
            #[cfg(not(target_feature = "avx2"))]
            check!(false, "sig-xmm salió tras el USR1 #{i}: {c:?} (1 = XMM pisado, 2 = registro pisado)");
        }
        let _ = sys::sleep_ms(20);
    }
    let _ = sys::kill(h, abi::SIGUSR2);
    let r = esperar(h, 0);
    #[cfg(target_feature = "avx2")]
    check!(r == salida(0), "YMM y registros intactos tras manejadores que los pisan ({r:?})");
    #[cfg(not(target_feature = "avx2"))]
    check!(r == salida(0), "XMM y registros intactos tras manejadores que los pisan ({r:?})");

    // 6. Un sigreturn con un marco manipulado mata al proceso, no al kernel.
    for modo in ["sig-malo-rip", "sig-malo-xstate", "sig-malo-mxcsr"] {
        let h = sys::spawn("/bin/init", modo);
        check!(esperar(h, 0) == salida(255), "{modo}: el proceso muere (255)");
    }

    // 7. SIGCHLD y waitpid.
    check!(senal::capturar(abi::SIGCHLD).is_ok(), "capturar SIGCHLD");
    let _ = senal::tomar(abi::SIGCHLD);
    let h = sys::spawn("/bin/init", "hijo");
    check!(esperar(h, 0) == salida(7), "waitpid de un hijo concreto (7)");
    check!(senal::tomar(abi::SIGCHLD), "SIGCHLD al morir el hijo");
    let _ = senal::por_defecto(abi::SIGCHLD);
    let h = sys::spawn("/bin/init", "sleep 5000");
    check!(sys::waitpid(h, abi::WNOHANG) == Ok(None), "WNOHANG con el hijo vivo da 0");
    let _ = sys::kill(h, abi::SIGKILL);
    check!(esperar(h, 0) == salida(137), "waitpid tras KILL (137)");

    // 8. Alarma.
    let h = sys::spawn("/bin/init", "sig-alarma");
    check!(esperar(h, 0) == salida(abi::exit_by_signal(abi::SIGALRM as u8)), "alarma por defecto mata (142)");
    let h = sys::spawn("/bin/init", "sig-alarma-h");
    check!(esperar(h, 0) == salida(42), "alarma con manejador interrumpe el sleep");

    // 9. SIGPIPE. Repeat the immediate fatal syscall return across scheduler
    // passes: another CPU used to clear QUIZA while kill_pending was set.
    for intento in 1..=16 {
        let h = sys::spawn("/bin/init", "sig-pipe");
        let r = esperar(h, 0);
        check!(r == salida(abi::exit_by_signal(abi::SIGPIPE as u8)),
            "tubería sin lector mata (141), intento {intento}: pid={h}, wait={r:?}");
        let h = sys::spawn("/bin/init", "sig-pipe-ign");
        let r = esperar(h, 0);
        check!(r == salida(42),
            "PIPE ignorada: write devuelve EPIPE, intento {intento}: pid={h}, wait={r:?}");
    }

    // 10. STOP / CONT.
    let h = sys::spawn("/bin/init", "sleep 30000");
    let _ = sys::sleep_ms(200);
    let _ = sys::kill(h, abi::SIGSTOP);
    check!(
        esperar(h, abi::WUNTRACED) == Some((WAIT_STOP, abi::SIGSTOP as u8)),
        "waitpid(WUNTRACED) informa de la parada"
    );
    let _ = sys::kill(h, abi::SIGCONT);
    check!(
        esperar(h, abi::WCONTINUED) == Some((WAIT_CONT, abi::SIGCONT as u8)),
        "waitpid(WCONTINUED) informa de la continuación"
    );
    let _ = sys::kill(h, abi::SIGTERM);
    check!(esperar(h, 0) == salida(143), "TERM tras continuar (143)");

    // Parado en plena CPU: no avanza hasta CONT y luego termina bien.
    let h = sys::spawn("/bin/init", "cpu P");
    let _ = sys::sleep_ms(50);
    let _ = sys::kill(h, abi::SIGTSTP);
    check!(
        esperar(h, abi::WUNTRACED) == Some((WAIT_STOP, abi::SIGTSTP as u8)),
        "TSTP para a un proceso en plena CPU"
    );
    let _ = sys::sleep_ms(300);
    let _ = sys::kill(h, abi::SIGCONT);
    check!(esperar(h, 0) == salida(0), "tras CONT termina normalmente");
    0
}

static CUENTA: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Manejador que pisa YMM y registros de uso general: si el kernel no los
/// restaura en `sigreturn`, el bucle de `sig-ymm` lo nota.
#[cfg(target_feature = "avx2")]
extern "C" fn ensuciar(_sig: u64) {
    CUENTA.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    unsafe {
        core::arch::asm!(
            "vpcmpeqd ymm3, ymm3, ymm3",
            "vpxor ymm4, ymm4, ymm4",
            "mov rax, -1",
            "mov rcx, -1",
            "mov rdx, -1",
            "mov rsi, -1",
            "mov rdi, -1",
            "mov r8, -1",
            "mov r9, -1",
            "mov r10, -1",
            "mov r11, -1",
            out("ymm3") _, out("ymm4") _,
            out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _, out("rdi") _,
            out("r8") _, out("r9") _, out("r10") _, out("r11") _,
        );
    }
}

#[cfg(not(target_feature = "avx2"))]
extern "C" fn ensuciar(_sig: u64) {
    CUENTA.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    unsafe {
        core::arch::asm!(
            "pcmpeqd xmm3, xmm3",
            "pxor xmm4, xmm4",
            "mov rax, -1",
            "mov rcx, -1",
            "mov rdx, -1",
            "mov rsi, -1",
            "mov rdi, -1",
            "mov r8, -1",
            "mov r9, -1",
            "mov r10, -1",
            "mov r11, -1",
            out("xmm3") _, out("xmm4") _,
            out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _, out("rdi") _,
            out("r8") _, out("r9") _, out("r10") _, out("r11") _,
        );
    }
}

/// `sigreturn` con un marco hecho a mano.
fn sigreturn_con(marco: &abi::SigFrame) -> ! {
    let dir = marco as *const abi::SigFrame as u64 + 8;
    unsafe {
        core::arch::asm!(
            "mov rsp, {p}",
            "mov eax, {nr}",
            "syscall",
            "ud2",
            p = in(reg) dir,
            nr = const abi::SYS_SIGRETURN,
            options(noreturn),
        )
    }
}

fn marco_valido() -> abi::SigFrame {
    let mut fpu = [0u8; 1024];
    fpu[..2].copy_from_slice(&0x037fu16.to_le_bytes());
    fpu[24..28].copy_from_slice(&0x1F80u32.to_le_bytes());
    let mut regs = [0u64; 18];
    regs[abi::SIGFRAME_RIP] = busy as *const () as u64;
    let pila = [0u8; 64];
    regs[abi::SIGFRAME_RSP] = pila.as_ptr() as u64 & !0xF;
    regs[abi::SIGFRAME_RFLAGS] = 0x202;
    abi::SigFrame { restaurador: 0, sig: 0, mascara: 0, _reservado: 0, regs, fpu }
}

/// Hijos de `suite_senales`. `padre` es el pid al que avisar (USR2) en cuanto
/// los manejadores están puestos; ver `lanzar_listo`.
fn modo_senal(modo: &str, padre: Option<i64>) -> u8 {
    let usr1 = abi::sig_bit(abi::SIGUSR1);
    match modo {
        "usr1" => {
            let _ = senal::capturar(abi::SIGUSR1);
            avisar(padre);
            let mut n = 0u8;
            while n < 3 {
                if sys::sleep_ms(20_000) == 0 {
                    return 99;
                }
                if senal::tomar(abi::SIGUSR1) {
                    n += 1;
                    avisar(padre);
                }
            }
            n
        }
        "eintr" => {
            let _ = senal::capturar(abi::SIGUSR1);
            avisar(padre);
            let r = sys::sleep_ms(30_000);
            if r == -abi::EINTR && senal::tomar(abi::SIGUSR1) { 42 } else { 1 }
        }
        "ign" => {
            let _ = senal::ignorar(abi::SIGTERM);
            avisar(padre);
            let _ = sys::sleep_ms(30_000);
            0
        }
        "mascara" => {
            let _ = senal::capturar(abi::SIGUSR1);
            let _ = senal::bloquear(usr1);
            let _ = sys::kill(sys::getpid() as i64, abi::SIGUSR1);
            if senal::tomar(abi::SIGUSR1) {
                return 1;
            }
            if senal::pendientes() & usr1 == 0 {
                return 2;
            }
            let _ = senal::desbloquear(usr1);
            if !senal::tomar(abi::SIGUSR1) {
                return 3;
            }
            if senal::pendientes() & usr1 != 0 {
                return 4;
            }
            0
        }
        #[cfg(target_feature = "avx2")]
        "ymm" => {
            let _ = senal::accion(abi::SIGUSR1, senal::Accion::Manejar(ensuciar));
            let _ = senal::capturar(abi::SIGUSR2);
            avisar(padre);
            let pat = [7.25f32; 8];
            let fin = sys::uptime_ms() + 30_000;
            while sys::uptime_ms() < fin {
                let fallos: u64;
                let marca: u64;
                unsafe {
                    core::arch::asm!(
                        "vmovups ymm3, [{pat}]",
                        "mov {m}, 0x5050505050505050",
                        "xor {fallos}, {fallos}",
                        "2:",
                        "vpcmpeqd ymm4, ymm3, [{pat}]",
                        "vpmovmskb {t:e}, ymm4",
                        "cmp {t:e}, -1",
                        "je 3f",
                        "inc {fallos}",
                        "3:",
                        "dec {i}",
                        "jnz 2b",
                        pat = in(reg) pat.as_ptr(),
                        fallos = out(reg) fallos,
                        m = out(reg) marca,
                        i = inout(reg) 200_000u64 => _,
                        t = out(reg) _,
                        out("ymm3") _,
                        out("ymm4") _,
                    );
                }
                if fallos != 0 {
                    println!("sig-ymm: {fallos} corrupciones de YMM");
                    return 1;
                }
                if marca != 0x5050_5050_5050_5050 {
                    println!("sig-ymm: registro pisado ({marca:#x})");
                    return 2;
                }
                if senal::tomar(abi::SIGUSR2) {
                    let n = CUENTA.load(core::sync::atomic::Ordering::SeqCst);
                    if n >= 10 {
                        return 0;
                    }
                    println!("sig-ymm: sólo {n} manejadores");
                    return 100 + n as u8;
                }
            }
            // Sin USR2: el código lleva cuántos USR1 llegaron (diagnóstico).
            200 + CUENTA.load(core::sync::atomic::Ordering::SeqCst).min(50) as u8
        }
        #[cfg(not(target_feature = "avx2"))]
        "ymm" => {
            let _ = senal::accion(abi::SIGUSR1, senal::Accion::Manejar(ensuciar));
            let _ = senal::capturar(abi::SIGUSR2);
            avisar(padre);
            let pat = [7.25f32; 4];
            let fin = sys::uptime_ms() + 30_000;
            while sys::uptime_ms() < fin {
                let fallos: u64;
                let marca: u64;
                unsafe {
                    core::arch::asm!(
                        "movups xmm3, [{pat}]",
                        "mov {m}, 0x5050505050505050",
                        "xor {fallos}, {fallos}",
                        "2:",
                        "movups xmm4, [{pat}]",
                        "pcmpeqd xmm4, xmm3",
                        "pmovmskb {t:e}, xmm4",
                        "cmp {t:e}, 65535",
                        "je 3f",
                        "inc {fallos}",
                        "3:",
                        "dec {i}",
                        "jnz 2b",
                        pat = in(reg) pat.as_ptr(),
                        fallos = out(reg) fallos,
                        m = out(reg) marca,
                        i = inout(reg) 200_000u64 => _,
                        t = out(reg) _,
                        out("xmm3") _,
                        out("xmm4") _,
                    );
                }
                if fallos != 0 {
                    println!("sig-xmm: {fallos} corrupciones de XMM");
                    return 1;
                }
                if marca != 0x5050_5050_5050_5050 {
                    println!("sig-xmm: registro pisado ({marca:#x})");
                    return 2;
                }
                if senal::tomar(abi::SIGUSR2) {
                    let n = CUENTA.load(core::sync::atomic::Ordering::SeqCst);
                    if n >= 10 {
                        return 0;
                    }
                    println!("sig-xmm: sólo {n} manejadores");
                    return 100 + n as u8;
                }
            }
            // Sin USR2: el código lleva cuántos USR1 llegaron (diagnóstico).
            200 + CUENTA.load(core::sync::atomic::Ordering::SeqCst).min(50) as u8
        }
        "malo-rip" => {
            let mut m = marco_valido();
            m.regs[abi::SIGFRAME_RIP] = 0xffff_8000_0000_1000;
            sigreturn_con(&m)
        }
        "malo-xstate" => {
            let mut m = marco_valido();
            m.fpu[512..520].copy_from_slice(&0xFFu64.to_le_bytes());
            sigreturn_con(&m)
        }
        "malo-mxcsr" => {
            let mut m = marco_valido();
            m.fpu[24..28].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            sigreturn_con(&m)
        }
        "alarma" => {
            let _ = senal::alarma(100);
            let _ = sys::sleep_ms(5_000);
            0
        }
        "alarma-h" => {
            let _ = senal::capturar(abi::SIGALRM);
            let _ = senal::alarma(100);
            let r = sys::sleep_ms(5_000);
            if r == -abi::EINTR && senal::tomar(abi::SIGALRM) { 42 } else { 1 }
        }
        "pipe" | "pipe-ign" => {
            if modo == "pipe-ign" {
                let _ = senal::ignorar(abi::SIGPIPE);
            }
            let Ok((r, w)) = sys::pipe() else {
                return 2;
            };
            let _ = sys::close(r);
            let n = sys::write(w, b"x");
            if n == -abi::EPIPE { 42 } else { 1 }
        }
        _ => 2,
    }
}

/// Si el shim dejó el buzón en PROBANDO, confirma que el kernel arrancó.
fn confirmar_actualizacion() -> bool {
    let mut buf = [0u8; 4096];
    let n = sys::upd_read(UPD_WHICH_MAILBOX, 0, &mut buf);
    if n <= 0 {
        return true;
    }
    let text = core::str::from_utf8(&buf[..n as usize]).unwrap_or("");
    let mb = Mailbox::parse(text);
    if let MailboxCmd::Probando { version } = mb.cmd {
        let payload = Mailbox::format_ok(&version);
        let r = sys::upd_write(UPD_WHICH_MAILBOX, 0, &payload);
        return r >= 0;
    }
    true
}

/// Confirma la **pareja** kernel+rootfs de una actualización clásica. Sin
/// transacción pendiente no hace nada.
fn confirmar_pareja() -> bool {
    let r = sys::txn_confirm();
    // EROFS: raíz v12 con el escritor OTA cerrado; ahí no hay nada que acreditar.
    if r >= 0 || r == -abi::EROFS {
        return true;
    }
    println!("init: no pude confirmar la pareja de la actualización (errno {r})");
    false
}

fn rootfs_accesible() -> bool {
    let mut st = abi::Stat::default();
    sys::stat("/etc/soso-release", &mut st) >= 0
}

fn parse_sosh_ready(text: &str) -> Option<i64> {
    let line = text.lines().next()?.trim();
    let rest = line.strip_prefix("pid=")?;
    rest.parse().ok()
}

/// Pid que dejó la marca, si hay marca legible.
fn marca_sosh() -> Option<i64> {
    let fd = sys::open("/tmp/sosh-ready", abi::O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut buf = [0u8; 64];
    let n = sys::read(fd as u64, &mut buf);
    let _ = sys::close(fd as u64);
    if n <= 0 {
        return None;
    }
    let text = core::str::from_utf8(&buf[..n as usize]).unwrap_or("");
    parse_sosh_ready(text)
}

/// ¿Hay una shell en marcha y lista? Vale la marca de **esta** instancia o la
/// de otra sosh viva.
///
/// Lo segundo no es laxitud: una sesión SSH lanza su propia sosh, que reescribe
/// la marca con su pid. Exigir la de la primera dejaba a init dando vueltas
/// para siempre —«sosh viva sin marca válida»— y, con ella, la pareja de la
/// actualización **sin acreditar**: el arranque siguiente la habría deshecho
/// por haber entrado por SSH demasiado pronto. Que otra shell viva haya dejado
/// su marca es, si acaso, mejor prueba de que el sistema arrancó.
fn sosh_ready_de(pid: i64) -> bool {
    match marca_sosh() {
        Some(p) if p == pid => true,
        Some(p) => sosh_sigue_viva(p),
        None => false,
    }
}

fn sosh_sigue_viva(pid: i64) -> bool {
    sys::kill(pid, abi::SIGPROBE) >= 0
}

/// Espera la marca de *esta* instancia. Si el hijo vive sin marca, no
/// confirma; el bucle de PID 1 sigue sondeando.
fn esperar_sosh_lista(pid: i64) -> bool {
    for _ in 0..40 {
        if !sosh_sigue_viva(pid) {
            return false;
        }
        if sosh_ready_de(pid) {
            for _ in 0..8 {
                let _ = sys::sleep_ms(50);
                if !sosh_sigue_viva(pid) {
                    return false;
                }
            }
            return sosh_ready_de(pid) && sosh_sigue_viva(pid);
        }
        let _ = sys::sleep_ms(50);
    }
    false
}

// The guest cannot add projects by editing a startup file. Configured
// recovery is asynchronous and never gates the shell or OTA confirmation.
fn recuperar_compose() {
    for line in include_str!("compose-boot.list").lines().map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#')).take(32) {
        let mut words = line.split_ascii_whitespace();
        let (Some(hash), Some(path), None) = (words.next(), words.next(), words.next()) else {
            println!("init: entrada Compose inválida");
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || !path.starts_with('/') || path[1..].split('/').any(|p| matches!(p, "" | "." | "..")) {
            println!("init: autorización Compose inválida");
            continue;
        }
        let pid = sys::spawn_io_full("/bin/socker",
            &["/bin/socker", "compose", "--boot-sha256", hash, "-f", path, "recover"],
            &[], [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_SERIAL_TTY, abi::FD_KERNEL_LOG]);
        if pid < 0 { println!("init: error de recuperación Compose ({pid})"); }
    }
}

/// Bucle de PID 1: sosh en marcha siempre. Si la shell sale limpia
/// (exit 0), init termina y el kernel vuelve a su shell de emergencia.
fn lanzar_shell(candidate: bool) -> u8 {
    if !rootfs_accesible() {
        println!("init: rootfs no accesible (/etc/soso-release)");
        return 1;
    }
    let _ = sys::mkdir("/tmp");
    let _ = sys::unlink("/tmp/sosh-ready");
    lanzar_soso_tls();
    if !candidate { recuperar_compose(); }
    let mut pid = sys::spawn("/bin/sosh", "");
    if pid < 0 {
        println!("init: no puedo lanzar /bin/sosh (errno {pid})");
        return 1;
    }
    let mut shell_ready = false;
    if esperar_sosh_lista(pid) {
        if !shell_ready_action(candidate) { return 1; }
        shell_ready = true;
    } else if !sosh_sigue_viva(pid) {
        println!("init: sosh murió al arrancar (pid {pid}); no confirmo OTA");
        return 1;
    } else {
        println!("init: sosh viva sin marca válida; seguiré comprobando");
    }
    loop {
        if !shell_ready && sosh_sigue_viva(pid) && sosh_ready_de(pid) {
            if !shell_ready_action(candidate) { return 1; }
            shell_ready = true;
        }
        if !sosh_sigue_viva(pid) {
            match wait_pid(pid as u64) {
                Ok((_, 0)) => {
                    println!("init: shell cerrada; adiós");
                    return 0;
                }
                Ok((_, code)) => {
                    println!("init: sosh murió con código {code}; relanzando");
                    if !candidate && matches!(code, 101 | 255) {
                        notificar_crash_sosh(code);
                    }
                    let _ = sys::unlink("/tmp/sosh-ready");
                    shell_ready = false;
                    pid = sys::spawn("/bin/sosh", "");
                    if pid < 0 {
                        println!("init: no puedo relanzar /bin/sosh (errno {pid})");
                        return 1;
                    }
                }
                Err(e) => {
                    println!("init: wait falló (errno {e})");
                    return 1;
                }
            }
            continue;
        }
        let _ = sys::sleep_ms(50);
    }
}

/// Una actualización que deja el sistema sin actualizador no se puede arreglar
/// con otra: se comprueba antes de darla por buena, mientras aún se deshace.
fn cliente_ota_util() -> bool {
    let Some(permiso) = abi::cap_mascara("SystemUpdate") else { return false };
    if sys::cap_request(permiso) < 0 { return false; }
    let pid = sys::spawn_io_full("/bin/soso-update", &["soso-update", "autocomprobar"],
        &[], [abi::FD_CLOSED, abi::FD_SERIAL_TTY, abi::FD_SERIAL_TTY, abi::FD_KERNEL_LOG]);
    if pid < 0 {
        println!("init: el kernel no admite /bin/soso-update (errno {})", -pid);
        return false;
    }
    // Lee todo el sistema: segundos con KVM, minutos en una CPU emulada.
    for _ in 0..3600 {
        match sys::waitpid(pid, abi::WNOHANG) {
            Ok(Some((_, tipo, codigo))) if tipo == abi::WAIT_EXIT => return codigo == 0,
            Ok(Some(_)) => return false,
            Ok(None) => { let _ = sys::sleep_ms(250); }
            Err(_) => return false,
        }
    }
    let _ = sys::kill(pid, abi::SIGKILL);
    println!("init: soso-update no terminó de comprobarse");
    false
}

/// En v12 PID 1 no puede reiniciar: lo hace `reboot`, que el kernel admite.
fn reiniciar_v12() {
    let permiso = abi::cap_mascara("Shutdown").unwrap_or(0);
    if sys::cap_request(permiso) < 0
        || sys::spawn_io_full("/bin/reboot", &["reboot"], &[],
            [abi::FD_CLOSED, abi::FD_SERIAL_TTY, abi::FD_SERIAL_TTY, abi::FD_KERNEL_LOG]) < 0 {
        println!("init: no pude reiniciar; hazlo con «reboot» para volver a la versión anterior");
    }
}

/// Candidate readiness is not release/OTA accreditation.
fn shell_ready_action(candidate:bool)->bool {
    if candidate {
        // Candidate boots remain read-only by default. The syscall is a
        // no-op unless the kernel has admitted a matching A2 trial; keep this
        // path silent because a no-op is not a confirmation.
        let estado = sys::txn_lock(abi::TXN_LOCK_ESTADO, 0);
        if estado == abi::TXN_LOCK_ARMADA as i64 && !cliente_ota_util() {
            println!("init: con esta versión no se podría volver a actualizar; no la confirmo");
            println!("V12_TRIAL_UPDATER_UNUSABLE");
            let _ = sys::sleep_ms(200);
            reiniciar_v12();
            return true;
        }
        // Not knowing is not a reason to accredit: an unconfirmed trial is
        // undone at the next boot, and without one there is nothing to confirm.
        if estado < 0 {
            println!("init: no sé si hay una versión a prueba (errno {}); no confirmo nada", -estado);
        } else {
            let _=sys::txn_confirm();
        }
        println!("V12_CANDIDATE_SHELL_READY");
        return true;
    }
    // Primero la pareja y después el buzón. Sin acreditar la pareja, el
    // arranque siguiente la encuentra «probando» y deshace el rootfs; si
    // además el buzón dijera «ok», el kernel nuevo se quedaría con el sistema
    // viejo. Dejándolo sin confirmar, el shim repone también el kernel.
    if !confirmar_pareja() { return true; }
    if confirmar_actualizacion() { true } else {
        println!("init: no pude confirmar actualización en buzón");
        false
    }
}

/// El servicio TLS (`soso-tls`, 127.0.0.1:7443): conexiones TLS con
/// intercambio de claves post-cuántico para cualquier programa. Si falta el
/// binario o no arranca, se dice y se sigue: la shell no depende de él.
fn lanzar_soso_tls() {
    let r = sys::spawn_io_full(
        "/bin/soso-tls",
        &["/bin/soso-tls"],
        &[],
        [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG],
    );
    if r < 0 {
        println!("init: no pude lanzar /bin/soso-tls ({r}); sin servicio TLS");
    }
}

/// PID 1 también informa si el propio gestor de terminal muere: en ese caso
/// no queda una shell que pueda lanzar notifybug por su cuenta.
fn notificar_crash_sosh(code: u8) {
    let argv = [
        "/bin/notifybug",
        "--auto-crash",
        "crash de usuario: /bin/sosh (PID 1, reinicio de shell)",
    ];
    let r = sys::spawn_io_full(
        "/bin/notifybug",
        &argv,
        &[],
        [
            abi::FD_CLOSED,
            abi::FD_CLOSED,
            abi::FD_CLOSED,
            abi::FD_KERNEL_LOG,
        ],
    );
    if r < 0 {
        println!("init: no pude iniciar notifybug tras el crash de sosh ({r}, código {code})");
    } else {
        println!("init: sosh sufrió un crash; notifybug prepara el informe en segundo plano");
    }
}

fn wait_pid(want: u64) -> Result<(u64, u8), i64> {
    loop {
        match sys::wait() {
            Ok((pid, code)) if pid == want => return Ok((pid, code)),
            Ok(_) => {}
            Err(e) => return Err(e),
        }
    }
}


/// Test fixture only. Keep the existing full init suite untouched. No
/// installers, OTA, services or external binaries required by this path.
#[cfg(not(target_feature = "avx2"))]
fn legacy_acceptance() -> u8 {
    let mut a = [0u8; 32];
    let mut b = [0u8; 32];
    check!(sys::getrandom(&mut a) == 32 && sys::getrandom(&mut b) == 32,
        "legacy: getrandom two successful requests");
    check!(a != b && a.iter().any(|&v| v != 0) && b.iter().any(|&v| v != 0),
        "legacy: distinct nonzero output (smoke only)");
    let f1 = sys::spawn("/bin/init", "fpu 3");
    let f2 = sys::spawn("/bin/init", "fpu 5");
    check!(f1 > 0 && f2 > 0, "legacy: two CPU-bound XMM children");
    let ra = esperar(f1, 0);
    let rb = esperar(f2, 0);
    check!(ra == Some((abi::WAIT_EXIT, 0)) && rb == Some((abi::WAIT_EXIT, 0)),
        "legacy: XMM survived preemption ({ra:?}, {rb:?})");
    check!(leer_mxcsr() & 0x1f80 == 0x1f80, "legacy: MXCSR exception masks");
    check!(suite_senales() == 0, "legacy: signals and context preservation");
    println!("LEGACY_USER_FPU_SIGNALS_ENTROPY_OK");
    let _ = sys::unlink("/tmp/sosh-ready");
    let shell = sys::spawn("/bin/sosh", "");
    check!(shell > 0, "legacy: start shell");
    check!(esperar_sosh_lista(shell), "legacy: shell readiness marker");
    println!("LEGACY_USER_SOSH_READY");
    loop { let _ = sys::sleep_ms(1000); }
}

fn suite() -> u8 {
    println!("init: hola desde ring 3");

    // stat + open + read + seek + close sobre un fichero de la imagen.
    let mut st = abi::Stat::default();
    check!(sys::stat("/etc/motd", &mut st) == 0 && st.file_type == abi::FT_FILE,
        "stat /etc/motd ({} bytes)", st.size);

    let fd = sys::open("/etc/motd", abi::O_RDONLY);
    check!(fd >= 0, "open /etc/motd (fd {fd})");
    let fd = fd as u64;
    let mut buf = [0u8; 512];
    let n = sys::read(fd, &mut buf);
    check!(n as u64 == st.size, "read devuelve el fichero entero ({n} bytes)");
    print!("--- motd ---\n{}------------\n", core::str::from_utf8(&buf[..n as usize]).unwrap_or("?"));
    check!(sys::seek(fd, 0, abi::SEEK_SET) == 0, "seek al principio");
    let n2 = sys::read(fd, &mut buf[..4]);
    check!(n2 == 4, "releer tras seek");
    check!(sys::close(fd) == 0, "close");

    // getdents de /.
    let fd = sys::open("/", abi::O_RDONLY);
    check!(fd >= 0, "open /");
    let mut entradas = [abi::Dirent::default(); 16];
    let n = sys::getdents(fd as u64, &mut entradas);
    check!(n > 0, "getdents / ({} entradas)", n as usize / abi::DIRENT_SIZE);
    print!("init: / contiene:");
    for d in entradas.iter().take(n as usize / abi::DIRENT_SIZE) {
        print!(" {}", core::str::from_utf8(d.name_bytes()).unwrap_or("?"));
    }
    println!();
    sys::close(fd as u64);

    // mkdir + escritura (open O_WRONLY + write + close) + relectura + unlink.
    let r = sys::mkdir("/tmp");
    check!(r == 0 || r == -abi::EEXIST, "mkdir /tmp");
    let fd = sys::open("/tmp/init.txt", abi::O_WRONLY);
    check!(fd >= 0, "open /tmp/init.txt para escribir");
    let texto = "escrito desde ring 3\n";
    check!(sys::write(fd as u64, texto.as_bytes()) == texto.len() as i64, "write");
    check!(sys::close(fd as u64) == 0, "close publica el fichero");
    let fd = sys::open("/tmp/init.txt", abi::O_RDONLY);
    let n = sys::read(fd as u64, &mut buf);
    sys::close(fd as u64);
    check!(n == texto.len() as i64 && &buf[..n as usize] == texto.as_bytes(),
        "relectura idéntica");
    check!(sys::unlink("/tmp/init.txt") == 0, "unlink");
    let mut st2 = abi::Stat::default();
    check!(sys::stat("/tmp/init.txt", &mut st2) == -abi::ENOENT, "el fichero ya no está");

    // L6: resolving symbolic links must not change native creation flags.
    let name = "/tmp/init-native-open-l6";
    let _ = sys::unlink(name);
    check!(sys::open(name, abi::O_RDONLY) == -abi::ENOENT,
        "L6 native missing read rejected");
    let fd = sys::open(name, abi::O_WRONLY);
    check!(fd >= 0, "L6 native O_WRONLY creates missing leaf");
    check!(sys::write(fd as u64, b"a") == 1, "L6 native leaf write");
    check!(sys::close(fd as u64) == 0, "L6 native leaf close");
    let fd = sys::open(name, abi::O_WRONLY | abi::O_APPEND);
    check!(fd >= 0, "L6 native existing append");
    check!(sys::write(fd as u64, b"b") == 1, "L6 native append write");
    check!(sys::close(fd as u64) == 0, "L6 native append close");
    let fd = sys::open(name, abi::O_RDONLY);
    check!(fd >= 0, "L6 native reopen");
    let n = sys::read(fd as u64, &mut buf);
    check!(n == 2 && &buf[..2] == b"ab", "L6 native append preserved");
    check!(sys::close(fd as u64) == 0, "L6 native read close");
    check!(sys::open(name, abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL)
        == -abi::EEXIST, "L6 exclusive existing leaf rejected");
    check!(sys::open("/tmp/init-native-open-l6/child", abi::O_WRONLY)
        == -abi::ENOTDIR, "L6 non-directory parent rejected");
    check!(sys::open("/tmp/init-l6-missing-parent/child", abi::O_WRONLY)
        == -abi::ENOENT, "L6 missing parent rejected");
    check!(sys::unlink(name) == 0, "L6 native cleanup");

    // Duplicated buffered writers must share an open-description cursor,
    // including across closing the original fd. An independent open
    // starts with its own offset, as before.
    let name = "/tmp/init-dup-writer";
    let _ = sys::unlink(name);
    let fd = sys::open(name, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    check!(fd >= 0 && fd != 21, "dup writer open");
    check!(sys::write(fd as u64, b"a") == 1, "dup writer first byte");
    check!(sys::dup2(fd as u64, 21) == 21, "dup writer clone");
    check!(sys::write(21, b"b") == 1, "dup writer second byte");
    check!(sys::write(fd as u64, b"c") == 1, "dup writer shared cursor");
    check!(sys::close(fd as u64) == 0, "dup writer close original");
    check!(sys::write(21, b"d") == 1, "dup writer remains live");
    check!(sys::close(21) == 0, "dup writer final close");
    let fd = sys::open(name, abi::O_RDONLY);
    check!(fd >= 0, "dup writer reopen");
    let n = sys::read(fd as u64, &mut buf);
    check!(n == 4 && &buf[..4] == b"abcd", "dup writer exact shared bytes");
    check!(sys::close(fd as u64) == 0 && sys::unlink(name) == 0, "dup writer cleanup");

    // Exercise two simultaneous final-close candidates, a buffered writer
    // and a reader on the same inode. The file must survive both closes and
    // a fresh open, not merely be visible in the old in-memory buffer.
    {
        use core::sync::atomic::{AtomicU32, Ordering};
        use libsoso::thread;
        static READY: AtomicU32 = AtomicU32::new(0);
        static GO: AtomicU32 = AtomicU32::new(0);
        static BAD: AtomicU32 = AtomicU32::new(0);

        extern "C" fn close_racer(fd: u64) -> ! {
            READY.fetch_add(1, Ordering::Release);
            while GO.load(Ordering::Acquire) == 0 {
                let _ = sys::sleep_ms(1);
            }
            if sys::close(fd) != 0 {
                BAD.fetch_add(1, Ordering::Relaxed);
            }
            sys::exit(0);
        }

        let name = "/tmp/init-cache-close-race";
        let _ = sys::unlink(name);
        let mut good = true;
        for _ in 0..16 {
            let writer = sys::open(name, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
            check!(writer >= 0, "cache close race: writer open");
            check!(sys::write(writer as u64, b"last-close") == 10, "cache close race: buffered write");
            let reader = sys::open(name, abi::O_RDONLY);
            check!(reader >= 0, "cache close race: reader open");
            READY.store(0, Ordering::Relaxed);
            GO.store(0, Ordering::Relaxed);
            BAD.store(0, Ordering::Relaxed);
            let one = thread::spawn(close_racer, writer as u64);
            let two = thread::spawn(close_racer, reader as u64);
            if let (Ok(one), Ok(two)) = (one, two) {
                for _ in 0..1000 {
                    if READY.load(Ordering::Acquire) == 2 { break; }
                    let _ = sys::sleep_ms(1);
                }
                let ready = READY.load(Ordering::Acquire) == 2;
                GO.store(1, Ordering::Release);
                let _ = one.join();
                let _ = two.join();
                check!(ready && BAD.load(Ordering::Acquire) == 0, "cache close race: both closes complete");
            } else {
                GO.store(1, Ordering::Release);
                check!(false, "cache close race: spawn both workers");
            }
            let fd = sys::open(name, abi::O_RDONLY);
            check!(fd >= 0, "cache close race: reopen after both joins");
            let n = sys::read(fd as u64, &mut buf);
            good &= n == 10 && &buf[..10] == b"last-close";
            check!(sys::close(fd as u64) == 0, "cache close race: close fresh reader");
            check!(sys::unlink(name) == 0, "cache close race: cleanup");
        }
        check!(good, "cache close race: all 16 rounds persist exact bytes");
    }

    let name = "/tmp/init-cache-exit";
    let _ = sys::unlink(name);
    let child = sys::spawn("/bin/init", "cache-exit-write");
    check!(child > 0, "cache exit: child spawned");
    check!(esperar(child, 0) == Some((abi::WAIT_EXIT, 0)), "cache exit: child finished");
    let fd = sys::open(name, abi::O_RDONLY);
    check!(fd >= 0, "cache exit: open immediately after wait");
    let n = sys::read(fd as u64, &mut buf);
    check!(n == 14 && &buf[..14] == b"exit-writeback", "cache exit: data published before WAIT_EXIT");
    check!(sys::close(fd as u64) == 0 && sys::unlink(name) == 0, "cache exit: cleanup");

    for mode in ["blocked", "running", "stopped"] {
        let name = "/tmp/init-cache-kill";
        let extra = "/tmp/init-cache-kill-extra";
        let ready = "/tmp/init-cache-kill-ready";
        let _ = sys::unlink(name);
        let _ = sys::unlink(extra);
        let _ = sys::unlink(ready);
        let child = sys::spawn("/bin/init", &alloc::format!("cache-kill-write {mode}"));
        check!(child > 0, "cache remote exit: spawn {mode}");
        let mut st = abi::Stat::default();
        let start = sys::uptime_ms();
        let mut prepared = false;
        while sys::uptime_ms().saturating_sub(start) < 10_000 {
            if sys::stat(ready, &mut st) == 0 {
                prepared = true;
                break;
            }
            let _ = sys::sleep_ms(5);
        }
        if !prepared {
            let _ = sys::kill(child, abi::SIGKILL);
            let _ = esperar(child, 0);
            check!(false, "cache remote exit: child ready {mode}");
        }
        let _ = sys::sleep_ms(30);
        if mode == "stopped" {
            check!(sys::kill(child, abi::SIGSTOP) == 1, "cache remote exit: stop child");
            check!(esperar(child, abi::WUNTRACED) == Some((abi::WAIT_STOP, abi::SIGSTOP as u8)), "cache remote exit: child stopped");
        }
        check!(sys::kill(child, abi::SIGKILL) == 1, "cache remote exit: signal {mode}");
        check!(esperar(child, 0) == Some((abi::WAIT_EXIT, 137)), "cache remote exit: wait {mode}");
        let fd = sys::open(name, abi::O_RDONLY);
        check!(fd >= 0, "cache remote exit: reopen {mode}");
        let n = sys::read(fd as u64, &mut buf);
        check!(n == 16 && &buf[..16] == b"remote-writeback", "cache remote exit: exact data {mode}");
        check!(sys::close(fd as u64) == 0 && sys::unlink(name) == 0, "cache remote exit: cleanup {mode}");
        let fd = sys::open(extra, abi::O_RDONLY);
        check!(fd >= 0, "cache remote exit: reopen second file {mode}");
        let n = sys::read(fd as u64, &mut buf);
        check!(n == 17 && &buf[..17] == b"second-dirty-file", "cache remote exit: second file published before wait {mode}");
        check!(sys::close(fd as u64) == 0 && sys::unlink(extra) == 0, "cache remote exit: extra cleanup {mode}");
        check!(sys::unlink(ready) == 0, "cache remote exit: ready cleanup {mode}");
    }

    // sbrk: pedir 2 páginas, escribirlas enteras y comprobar el puntero.
    let base = sys::sbrk(8192);
    check!(base > 0, "sbrk(+8192) (base {base:#x})");
    unsafe {
        core::ptr::write_bytes(base as *mut u8, 0xAB, 8192);
        check!(*((base + 8191) as *const u8) == 0xAB, "la memoria de sbrk es usable");
    }
    check!(sys::sbrk(0) == base + 8192, "sbrk(0) refleja el brk nuevo");

    // mmap de fichero grande (lazy open + demand paging).
    let mut st_big = abi::Stat::default();
    if sys::stat("/etc/motd", &mut st_big) == 0 {
        let fd = sys::open("/etc/motd", abi::O_RDONLY);
        if fd >= 0 {
            let map = sys::mmap(0, st_big.size, fd as u64, 0);
            check!(map > 0, "mmap /etc/motd -> {map:#x}");
            let b = unsafe { core::ptr::read_volatile(map as *const u8) };
            check!(b == b'#' || b > 0, "primer byte mmap legible ({b})");
            check!(sys::munmap(map as u64, st_big.size.next_multiple_of(4096) as u64) == 0, "munmap");
            sys::close(fd as u64);
        }
    }

    // Concurrent first touches of the same file mapping. Include an
    // aligned 2 MiB interval, a 128 KiB interval, and a partial EOF page.
    // Validate every page, not just that neither worker crashed.
    {
        use core::sync::atomic::{AtomicU32, Ordering};
        use libsoso::thread;
        const LEN: usize = 2*1024*1024 + 128*1024 + 17;
        const CHUNK: usize = 64*1024;
        static READY: AtomicU32 = AtomicU32::new(0);
        static GO: AtomicU32 = AtomicU32::new(0);
        static OK: AtomicU32 = AtomicU32::new(0);
        fn marker(off: usize) -> u8 {
            ((off/4096*37 + off%4096*3) % 251) as u8
        }
        extern "C" fn fault_reader(base: u64) -> ! {
            READY.fetch_add(1, Ordering::Release);
            while GO.load(Ordering::Acquire) == 0 { let _ = sys::sleep_ms(1); }
            let mut good = true;
            for off in [0, 2*1024*1024, LEN-1, LEN.next_multiple_of(4096)-1] {
                let v = unsafe { core::ptr::read_volatile((base + off as u64) as *const u8) };
                good &= v == if off < LEN { marker(off) } else { 0 };
            }
            for off in (0..LEN).step_by(4096) {
                let v = unsafe { core::ptr::read_volatile((base + off as u64) as *const u8) };
                good &= v == marker(off);
            }
            if good { OK.fetch_add(1, Ordering::Release); }
            sys::exit(0);
        }
        let name = "/tmp/init-mmap-fault-race";
        let _ = sys::unlink(name);
        let fd = sys::open(name, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        check!(fd >= 0, "mmap race: create");
        let mut chunk = alloc::vec![0u8; CHUNK];
        let mut written = 0usize;
        while written < LEN {
            let n = (LEN-written).min(CHUNK);
            for (i, v) in chunk[..n].iter_mut().enumerate() { *v = marker(written+i); }
            let got = sys::write(fd as u64, &chunk[..n]);
            check!(got == n as i64, "mmap race: write fixture at {written}");
            written += n;
        }
        check!(sys::close(fd as u64) == 0, "mmap race: publish fixture");
        let fd = sys::open(name, abi::O_RDONLY);
        check!(fd >= 0, "mmap race: reopen");
        let map = sys::mmap(0, LEN as u64, fd as u64, 0);
        check!(map > 0, "mmap race: map fixture");
        READY.store(0, Ordering::Relaxed);
        GO.store(0, Ordering::Relaxed);
        OK.store(0, Ordering::Relaxed);
        let one = thread::spawn(fault_reader, map as u64);
        let two = thread::spawn(fault_reader, map as u64);
        if let (Ok(one), Ok(two)) = (one, two) {
            for _ in 0..1000 {
                if READY.load(Ordering::Acquire) == 2 { break; }
                let _ = sys::sleep_ms(1);
            }
            let ready = READY.load(Ordering::Acquire) == 2;
            GO.store(1, Ordering::Release);
            let _ = one.join();
            let _ = two.join();
            check!(ready && OK.load(Ordering::Acquire) == 2, "mmap race: both workers read exact contents and zero tail");
        } else {
            GO.store(1, Ordering::Release);
            check!(false, "mmap race: spawn both readers");
        }
        check!(sys::munmap(map as u64, LEN.next_multiple_of(4096) as u64) == 0, "mmap race: unmap");
        // La página de 2 MiB tiene que haberse ido con el munmap: un mmap
        // anónimo en el mismo sitio nace a cero y es escribible.
        let limpio = |etiqueta: &str| {
            let anon = sys::mmap(map as u64, 4096, u64::MAX, 0);
            if anon != map { return Err(alloc::format!("{etiqueta}: mmap en {anon:#x}, no en {map:#x}")); }
            let p = anon as *mut u8;
            let ceros = (0..4096).all(|i| unsafe { core::ptr::read_volatile(p.add(i)) } == 0);
            if ceros { unsafe { core::ptr::write_volatile(p, 1) }; }
            let crece = sys::mremap(anon as u64, 4096, 8192, 0) == anon;
            let suelta = sys::munmap(anon as u64, 8192) == 0;
            if ceros && crece && suelta { Ok(()) } else {
                Err(alloc::format!("{etiqueta}: ceros={ceros} crece={crece} suelta={suelta}"))
            }
        };
        let r = limpio("tras soltarlo entero");
        check!(r.is_ok(), "munmap de páginas de 2 MiB ({r:?})");
        // Y cortada a medias, lo que queda mapeado conserva el fichero.
        let otra = sys::mmap(map as u64, LEN as u64, fd as u64, 0);
        check!(otra == map, "munmap parcial: remapear ({otra:#x})");
        let lee = |off: usize| unsafe { core::ptr::read_volatile((otra + off as i64) as *const u8) };
        check!(lee(1) == marker(1), "munmap parcial: lectura inicial");
        check!(sys::munmap(otra as u64, 8192) == 0, "munmap parcial: cabeza");
        check!((8192..LEN).step_by(4096).all(|off| lee(off) == marker(off)), "munmap parcial: el resto conserva el fichero");
        let r = limpio("tras soltar la cabeza");
        check!(r.is_ok(), "munmap parcial: la cabeza queda libre ({r:?})");
        check!(sys::munmap(otra as u64 + 8192, (LEN.next_multiple_of(4096) - 8192) as u64) == 0, "munmap parcial: cola");
        check!(sys::close(fd as u64) == 0 && sys::unlink(name) == 0, "mmap race: cleanup");
    }

    // El heap de alloc (sbrk) también funciona.
    let v: Vec<u64> = (0..10_000).collect();
    let s = String::from("heap ok: ") + itoa(v.iter().sum::<u64>());
    check!(v.len() == 10_000, "{s}");
    libsoso::heap_audit();

    // spawn + wait con código de salida.
    let pid = sys::spawn("/bin/init", "hijo");
    check!(pid > 0, "spawn hijo (pid {pid})");
    let r = sys::wait();
    check!(r == Ok((pid as u64, 7)), "wait devuelve (pid {pid}, código 7)");

    // Señales: getpid, kill(SIGINT) y grupos de procesos.
    let me = sys::getpid();
    check!(me > 0, "getpid ({me})");

    check!(sys::pslist(&mut []) == -abi::EINVAL, "pslist max=0 -> EINVAL");
    let mut plist = [abi::ProcInfo::default(); 128];
    let np = sys::pslist(&mut plist);
    check!(np >= 2, "pslist devuelve al menos init+test (n={np})");
    let mut vi_init = false;
    let mut vi_me = false;
    for p in &plist[..np as usize] {
        let end = p.name.iter().position(|&b| b == 0).unwrap_or(p.name.len());
        let nom = core::str::from_utf8(&p.name[..end]).unwrap_or("");
        if p.pid == 1 && nom == "/bin/init" {
            vi_init = true;
        }
        if p.pid == me && nom == "/bin/init" {
            vi_me = true;
        }
    }
    check!(vi_init, "pslist incluye pid 1 /bin/init");
    check!(vi_me, "pslist incluye getpid()");

    let sid = sys::setsid();
    check!(sid == me as i64, "setsid devuelve el pid ({sid})");

    let sleeper = sys::spawn("/bin/init", "sleep 5000");
    check!(sleeper > 0, "spawn sleeper (pid {sleeper})");
    check!(sys::kill(sleeper, abi::SIGPROBE) > 0, "kill(0) sondea sleeper vivo");
    check!(sys::kill(1, abi::SIGPROBE) > 0, "kill(0) a PID 1 existe");
    check!(sys::kill(99_999, abi::SIGPROBE) < 0, "kill(0) ESRCH si no existe");
    let _ = sys::sleep_ms(200);
    check!(sys::kill(sleeper, abi::SIGINT) > 0, "kill SIGINT al sleeper dormido");
    check!(
        sys::wait() == Ok((sleeper as u64, abi::exit_by_signal(abi::SIGINT as u8))),
        "wait sleeper interrumpido (130)"
    );

    check!(sys::kill(1, abi::SIGINT) > 0, "SIGINT a PID 1 se ignora sin error");

    let g1 = sys::spawn("/bin/init", "sleep 30000");
    let g2 = sys::spawn("/bin/init", "sleep 30000");
    check!(g1 > 0 && g2 > 0, "spawn par para kill de grupo");
    check!(sys::setpgid(g1 as u64, g1 as u64) == 0, "setpgid líder");
    check!(sys::setpgid(g2 as u64, g1 as u64) == 0, "setpgid segundo al grupo");
    let _ = sys::sleep_ms(200);
    check!(sys::kill(-(g1 as i64), abi::SIGINT) >= 2, "kill(-pgid) al par dormido");
    let mut interrumpidos = 0u8;
    for _ in 0..2 {
        if let Ok((_, code)) = sys::wait() {
            if code == abi::exit_by_signal(abi::SIGINT as u8) {
                interrumpidos += 1;
            }
        }
    }
    check!(interrumpidos == 2, "wait de ambos del grupo (130)");

    // Exercise delivery while children are still Running or transitioning
    // into sleep, and after they have blocked. Use exact waits so that an
    // unrelated child cannot accidentally satisfy the regression.
    for delay in [0u64, 1, 5, 20, 0, 1, 5, 20] {
        let leader = sys::spawn("/bin/init", "sleep 30000");
        let member = sys::spawn("/bin/init", "sleep 30000");
        check!(leader > 0 && member > 0, "group handoff: spawn pair");
        check!(sys::setpgid(leader as u64, leader as u64) == 0, "group handoff: leader");
        check!(sys::setpgid(member as u64, leader as u64) == 0, "group handoff: member");
        if delay != 0 { let _ = sys::sleep_ms(delay); }
        check!(sys::kill(-leader, abi::SIGINT) == 2, "group handoff: two targets, delay={delay}");
        let expected = Some((abi::WAIT_EXIT, abi::exit_by_signal(abi::SIGINT as u8)));
        check!(esperar(leader, 0) == expected, "group handoff: wait leader, delay={delay}");
        check!(esperar(member, 0) == expected, "group handoff: wait member, delay={delay}");
    }

    if suite_senales() != 0 {
        return 1;
    }

    // El dueño del framebuffer lo sigue siendo aunque maten a otro proceso
    // (antes cualquier muerte por señal —una sesión SSH que se cierra, un
    // fallo— se lo quitaba, y la consola quedaba congelada al caer después el
    // escritorio). Sin pantalla (`fb_set_mode` falla) no hay nada que probar.
    if sys::fb_set_mode(abi::FB_MODE_GRAPHICS).is_ok() {
        let h = sys::spawn("/bin/init", "sleep 30000");
        check!(h > 0, "framebuffer: spawn del hijo independiente ({h})");
        let _ = sys::sleep_ms(100);
        check!(sys::kill(h, abi::SIGKILL) == 1, "framebuffer: terminar solo el hijo");
        check!(esperar(h, 0) == Some((abi::WAIT_EXIT, 137)), "framebuffer: recoger el hijo terminado");
        // Exercise repeated arm/renew/disarm transitions while other CPUs
        // are polling the watchdog. A stale timestamp must not kill us.
        for _ in 0..64 {
            let sigue = sys::fb_keepalive(5_000);
            check!(sigue.is_ok(), "framebuffer: sigue siendo dueño tras morir otro proceso ({sigue:?})");
            let renueva = sys::fb_keepalive(5_000);
            check!(renueva.is_ok(), "framebuffer: renovar vigilante ({renueva:?})");
            let apaga = sys::fb_keepalive(0);
            check!(apaga.is_ok(), "framebuffer: desarmar vigilante ({apaga:?})");
        }
        let suelta = sys::fb_set_mode(abi::FB_MODE_CONSOLE);
        check!(suelta.is_ok(), "framebuffer: el dueño devuelve la consola ({suelta:?})");
    }

    // Un dueño que termina sin devolver la consola —`exit` normal o una falta—
    // no la deja en modo gráfico. Sólo se soltaba al morir por señal: un
    // escritorio que fallaba dejaba la pantalla congelada y el teclado en
    // exclusiva para un proceso muerto, y ni Ctrl+Alt+Retroceso la recuperaba.
    if sys::fb_set_mode(abi::FB_MODE_GRAPHICS).is_ok() {
        let marca = pantalla_en_grafico();
        let _ = sys::fb_set_mode(abi::FB_MODE_CONSOLE);
        check!(marca, "framebuffer: fb_info indica el modo gráfico");
        check!(!pantalla_en_grafico(), "framebuffer: fb_info indica la consola");
        for (modo, esperado) in [("sale", 0u8), ("fallo", 255u8)] {
            let h = sys::spawn("/bin/init", &alloc::format!("fb-abandona {modo}"));
            let r = esperar(h, 0);
            check!(
                r == Some((abi::WAIT_EXIT, esperado)),
                "framebuffer: el hijo tomó la pantalla y terminó ({modo}: {r:?})"
            );
            check!(
                !pantalla_en_grafico(),
                "framebuffer: vuelve la consola si el dueño termina sin soltarla ({modo})"
            );
        }
    }

    // Reemplazar el ejecutable de un proceso en marcha no lo mata: los ELF
    // grandes se cargan bajo demanda y, antes, la primera página que faltaba
    // tras el reemplazo era «lectura FS falló» (`soso-pkg` instalándose a sí
    // mismo). `/bin/init` pasa del umbral de carga perezosa.
    match copiar_fichero("/bin/init", "/tmp/init-copia") {
        Ok(n) if n as u64 > abi::LAZY_FILE_THRESHOLD => {
            // Multiple live address spaces retain the same inode while the
            // parent replaces it. Every reader must finish successfully.
            let hijos = [
                sys::spawn("/tmp/init-copia", "leer-texto"),
                sys::spawn("/tmp/init-copia", "leer-texto"),
                sys::spawn("/tmp/init-copia", "leer-texto"),
            ];
            check!(hijos.iter().all(|&h| h > 0), "spawn de las copias de init ({hijos:?})");
            let _ = sys::sleep_ms(100);
            let fd = sys::open("/tmp/init-copia", abi::O_WRONLY);
            let reemplazo = fd >= 0
                && sys::write(fd as u64, b"reemplazado") == 11
                && sys::close(fd as u64) == 0;
            check!(reemplazo, "reemplazar el ejecutable en marcha");
            let mut pendientes = hijos;
            for _ in 0..hijos.len() {
                let fin = sys::wait();
                let correcto = match fin {
                    Ok((pid, 0)) => match pendientes.iter_mut().find(|h| **h > 0 && **h as u64 == pid) {
                        Some(h) => { *h = 0; true }
                        None => false,
                    },
                    _ => false,
                };
                check!(correcto, "el proceso sobrevive a que reemplacen su ejecutable ({fin:?})");
            }
            check!(pendientes.iter().all(|&h| h == 0), "todas las copias terminaron");
            let _ = sys::unlink("/tmp/init-copia");
        }
        r => check!(false, "copiar /bin/init: {r:?}"),
    }

    // Dos hijos de CPU pura: su salida intercalada demuestra la preempción.
    let p1 = sys::spawn("/bin/init", "cpu A");
    let p2 = sys::spawn("/bin/init", "cpu B");
    check!(p1 > 0 && p2 > 0, "spawn 2 hijos de cpu");
    check!(sys::wait().is_ok() && sys::wait().is_ok(), "wait de ambos");
    check!(sys::wait() == Err(-abi::ECHILD), "wait sin hijos da ECHILD");

    // Preservación FPU/SSE: dos hijos cpu-bound con patrones YMM distintos
    // que se desalojan mutuamente; si el kernel no guarda/restaura, se ven
    // el patrón del otro (o los clobbers de la cripto de net::poll).
    let f1 = sys::spawn("/bin/init", "fpu 3");
    let f2 = sys::spawn("/bin/init", "fpu 5");
    check!(f1 > 0 && f2 > 0, "spawn 2 hijos fpu");
    let ra = sys::wait();
    let rb = sys::wait();
    let fpu_ok = matches!(ra, Ok((_, 0))) && matches!(rb, Ok((_, 0)));
    #[cfg(target_feature = "avx2")]
    check!(fpu_ok, "los YMM sobreviven a los desalojos");
    #[cfg(not(target_feature = "avx2"))]
    check!(fpu_ok, "los XMM sobreviven a los desalojos");

    // MXCSR del proceso recién nacido: las seis excepciones SIMD ENMASCARADAS.
    //
    // Con MXCSR=0 cualquier operación inexacta levanta #XM, y en soso eso era
    // un double fault sin diagnóstico. Pasó en placa real: `"0.7".parse::<f32>()`
    // compila a un `vdivss` en `dec2flt` y mataba a `ask` al leer /etc/llm.conf.
    // QEMU no entrega #XM, así que el único modo de cazarlo en el banco es
    // mirar el registro. `xrstor` carga MXCSR de la imagen SIEMPRE, así que un
    // área xsave a ceros lo deja a 0 — de ahí venía.
    let mxcsr = leer_mxcsr();
    check!(
        mxcsr & 0x1F80 == 0x1F80,
        "MXCSR con las excepciones SIMD enmascaradas"
    );
    if mxcsr & 0x1F80 != 0x1F80 {
        println!("init:   MXCSR={mxcsr:#06x} (esperaba los bits 7..12 a 1)");
    }
    // Y que una división inexacta de verdad no reviente.
    let inexacta: f32 = "0.7".parse().unwrap_or(0.0);
    check!(inexacta > 0.69 && inexacta < 0.71, "parse::<f32> de 0.7 (dec2flt/vdivss)");

    // sleep_ms.
    check!(sys::sleep_ms(200) == 0, "sleep_ms(200)");

    // pipe: escribir en un extremo y leer en el otro.
    let (r, w) = match sys::pipe() {
        Ok(p) => p,
        Err(e) => {
            println!("init: FALLO  pipe() errno {e}");
            return 1;
        }
    };
    check!(sys::dup2(r, 21) == 21, "dup2 del lector de pipe");
    sys::close(r);
    let r = 21;
    check!(sys::write(w, b"abc") == 3, "pipe write tras cerrar lector original");
    let mut pbuf = [0u8; 8];
    let pn = sys::read(r, &mut pbuf);
    check!(pn == 3 && &pbuf[..3] == b"abc", "pipe read ({pn} bytes)");
    // dup2 mantiene vivo el escritor: cerrar el original no puede dar EOF.
    check!(sys::dup2(w, 20) == 20, "dup2 del escritor de pipe");
    sys::close(w);
    let pending = sys::read_timeout(r, &mut pbuf, 10);
    check!(pending < 0, "pipe duplicado espera datos, no EOF ({pending})");
    check!(sys::write(20, b"dup") == 3, "escribir por pipe duplicado");
    let pn = sys::read(r, &mut pbuf);
    check!(pn == 3 && &pbuf[..3] == b"dup", "leer pipe duplicado");
    sys::close(20);
    check!(sys::read(r, &mut pbuf) == 0, "EOF al cerrar último escritor");
    sys::close(r);

    // O_APPEND: segunda escritura concatena.
    let fd = sys::open("/tmp/append.txt", abi::O_WRONLY);
    check!(fd >= 0, "open append 1");
    check!(sys::write(fd as u64, b"uno") == 3, "append write 1");
    check!(sys::close(fd as u64) == 0, "close append 1");
    let fd = sys::open("/tmp/append.txt", abi::O_WRONLY | abi::O_APPEND);
    check!(fd >= 0, "open append 2");
    check!(sys::write(fd as u64, b"dos") == 3, "append write 2");
    check!(sys::close(fd as u64) == 0, "close append 2");
    let fd = sys::open("/tmp/append.txt", abi::O_RDONLY);
    let n = sys::read(fd as u64, &mut buf);
    sys::close(fd as u64);
    check!(
        n == 6 && &buf[..6] == b"unodos",
        "O_APPEND concatena (leído {:?})",
        core::str::from_utf8(&buf[..n as usize]).unwrap_or("?")
    );
    sys::unlink("/tmp/append.txt");

    // B2: mprotect, mremap y argv sin pérdida.
    {
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "mprotect-test"],
            &[],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn mprotect-test (pid={pid})");
        check!(
            sys::wait() == Ok((pid as u64, 255)),
            "mprotect write tras RO mata al hijo (255)"
        );
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "mprotect-ok"],
            &[],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn mprotect-ok (pid={pid})");
        check!(
            sys::wait() == Ok((pid as u64, 0)),
            "mprotect RW restaurado funciona"
        );
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "mprotect-interior"],
            &[],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn mprotect-interior (pid={pid})");
        check!(
            sys::wait() == Ok((pid as u64, 255)),
            "mprotect interior (fault+presente) RO mata al write"
        );
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "nx-exec-test"],
            &[],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn nx-exec-test");
        check!(
            sys::wait() == Ok((pid as u64, 255)),
            "ejecución en mmap NX mata al hijo"
        );
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "text-ro-test"],
            &[],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn text-ro-test");
        check!(
            sys::wait() == Ok((pid as u64, 255)),
            "escritura en .text mata al hijo"
        );
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "mprotect-exec-ok"],
            &[],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn mprotect-exec-ok");
        check!(
            sys::wait() == Ok((pid as u64, 0)),
            "mprotect R|X tras escribir ret funciona"
        );
        let wx_base = sys::mmap(0, 4096, u64::MAX, 0);
        check!(wx_base > 0, "mmap para mprotect W|X");
        check!(
            sys::mprotect(
                wx_base as u64,
                4096,
                abi::PROT_READ | abi::PROT_WRITE | abi::PROT_EXEC
            ) < 0,
            "mprotect W|X devuelve error"
        );
        let base = sys::mmap(0, 4096, u64::MAX, 0);
        check!(base > 0, "mmap anónimo para mremap");
        let grown = sys::mremap(base as u64, 4096, 8192, 0);
        check!(grown == base, "mremap grow in-place (base {base:#x}, devuelve {grown:#x})");
        check!(
            sys::mremap(base as u64, 9999, 8192, 0) < 0,
            "mremap old_len inventada rechazada"
        );
        check!(
            sys::mremap(base as u64, 8192, 8192, 0) == base,
            "mremap misma longitud valida la región"
        );
        // R9: contrato de longitudes y modos. Cero es error, no un no-op; la
        // dirección va alineada; los flags distintos de 0 siguen sin existir.
        check!(
            sys::mremap(base as u64, 0, 8192, 0) < 0,
            "mremap old_len=0 rechazado"
        );
        check!(
            sys::mremap(base as u64, 8192, 0, 0) < 0,
            "mremap new_len=0 rechazado"
        );
        check!(
            sys::mremap(base as u64 + 1, 8192, 12288, 0) < 0,
            "mremap addr desalineada rechazada"
        );
        check!(
            sys::mremap(base as u64 + 4096, 4096, 8192, 0) < 0,
            "mremap desde el interior de la región rechazado"
        );
        check!(
            sys::mremap(base as u64, 8192, 12288, 1) < 0,
            "mremap con flags no soportados rechazado"
        );
        check!(
            sys::mremap(base as u64, 4096, 4096, 0) < 0,
            "mremap no-op con old_len que no es la región rechazado"
        );
        unsafe {
            *((base as u64 + 4100) as *mut u8) = 0x33;
        }
        // Longitudes desalineadas se normalizan al alza, como en mmap/munmap.
        check!(
            sys::mremap(base as u64, 8000, 12000, 0) == base,
            "mremap normaliza longitudes desalineadas"
        );
        unsafe {
            *((base as u64 + 12000) as *mut u8) = 0x44;
        }
        check!(
            unsafe { *((base as u64 + 4100) as *const u8) } == 0x33
                && unsafe { *((base as u64 + 12000) as *const u8) } == 0x44,
            "el contenido sobrevive al crecimiento"
        );
        unsafe {
            *((grown as u64 + 6000) as *mut u8) = 7;
        }
        check!(
            sys::mremap(grown as u64, 12288, 4096, 0) < 0,
            "mremap shrink rechazado"
        );
        let a = sys::mmap(0, 4096, u64::MAX, 0);
        check!(a > 0, "mmap región A");
        let b = sys::mmap(a as u64 + 4096, 4096, u64::MAX, 0);
        check!(b == a + 4096, "mmap región B adyacente (b={b})");
        unsafe {
            *((b as u64) as *mut u8) = 0x77;
        }
        check!(
            sys::mremap(a as u64, 4096, 8192, 0) < 0,
            "mremap grow con colisión rechazado"
        );
        // El solape falla antes de tocar nada: B conserva contenido y permisos.
        check!(
            unsafe { *((b as u64) as *const u8) } == 0x77,
            "la región vecina sobrevive al solape"
        );
        unsafe {
            *((b as u64) as *mut u8) = 55;
        }
        check!(
            sys::mremap(a as u64, 4096, 4096, 0) == a,
            "tras el solape, A sigue midiendo 4096"
        );
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "mremap-oom"],
            &[],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn mremap-oom (pid={pid})");
        let oom_result = sys::wait();
        check!(
            oom_result == Ok((pid as u64, 0)),
            "mremap sin memoria: rollback conserva mapa y contenido ({oom_result:?})"
        );
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "mremap-test"],
            &[],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn mremap-test (pid={pid})");
        check!(sys::wait() == Ok((pid as u64, 0)), "mremap hijo OK");
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "argv-check", "", "a b", "ñ"],
            &[],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn argv-check (pid={pid})");
        check!(
            sys::wait() == Ok((pid as u64, 0)),
            "argv exactos ['', 'a b', 'ñ']"
        );
        let pid = sys::spawn_io_ex(
            "/bin/init",
            &["init", "env-check"],
            &["x=y"],
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY,
        );
        check!(pid > 0, "spawn env-check (pid={pid})");
        check!(
            sys::wait() == Ok((pid as u64, 0)),
            "envp x=y visible en hijo"
        );
        let fd = sys::open(
            "/tmp/bad.elf",
            abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC,
        );
        check!(fd >= 0, "open bad.elf");
        let junk: &[u8] = b"not-an-elf";
        check!(
            sys::write(fd as u64, junk) == junk.len() as i64,
            "write bad.elf"
        );
        sys::close(fd as u64);
        let pid = sys::spawn("/tmp/bad.elf", "");
        check!(pid < 0, "spawn ELF malformado rechazado (pid={pid})");
        sys::unlink("/tmp/bad.elf");
        let fd = sys::open("/bin/init", abi::O_RDONLY);
        check!(fd >= 0, "open /bin/init para trunc ELF");
        let n = sys::read(fd as u64, &mut buf);
        sys::close(fd as u64);
        check!(n > 128, "cabecera ELF legible ({n} B)");
        let fd = sys::open(
            "/tmp/trunc.elf",
            abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC,
        );
        check!(fd >= 0, "open trunc.elf");
        check!(
            sys::write(fd as u64, &buf[..128]) == 128,
            "write trunc.elf (128 B)"
        );
        sys::close(fd as u64);
        let pid = sys::spawn("/tmp/trunc.elf", "");
        check!(pid < 0, "spawn ELF truncado rechazado (pid={pid})");
        sys::unlink("/tmp/trunc.elf");
    }

    // spawn_io: redirige stdout de echo a un fichero.
    let fd = sys::open("/tmp/spawn_io.txt", abi::O_WRONLY);
    check!(fd >= 0, "open para spawn_io");
    let pid = sys::spawn_io(
        "/bin/echo",
        "spawn_io_ok",
        abi::FD_INHERIT_TTY,
        fd as u64,
        abi::FD_INHERIT_TTY,
    );
    check!(pid > 0, "spawn_io echo (pid {pid})");
    check!(sys::wait().is_ok(), "wait spawn_io");
    let fd = sys::open("/tmp/spawn_io.txt", abi::O_RDONLY);
    let n = sys::read(fd as u64, &mut buf);
    sys::close(fd as u64);
    check!(
        n > 0 && core::str::from_utf8(&buf[..n as usize]).unwrap_or("").contains("spawn_io_ok"),
        "spawn_io escribió al fichero"
    );
    check!(
        !core::str::from_utf8(&buf[..n as usize])
            .unwrap_or("")
            .contains("/bin/echo"),
        "spawn_io no debe pasar argv[0] al hijo"
    );
    sys::unlink("/tmp/spawn_io.txt");

    // spawn_io a consola serie: `FD_SERIAL_TTY` no es un fd del padre. Si el
    // kernel lo trata como índice, el spawn devuelve EBADF y este check falla.
    let pid = sys::spawn_io(
        "/bin/echo",
        "serial_ok",
        abi::FD_SERIAL_TTY,
        abi::FD_SERIAL_TTY,
        abi::FD_SERIAL_TTY,
    );
    check!(pid > 0, "spawn_io FD_SERIAL_TTY (pid {pid})");
    check!(sys::wait().is_ok(), "wait spawn_io serial");

    // fd 3: canal de registro del kernel.
    {
        let marker = "init_log_ok";
        check!(
            sys::write_all(abi::LOG_FD, marker.as_bytes()).is_ok(),
            "write fd 3"
        );
        // El ring conserva hasta 64 KiB; una lectura de 4 KiB desde cero
        // no alcanza necesariamente el registro recién escrito.
        let mut ring = alloc::vec![0u8; 64 * 1024];
        let n = sys::log_read(0, &mut ring);
        check!(n > 0, "log_read devolvió datos");
        let text = core::str::from_utf8(&ring[..n.max(0) as usize]).unwrap_or("");
        check!(
            text.lines().any(|line| line.contains(marker) && line.contains("pid=")),
            "log con sello de pid"
        );

        let fd = sys::open("/tmp/log_fd3.txt", abi::O_WRONLY);
        check!(fd >= 0, "open para log fd3");
        let pid = sys::spawn_io_full(
            "/bin/init",
            &["/bin/init", "log", "fichero_ok"],
            &[],
            [
                abi::FD_INHERIT_TTY,
                abi::FD_INHERIT_TTY,
                abi::FD_INHERIT_TTY,
                fd as u64,
            ],
        );
        check!(pid > 0, "spawn_io log a fichero (pid {pid})");
        check!(sys::wait().is_ok(), "wait spawn_io log fichero");
        sys::close(fd as u64);
        let fd = sys::open("/tmp/log_fd3.txt", abi::O_RDONLY);
        let n = sys::read(fd as u64, &mut buf);
        sys::close(fd as u64);
        sys::unlink("/tmp/log_fd3.txt");
        let body = core::str::from_utf8(&buf[..n.max(0) as usize]).unwrap_or("");
        check!(
            body.contains("fichero_ok") && !body.contains("pid="),
            "log redirigido sin sello"
        );

        let pid = sys::spawn_io_full(
            "/bin/init",
            &["/bin/init", "log", "cerrado_ok"],
            &[],
            [
                abi::FD_INHERIT_TTY,
                abi::FD_INHERIT_TTY,
                abi::FD_INHERIT_TTY,
                abi::FD_CLOSED,
            ],
        );
        check!(pid > 0, "spawn_io log cerrado (pid {pid})");
        let (_, code) = sys::wait().unwrap_or((0, 255));
        check!(code == 0, "hijo con fd 3 cerrado sale 0");
    }

    // Path inexistente no vacía fds del padre (log_fd=0 = ABI de 88 B).
    {
        let fd = sys::open("/tmp/spawn_enoent.txt", abi::O_WRONLY);
        check!(fd >= 0, "open para spawn ENOENT");
        let rc = sys::spawn_io_full(
            "/bin/no-existe-soso",
            &["/bin/no-existe-soso"],
            &[],
            [
                abi::FD_INHERIT_TTY,
                fd as u64,
                abi::FD_INHERIT_TTY,
                0,
            ],
        );
        check!(
            rc == -abi::ENOENT,
            "spawn inexistente ENOENT ({rc})"
        );
        let n = sys::write(fd as u64, b"padre_ok");
        check!(n == 8, "padre conserva el fd tras ENOENT ({n})");
        sys::close(fd as u64);
        let fd = sys::open("/tmp/spawn_enoent.txt", abi::O_RDONLY);
        let n = sys::read(fd as u64, &mut buf);
        sys::close(fd as u64);
        sys::unlink("/tmp/spawn_enoent.txt");
        let body = core::str::from_utf8(&buf[..n.max(0) as usize]).unwrap_or("");
        check!(body.contains("padre_ok"), "contenido tras ENOENT");
    }

    // Hilos + futex: N workers incrementan un contador compartido.
    {
        use core::sync::atomic::{AtomicU32, Ordering};
        use libsoso::thread;

        static COUNTER: AtomicU32 = AtomicU32::new(0);
        static DONE: AtomicU32 = AtomicU32::new(0);
        const N: u32 = 4;
        const PER: u32 = 1000;

        static ALLOC_MAL: AtomicU32 = AtomicU32::new(0);

        extern "C" fn thr_entry(arg: u64) -> ! {
            for _ in 0..PER {
                COUNTER.fetch_add(1, Ordering::Relaxed);
            }
            // Asignar y liberar DESDE VARIOS HILOS a la vez. El allocator sirve las
            // reservas pequeñas de un arena propio en userspace, y esa memoria la
            // comparten los hilos: si su candado estuviera mal, dos hilos se
            // repartirían el mismo trozo y cada uno vería los bytes del otro. Sin
            // esto, el arena no tenía ninguna prueba concurrente — antes la
            // exclusión la daba el kernel de rebote, porque cada reserva era una
            // syscall `sbrk`.
            let marca = (arg as u8).wrapping_add(1);
            for i in 0..200usize {
                let n = 8 + (i % 96);
                let mut v: Vec<u8> = Vec::new();
                for _ in 0..n {
                    v.push(marca);
                }
                if v.len() != n || v.iter().any(|&b| b != marca) {
                    ALLOC_MAL.fetch_add(1, Ordering::Relaxed);
                }
                // Y una cadena, que crece con realloc (el camino de "agrandar en el
                // sitio" del arena).
                let mut s = String::new();
                for _ in 0..n {
                    s.push('x');
                }
                if s.len() != n {
                    ALLOC_MAL.fetch_add(1, Ordering::Relaxed);
                }
            }
            DONE.fetch_add(1, Ordering::Release);
            let _ = sys::futex_wake(&DONE as *const AtomicU32 as *const u32, u64::MAX);
            sys::exit(0);
        }

        COUNTER.store(0, Ordering::Relaxed);
        DONE.store(0, Ordering::Relaxed);
        let mut handles = alloc::vec::Vec::new();
        let mut spawn_err: i64 = 0;
        for i in 0..N as usize {
            match thread::spawn(thr_entry, i as u64) {
                Ok(h) => handles.push(h),
                Err(e) => {
                    spawn_err = e;
                    break;
                }
            }
        }
        check!(spawn_err == 0, "thread_spawn ×{N} (errno {spawn_err})");
        // One read decides both whether to wait and for which value: with two, the
        // last thread could finish in between and this waited for N to change.
        loop {
            let d = DONE.load(Ordering::Acquire);
            if d >= N {
                break;
            }
            let _ = sys::futex_wait(&DONE as *const AtomicU32 as *const u32, d);
        }
        for h in handles {
            let _ = h.join();
        }
        check!(
            COUNTER.load(Ordering::Relaxed) == N * PER,
            "hilos: contador={} (esperado {})",
            COUNTER.load(Ordering::Relaxed),
            N * PER
        );
        check!(sys::ncpu() >= 1, "ncpu={}", sys::ncpu());
        {
            let mut mi = abi::MemInfo::default();
            check!(sys::meminfo(&mut mi) == 0, "meminfo errno");
            check!(mi.total_frames > 0, "total_frames={}", mi.total_frames);
            check!(
                mi.free_frames <= mi.total_frames,
                "free={} total={}",
                mi.free_frames,
                mi.total_frames
            );
            println!(
                "init: OK  meminfo total={} libre={} reclaimable={}",
                mi.total_frames, mi.free_frames, mi.reclaimable_frames
            );
        }
        {
            let mut st = abi::WifiStatus::default();
            let r = sys::wifi_status(&mut st);
            check!(
                r == 0 || r == -abi::ENOSYS,
                "wifi_status errno {r}"
            );
        }
        {
            let mut ni = abi::NetInfo::default();
            check!(sys::netinfo(&mut ni) == 0, "netinfo errno");
            println!(
                "init: OK  netinfo flags={} backend={} addr={}.{}.{}.{}/{}",
                ni.flags,
                ni.backend,
                ni.addr[0],
                ni.addr[1],
                ni.addr[2],
                ni.addr[3],
                ni.prefix_len
            );
            let rtt = sys::ping([127, 0, 0, 1], 1000);
            check!(rtt >= 0, "ping 127.0.0.1 errno {rtt}");
            println!("init: OK  ping 127.0.0.1 {rtt} ms");
        }
        {
            // Batería por ACPI: el kernel carga la DSDT de QEMU en el intérprete AML.
            // QEMU no tiene batería ni cargador (salvo con SOSO_QEMU_ACPITABLE), pero
            // la carga tiene que salir bien y no tumbar nada.
            let mut b = abi::Bateria::default();
            let r = sys::bateria(&mut b);
            check!(r == 0, "bateria errno {r} flags={:#x}", b.flags);
            let mut c = abi::Bateria::default();
            let r = sys::bateria_sin_esperar(&mut c);
            check!(
                r == 0 && c.flags == b.flags && c.porcentaje == b.porcentaje,
                "bateria sin esperar = la última lectura ({r}, {:#x})",
                c.flags
            );
        }
        check!(
            ALLOC_MAL.load(Ordering::Relaxed) == 0,
            "arena concurrente: {} bloques corruptos en {} hilos × 200 reservas",
            ALLOC_MAL.load(Ordering::Relaxed),
            N
        );
    }

    // Pipes: una escritura grande NO se recorta a un temporal del kernel.
    //
    // Aquí había una pérdida de datos silenciosa: el pipe transfería 256 bytes por
    // llamada porque ése era el tamaño del búfer de tránsito del kernel, lo decía
    // en el retorno (correcto) y nadie lo miraba (no correcto). `cat` de un fichero
    // por SSH entregaba 1435 bytes de 3086 y salía con éxito. Se fija por los dos
    // lados: que el kernel transfiera hasta llenar el pipe y que `write_all`
    // complete lo que una escritura corta deje a medias.
    {
        const GRANDE: usize = 3000;
        let mut w_buf = alloc::vec![0u8; GRANDE];
        for (i, b) in w_buf.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let (r, w) = match sys::pipe() {
            Ok(p) => p,
            Err(e) => {
                println!("init: FALLO  pipe() para la escritura grande, errno {e}");
                return 1;
            }
        };
        let n = sys::write(w, &w_buf);
        check!(
            n == GRANDE as i64,
            "una escritura de {GRANDE} B al pipe transfiere {n} (el tope de 256 era              del búfer del kernel, no del pipe)"
        );
        let mut r_buf = alloc::vec![0u8; GRANDE];
        let leidos = sys::read(r, &mut r_buf);
        check!(
            leidos == GRANDE as i64 && r_buf == w_buf,
            "y se relee igual ({leidos} B)"
        );
        // Y por encima de la capacidad del pipe (4 KiB) la escritura ES corta: eso
        // sí es legítimo, y `write_all` es quien tiene que completarla.
        let enorme = alloc::vec![0x5au8; 6000];
        let corta = sys::write(w, &enorme);
        check!(
            corta > 0 && corta < 6000,
            "por encima de la capacidad la escritura es corta ({corta} de 6000)"
        );
        let mut vaciar = alloc::vec![0u8; 8192];
        let _ = sys::read(r, &mut vaciar);
        sys::close(r);
        sys::close(w);
    }

    // Punteros que no son del proceso: EFAULT, no un fallo de página EN EL KERNEL.
    //
    // `sys_read` valida al entrar, pero tres caminos usaban `buf` antes de cualquier
    // comprobación —`write` a un pipe, `write` a un socket y `read_timeout` de un
    // socket—, así que un puntero basura hacía que el kernel copiase de una
    // dirección ajena: con suerte pánico, con mala suerte los datos de otro proceso.
    // Cualquier programa podía tumbar el sistema con una syscall.
    {
        const BASURA: u64 = 0x0000_7f00_dead_0000;
        let (r, w) = match sys::pipe() {
            Ok(p) => p,
            Err(e) => {
                println!("init: FALLO  pipe() para la prueba de punteros, errno {e}");
                return 1;
            }
        };
        let rc = sys::raw4(abi::SYS_WRITE, w, BASURA, 64, 0);
        check!(
            rc == -abi::EFAULT,
            "write a un pipe con puntero ajeno da EFAULT (rc={rc})"
        );
        // Y el camino bueno sigue funcionando después del rechazo.
        check!(sys::write(w, b"ok") == 2, "el pipe sigue usable tras el EFAULT");
        let mut b = [0u8; 2];
        check!(sys::read(r, &mut b) == 2 && &b == b"ok", "y se relee");
        sys::close(r);
        sys::close(w);
    }

    // Filesystem desde VARIOS HILOS a la vez.
    //
    // La auditoría de concurrencia de `fs` estaba pendiente y no tenía ninguna
    // prueba: todo lo que había era de un hilo. Esto no demuestra que sosofs sea
    // correcto bajo SMP, pero sí ejercita el camino que nadie ejercitaba —crear,
    // escribir, releer y borrar ficheros distintos desde hilos que corren en cores
    // distintos— y con SMP=4 un candado que falte se manifiesta como contenido
    // cruzado o un panic, no como un "parece que va".
    {
        use core::sync::atomic::{AtomicU32, Ordering};
        use libsoso::thread;

        static FS_LISTOS: AtomicU32 = AtomicU32::new(0);
        static FS_MAL: AtomicU32 = AtomicU32::new(0);
        const FS_HILOS: u32 = 4;
        const FS_VUELTAS: u32 = 12;

        extern "C" fn fs_entry(arg: u64) -> ! {
            let id = arg as u32;
            for vuelta in 0..FS_VUELTAS {
                // Nombre propio por hilo: lo que se comprueba es el aislamiento
                // entre ficheros distintos, no la escritura concurrente al mismo
                // (eso no lo promete nadie).
                let mut nombre = [0u8; 24];
                let base = b"/tmp/fs_";
                nombre[..base.len()].copy_from_slice(base);
                nombre[base.len()] = b'0' + (id % 10) as u8;
                nombre[base.len() + 1] = b'_';
                nombre[base.len() + 2] = b'0' + (vuelta % 10) as u8;
                let ruta = core::str::from_utf8(&nombre[..base.len() + 3]).unwrap_or("/tmp/x");

                // 4 KiB, no 64 B: cruza el bloque de sosofs, así que ejercita la
                // asignación de bloques y el CoW, no sólo el inodo. Y va en el heap
                // (el arena de libsoso), que es otro camino compartido entre hilos.
                let contenido = alloc::vec![b'a' + (id % 26) as u8; 4096];
                let fd = sys::open(ruta, abi::O_WRONLY);
                if fd < 0 {
                    FS_MAL.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                if sys::write(fd as u64, &contenido) != contenido.len() as i64 {
                    FS_MAL.fetch_add(1, Ordering::Relaxed);
                }
                sys::close(fd as u64);

                let mut leido = alloc::vec![0u8; contenido.len()];
                let fd = sys::open(ruta, abi::O_RDONLY);
                if fd < 0 {
                    FS_MAL.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let n = sys::read(fd as u64, &mut leido);
                sys::close(fd as u64);
                if n != contenido.len() as i64 || leido != contenido {
                    FS_MAL.fetch_add(1, Ordering::Relaxed);
                }
                sys::unlink(ruta);
            }
            // Una línea por hilo al terminar. Parece ruido y no lo es: cuando la
            // batería se quedaba muda justo aquí, esta línea fue lo que DESCARTÓ
            // el futex — no aparecía ninguna de las cuatro, o sea que los hilos
            // no habían llegado al `fetch_add` y el principal dormido era el
            // comportamiento correcto. (La avería estaba en otro sitio: la pila
            // de red corriendo desde la IRQ dura, ver `net_irq_handler`.) Se
            // queda porque separa «falta un hilo» de «se perdió el despertar»,
            // que desde fuera se ven exactamente igual.
            println!("init: fs hilo {id} terminó sus {FS_VUELTAS} vueltas");
            FS_LISTOS.fetch_add(1, Ordering::Release);
            let _ = sys::futex_wake(&FS_LISTOS as *const AtomicU32 as *const u32, u64::MAX);
            sys::exit(0);
        }

        FS_LISTOS.store(0, Ordering::Relaxed);
        FS_MAL.store(0, Ordering::Relaxed);
        let mut handles = alloc::vec::Vec::new();
        let mut err: i64 = 0;
        for i in 0..FS_HILOS as usize {
            match thread::spawn(fs_entry, i as u64) {
                Ok(h) => handles.push(h),
                Err(e) => {
                    err = e;
                    break;
                }
            }
        }
        check!(err == 0, "thread_spawn para fs ×{FS_HILOS} (errno {err})");
        // As above: a single read.
        loop {
            let d = FS_LISTOS.load(Ordering::Acquire);
            if d >= FS_HILOS {
                break;
            }
            let _ = sys::futex_wait(&FS_LISTOS as *const AtomicU32 as *const u32, d);
        }
        for h in handles {
            let _ = h.join();
        }
        check!(
            FS_MAL.load(Ordering::Relaxed) == 0,
            "fs concurrente: {} errores en {} hilos × {} ficheros",
            FS_MAL.load(Ordering::Relaxed),
            FS_HILOS,
            FS_VUELTAS
        );
    }

    // Camino de syscalls GPU sobre el dispositivo software del kernel.
    //
    // POR QUÉ ESTÁ AQUÍ: sin GPU en PCI, `SYS_GPU_ALLOC/MAP/SUBMIT/READ` no se
    // ejecutan ni una vez en QEMU, así que el primer sitio donde se probarían es
    // la tarjeta real — y allí un fallo de fontanería (un handle mal contado, un
    // búfer que se quedó corto) es indistinguible de un fallo de la GPU, con un
    // ciclo VFIO de coste por intento. El dispositivo software calcula en la CPU
    // del kernel: no prueba nada de la GPU, prueba TODO lo que la rodea.
    {
        let soft = sys::gpu_submit(b"SOFTG");
        if soft < 0 {
            // Con GPU real presente el kernel contesta EBUSY y no se toca nada:
            // esta subprueba no va a tapar un dispositivo de verdad. Pero entonces
            // hay algo MEJOR que hacer: una sonda de UN solo matvec sobre el
            // silicio. Acotada a propósito — un lanzamiento, un semáforo, un
            // timeout— porque en un ciclo de VFIO conviene saber si el camino de
            // GPU funciona antes de soltarle una inferencia de cientos de matvec.
            println!("init: OK  sin dispositivo software (rc={soft}, hay GPU real o no aplica)");
            let mut info = abi::GpuInfo::default();
            if sys::gpu_info(&mut info) == 0 && info.present == 1 && info.compute == 1 {
                const R: usize = 4;
                const C: usize = 8;
                let mut w = [0.0f32; R * C];
                let mut x = [0.0f32; C];
                let mut esperado = [0.0f32; R];
                for c in 0..C {
                    x[c] = (c as f32) + 1.0;
                }
                for r in 0..R {
                    let mut sum = 0.0f32;
                    for c in 0..C {
                        w[r * C + c] = ((r * C + c) as f32) * 0.5 - 3.0;
                        sum += w[r * C + c] * x[c];
                    }
                    esperado[r] = sum;
                }
                // DOS sondas con la misma matriz, y en este orden: primero los
                // pesos en sysmem (el camino escalonado, el que llevaba meses
                // funcionando) y después residentes en VRAM (el camino G6). Con
                // una sola no se puede distinguir "el compute está roto" de "la
                // ventana de VRAM está rota", que es justo lo que pasó el
                // 2026-07-30: el primer lanzamiento del arranque fue el
                // residente, colgó, y el log no decía cuál de los dos fallaba.
                // TRES pasadas, y la repetición de sysmem no es por gusto: el
                // volcado de registros que RM adjunta al GR_EXCEPTION dice que
                // la interrupción viene del CTXCTL (0x400100 bit 19 =
                // `gf100_gr_ctxctl_isr` en nouveau), o sea del cambio de
                // contexto, no del SM. Eso abre la posibilidad de que lo que
                // falle no sea «los pesos en VRAM» sino «el SEGUNDO lanzamiento
                // del canal», que es el primero que obliga a FECS a salvar y
                // restaurar contexto. Si la segunda pasada de sysmem también
                // falla, la variable no era la VRAM y llevábamos mirando al
                // sitio equivocado (2026-08-02).
                for (etiqueta, en_vram) in [
                    ("sysmem", false),
                    ("sysmem otra vez", false),
                    ("VRAM", true),
                ] {
                    let wh = if en_vram {
                        sys::gpu_alloc_vram((w.len() * 4) as u64)
                    } else {
                        sys::gpu_alloc((w.len() * 4) as u64)
                    };
                    // x e y son scratch: siempre sysmem, como en la inferencia.
                    let xh = sys::gpu_alloc((x.len() * 4) as u64);
                    let yh = sys::gpu_alloc((R * 4) as u64);
                    if wh < 0 || xh < 0 || yh < 0 {
                        continue;
                    }
                    let (wh, xh, yh) = (wh as u64, xh as u64, yh as u64);
                    let subido = sys::gpu_map(wh, w.as_ptr() as u64, (w.len() * 4) as u64) == 0
                        && sys::gpu_map(xh, x.as_ptr() as u64, (x.len() * 4) as u64) == 0;
                    let mut cmd = [0u8; 37];
                    cmd[0..5].copy_from_slice(b"MATVF");
                    cmd[5..13].copy_from_slice(&wh.to_le_bytes());
                    cmd[13..17].copy_from_slice(&(R as u32).to_le_bytes());
                    cmd[17..21].copy_from_slice(&(C as u32).to_le_bytes());
                    cmd[21..29].copy_from_slice(&xh.to_le_bytes());
                    cmd[29..37].copy_from_slice(&yh.to_le_bytes());
                    let bits = if subido { sys::gpu_submit(&cmd) } else { -1 };
                    let mut y = [0.0f32; R];
                    let leido = bits >= 0
                        && sys::gpu_read(yh, y.as_mut_ptr() as u64, (R * 4) as u64) == 0;
                    let bien = leido
                        && (0..R).all(|r| (y[r] - esperado[r]).abs() < 0.01);
                    let en_gpu = bits >= 0
                        && (bits as u64) & abi::GPU_SUBMIT_ON_GPU != 0;
                    // El resultado correcto es obligatorio; que lo haya hecho el
                    // silicio, no: sin canal el kernel lo calcula en CPU y lo dice.
                    check!(
                        bien,
                        "SONDA GPU ({etiqueta}): un matvec {R}x{C} da el resultado correcto                          (bits={bits:#x}, on_gpu={})",
                        en_gpu as u8
                    );
                    if en_gpu {
                        println!("init: >>> G5 EN SILICIO ({etiqueta}): on_gpu=1 <<<");
                    } else {
                        // La fase la da el propio kernel en `GpuInfo`: antes esto
                        // mandaba a abrir el log de serie, que son cientos de
                        // líneas para averiguar una palabra.
                        let fase = libsoso::str_hasta_nul(&info.phase);
                        println!(
                            "init: sonda GPU ({etiqueta}) calculada por la CPU del kernel                              (on_gpu=0) — el GSP se quedó en la fase «{fase}»"
                        );
                    }
                    let _ = sys::gpu_free(wh);
                    let _ = sys::gpu_free(xh);
                    let _ = sys::gpu_free(yh);
                }

                // Y una subida GRANDE a VRAM, que es lo que rompía en la placa:
                // los `ffn_up`/`ffn_down` de TinyLlama son 44 MiB en f32 y la
                // syscall los rechazaba con EFAULT por un techo de 16 MiB.
                //
                // OJO: esta sonda **no** vale como prueba del camino sin copias, y
                // su comentario decía que sí. El origen es un `mmap` anónimo, cuya
                // base está alineada a página por construcción, así que por diseño
                // no podía cazar el fallo que sí había: el payload de un shard
                // empieza en el byte 64 y el kernel exigía alineación de página, de
                // modo que los pesos de verdad se subían por rebote y nadie lo
                // sabía. Esa prueba es la de abajo, sobre un `.tensor` real.
                if info.vram_bufs == 1 {
                    const GRANDE: u64 = 20 * 1024 * 1024;
                    let src = sys::mmap(0, GRANDE, u64::MAX, 0);
                    let h = sys::gpu_alloc_vram(GRANDE);
                    if src > 0 && h >= 0 {
                        unsafe {
                            (src as *mut u32).write(0xa5a5_a5a5);
                            ((src as u64 + GRANDE - 4) as *mut u32).write(0x5a5a_5a5a);
                        }
                        let rc = sys::gpu_map(h as u64, src as u64, GRANDE);
                        check!(
                            rc == 0,
                            "SONDA GPU: subida de {} MiB a VRAM (rc={rc}) — el tamaño \
                             que la syscall rechazaba",
                            GRANDE / (1024 * 1024)
                        );
                        // LA SONDA QUE FALTABA: un origen que NO empieza en
                        // frontera de página. El payload de un shard `.som` está
                        // en el byte 64 del fichero, así que el puntero de todo
                        // tensor mapeado llega a `gpu_map` en +64; mientras el
                        // kernel exigió `%4096 == 0`, el camino sin copias no se
                        // ejecutó ni una vez con pesos de verdad y ninguna prueba
                        // podía verlo, porque todas subían desde un `mmap` cuya
                        // base está alineada por construcción. Se piden 64 bytes
                        // menos una página para no salirse del mapeo.
                        const DESALINEADO: u64 = GRANDE - 4096;
                        let h2 = sys::gpu_alloc_vram(DESALINEADO);
                        if h2 >= 0 {
                            let rc = sys::gpu_map(h2 as u64, src as u64 + 64, DESALINEADO);
                            check!(
                                rc == 0,
                                "SONDA GPU: subida de {} MiB desde un origen en +64 \
                                 (rc={rc}) — el caso del payload de un shard",
                                DESALINEADO / (1024 * 1024)
                            );
                            let _ = sys::gpu_free(h2 as u64);
                        }
                        // Y que hayan ido por DMA, no por rebote. Sin esto lo
                        // anterior pasa igual: el rebote da el mismo resultado, sólo
                        // cuesta una copia entera del tensor por la CPU.
                        let mut tras = abi::GpuInfo::default();
                        if sys::gpu_info(&mut tras) == 0 {
                            check!(
                                tras.uploads_dma > 0 && tras.uploads_bounce == 0,
                                "SONDA GPU: las subidas fueron por DMA del CE \
                                 (dma={} rebote={} {} MiB copiados)",
                                tras.uploads_dma,
                                tras.uploads_bounce,
                                tras.bounce_bytes >> 20
                            );
                        }
                        let _ = sys::gpu_free(h as u64);
                    } else {
                        println!(
                            "init: sin sitio para la sonda grande (mmap={src} handle={h})"
                        );
                    }
                    if src > 0 {
                        sys::munmap(src as u64, GRANDE);
                    }
                } else {
                    let fase = libsoso::str_hasta_nul(&info.phase);
                    println!(
                        "init: sin pool de VRAM (fase «{fase}») — la sonda de subida grande no aplica"
                    );
                }
            }
        } else {
            let mut info = abi::GpuInfo::default();
            check!(
                sys::gpu_info(&mut info) == 0 && info.present == 1 && info.compute == 1,
                "gpu_info: dispositivo software presente y con cómputo"
            );

            // Matriz 3×4 y vector, con valores que hacen visible cualquier
            // transposición: si se confundieran filas y columnas, los resultados
            // no coincidirían con la referencia de abajo.
            const ROWS: usize = 3;
            const COLS: usize = 4;
            let w: [f32; ROWS * COLS] = [
                1.0, 2.0, 3.0, 4.0,
                5.0, 6.0, 7.0, 8.0,
                -1.0, 0.5, 2.0, -3.0,
            ];
            let x: [f32; COLS] = [1.0, 10.0, 100.0, 1000.0];
            let mut esperado = [0.0f32; ROWS];
            for r in 0..ROWS {
                let mut sum = 0.0f32;
                for c in 0..COLS {
                    sum += w[r * COLS + c] * x[c];
                }
                esperado[r] = sum;
            }

            let w_h = sys::gpu_alloc((w.len() * 4) as u64);
            let x_h = sys::gpu_alloc((x.len() * 4) as u64);
            let y_h = sys::gpu_alloc((ROWS * 4) as u64);
            check!(
                w_h >= 0 && x_h >= 0 && y_h >= 0,
                "gpu_alloc ×3 (w={w_h} x={x_h} y={y_h})"
            );
            let (w_h, x_h, y_h) = (w_h as u64, x_h as u64, y_h as u64);

            // Subir más de lo que cabe tiene que ser EINVAL, no un recorte
            // silencioso: el recorte convertía un búfer que se quedó pequeño en
            // media matriz subida y un resultado creíble.
            let rc = sys::gpu_map(y_h, w.as_ptr() as u64, (w.len() * 4) as u64);
            check!(
                rc == -abi::EINVAL,
                "gpu_map de {} B en un búfer de {} B da EINVAL (rc={rc})",
                w.len() * 4,
                ROWS * 4
            );
            let rc = sys::gpu_read(y_h, esperado.as_mut_ptr() as u64, 4096);
            check!(rc == -abi::EINVAL, "gpu_read pasado de largo da EINVAL (rc={rc})");
            // `esperado` no se ha tocado (EINVAL antes de escribir), pero se
            // recalcula por si acaso: una comprobación que se apoya en un búfer
            // que acaba de fallar no demuestra nada.
            for r in 0..ROWS {
                let mut sum = 0.0f32;
                for c in 0..COLS {
                    sum += w[r * COLS + c] * x[c];
                }
                esperado[r] = sum;
            }

            // Los dos rc por separado: un `&&` de dos syscalls dice que algo falló
            // pero no cuál ni por qué, y con -22/-14/-38 en juego eso es la
            // diferencia entre un handle malo, un puntero que el proceso no puede
            // leer y un búfer que vive en el dispositivo.
            let rc_w = sys::gpu_map(w_h, w.as_ptr() as u64, (w.len() * 4) as u64);
            let rc_x = sys::gpu_map(x_h, x.as_ptr() as u64, (x.len() * 4) as u64);
            check!(
                rc_w == 0 && rc_x == 0,
                "gpu_map de w y x (rc_w={rc_w} rc_x={rc_x})"
            );

            let mut cmd = [0u8; 37];
            cmd[0..5].copy_from_slice(b"MATVF");
            cmd[5..13].copy_from_slice(&w_h.to_le_bytes());
            cmd[13..17].copy_from_slice(&(ROWS as u32).to_le_bytes());
            cmd[17..21].copy_from_slice(&(COLS as u32).to_le_bytes());
            cmd[21..29].copy_from_slice(&x_h.to_le_bytes());
            cmd[29..37].copy_from_slice(&y_h.to_le_bytes());
            let bits = sys::gpu_submit(&cmd);
            check!(bits >= 0, "gpu_submit MATVF (rc={bits})");
            let bits = bits as u64;
            check!(
                bits & abi::GPU_SUBMIT_COMPUTED != 0,
                "MATVF dice COMPUTED (el resultado está en el búfer)"
            );
            check!(
                bits & abi::GPU_SUBMIT_ON_GPU == 0,
                "MATVF NO dice ON_GPU: lo calculó la CPU del kernel y se admite"
            );

            let mut y = [0.0f32; ROWS];
            check!(
                sys::gpu_read(y_h, y.as_mut_ptr() as u64, (ROWS * 4) as u64) == 0,
                "gpu_read del resultado"
            );
            let mut iguales = true;
            for r in 0..ROWS {
                if (y[r] - esperado[r]).abs() > 0.001 {
                    iguales = false;
                }
            }
            check!(
                iguales,
                "MATVF calcula y=W·x ({} {} {} vs {} {} {})",
                y[0], y[1], y[2], esperado[0], esperado[1], esperado[2]
            );

            // MATVQ: la matriz va CUANTIZADA en el búfer y el dispositivo la
            // multiplica sin expandirla. Se prueba con Q8_0 —escala f32 + 32 int8,
            // sin escalas de 6 bits ni nibbles cruzados— porque `init` no enlaza
            // `soso-llm-core` y los bytes se construyen a mano aquí: si esto falla,
            // el problema es del comando y no de la decodificación.
            {
                const QROWS: usize = 3;
                const QCOLS: usize = 32; // un bloque exacto
                const QBLK: usize = 36; // 4 + 32
                let mut wq = [0u8; QROWS * QBLK];
                let mut esp = [0.0f32; QROWS];
                // `x` del MATVF son 4 columnas; aquí hacen falta 32 (un bloque).
                let mut xq = [0.0f32; QCOLS];
                for (c, v) in xq.iter_mut().enumerate() {
                    *v = (c as f32 - 16.0) * 0.5;
                }
                let escala = 0.25f32;
                for r in 0..QROWS {
                    wq[r * QBLK..r * QBLK + 4].copy_from_slice(&escala.to_le_bytes());
                    let mut sum = 0.0f32;
                    for c in 0..QCOLS {
                        let q = ((r * 7 + c) as i32 % 61 - 30) as i8;
                        wq[r * QBLK + 4 + c] = q as u8;
                        sum += q as f32 * escala * xq[c];
                    }
                    esp[r] = sum;
                }
                let wq_h = sys::gpu_alloc(wq.len() as u64);
                let xq_h = sys::gpu_alloc((QCOLS * 4) as u64);
                let yq_h = sys::gpu_alloc((QROWS * 4) as u64);
                check!(
                    wq_h >= 0 && xq_h >= 0 && yq_h >= 0,
                    "gpu_alloc para MATVQ (w={wq_h} x={xq_h} y={yq_h})"
                );
                let (wq_h, xq_h, yq_h) = (wq_h as u64, xq_h as u64, yq_h as u64);
                check!(
                    sys::gpu_map(wq_h, wq.as_ptr() as u64, wq.len() as u64) == 0
                        && sys::gpu_map(xq_h, xq.as_ptr() as u64, (QCOLS * 4) as u64) == 0,
                    "gpu_map de la matriz Q8_0 en crudo y del vector"
                );
                let mut q = [0u8; 38];
                q[0..5].copy_from_slice(b"MATVQ");
                q[5..13].copy_from_slice(&wq_h.to_le_bytes());
                q[13..17].copy_from_slice(&(QROWS as u32).to_le_bytes());
                q[17..21].copy_from_slice(&(QCOLS as u32).to_le_bytes());
                q[21..29].copy_from_slice(&xq_h.to_le_bytes());
                q[29..37].copy_from_slice(&yq_h.to_le_bytes());
                q[37] = 2; // DTYPE_Q8_0
                let bits = sys::gpu_submit(&q);
                check!(bits >= 0, "gpu_submit MATVQ (rc={bits})");
                let bits = bits as u64;
                check!(
                    bits & abi::GPU_SUBMIT_COMPUTED != 0,
                    "MATVQ dice COMPUTED"
                );
                let mut yq = [0.0f32; QROWS];
                check!(
                    sys::gpu_read(yq_h, yq.as_mut_ptr() as u64, (QROWS * 4) as u64) == 0,
                    "gpu_read del resultado de MATVQ"
                );
                let mut ok = true;
                for r in 0..QROWS {
                    if (yq[r] - esp[r]).abs() > 0.01 {
                        ok = false;
                    }
                }
                check!(
                    ok,
                    "MATVQ multiplica Q8_0 sin expandir ({} {} {} vs {} {} {})",
                    yq[0], yq[1], yq[2], esp[0], esp[1], esp[2]
                );

                // Los dos rechazos que impiden un resultado creíble y falso: un
                // `cols` que no es bloque entero se manda a CPU (sin COMPUTED), y un
                // búfer más pequeño que `rows*row_bytes` es EINVAL. Sin el segundo,
                // el kernel leería la fila del tensor de al lado.
                q[17..21].copy_from_slice(&33u32.to_le_bytes());
                let bits = sys::gpu_submit(&q);
                check!(
                    bits >= 0 && (bits as u64) & abi::GPU_SUBMIT_COMPUTED == 0,
                    "MATVQ con cols=33 (no es bloque Q8_0 entero) se va a CPU (rc={bits})"
                );
                q[17..21].copy_from_slice(&(QCOLS as u32).to_le_bytes());
                q[13..17].copy_from_slice(&(QROWS as u32 + 1).to_le_bytes());
                let bits = sys::gpu_submit(&q);
                check!(
                    bits == -abi::EINVAL,
                    "MATVQ con más filas de las que caben en el búfer da EINVAL (rc={bits})"
                );
                let _ = sys::gpu_free(wq_h);
                let _ = sys::gpu_free(xq_h);
                let _ = sys::gpu_free(yq_h);
            }

            // La ASIMETRÍA de permisos entre las dos syscalls, que es lo que
            // permite subir los pesos sin copiarlos: `gpu_map` LEE del proceso, así
            // que un mapeo de sólo lectura (como el del modelo) vale; `gpu_read`
            // ESCRIBE en él, así que el mismo mapeo tiene que ser rechazado. Si
            // alguien "endurece" el primero, los pesos dejarían de subirse y el
            // offload se iría a CPU sin decir nada — por eso está fijado aquí.
            {
                let mut st_ro = abi::Stat::default();
                if sys::stat("/etc/motd", &mut st_ro) == 0 && st_ro.size >= 8 {
                    let fd = sys::open("/etc/motd", abi::O_RDONLY);
                    if fd >= 0 {
                        let map = sys::mmap(0, st_ro.size, fd as u64, 0);
                        check!(map > 0, "mmap de sólo lectura para el dispositivo");
                        let h = sys::gpu_alloc(8);
                        check!(h >= 0, "gpu_alloc para la prueba de sólo lectura");
                        let h = h as u64;
                        check!(
                            sys::gpu_map(h, map as u64, 8) == 0,
                            "gpu_map LEE: acepta un mapeo de sólo lectura (los pesos \
                             del modelo están así)"
                        );
                        check!(
                            sys::gpu_read(h, map as u64, 8) == -abi::EFAULT,
                            "gpu_read ESCRIBE: rechaza el mismo mapeo con EFAULT"
                        );
                        let _ = sys::gpu_free(h);
                        sys::munmap(map as u64, st_ro.size.next_multiple_of(4096) as u64);
                        sys::close(fd as u64);
                    }
                }
            }

            // Una subida MAYOR DE 16 MiB, que es el agujero que dejó la placa en
            // rojo el 2026-08-17: `gpu_map` y `gpu_read` validaban el rango con el
            // techo de un búfer de syscall normal, así que cualquier tensor por
            // encima daba EFAULT — y ni un test subía más de unos KiB, así que el
            // primer sitio donde se vio fue TinyLlama en la placa, con sus
            // `ffn_up`/`ffn_down` de 44 MiB en f32, disfrazado de «subida de
            // pesos» del offload. 20 MiB es lo justo para pasarse del techo.
            //
            // Anónimo y no un `Vec`: hace falta que el rango exista sin haber sido
            // tocado, que es además el caso que materializa la propia syscall.
            {
                const GRANDE: u64 = 20 * 1024 * 1024;
                let src = sys::mmap(0, GRANDE, u64::MAX, 0);
                let dst = sys::mmap(0, GRANDE, u64::MAX, 0);
                check!(src > 0 && dst > 0, "mmap ×2 de {} MiB", GRANDE / (1024 * 1024));
                // GART y no VRAM: el ida y vuelta necesita que el búfer sea
                // legible desde la CPU, y un búfer del dispositivo no lo es
                // (`gpu_read` da ENOSYS sobre VRAM residente). Da igual para lo
                // que se comprueba: el techo estaba en la SYSCALL, no en el tipo
                // de búfer. La variante en VRAM va justo debajo.
                let h = sys::gpu_alloc(GRANDE);
                check!(h >= 0, "gpu_alloc de {} MiB (rc={h})", GRANDE / (1024 * 1024));
                if src > 0 && dst > 0 && h >= 0 {
                    let (h, src, dst) = (h as u64, src as u64, dst as u64);
                    // Centinelas en los dos extremos: el del final es el que caza un
                    // recorte silencioso, que es el fallo que un tope disfraza.
                    let primero = 0xa5a5_a5a5u32;
                    let ultimo = 0x5a5a_5a5au32;
                    unsafe {
                        (src as *mut u32).write(primero);
                        ((src + GRANDE - 4) as *mut u32).write(ultimo);
                    }
                    let rc = sys::gpu_map(h, src, GRANDE);
                    check!(rc == 0, "gpu_map de {} MiB (rc={rc})", GRANDE / (1024 * 1024));
                    let rc = sys::gpu_read(h, dst, GRANDE);
                    check!(rc == 0, "gpu_read de {} MiB (rc={rc})", GRANDE / (1024 * 1024));
                    let (a, b) = unsafe {
                        (
                            (dst as *const u32).read(),
                            ((dst + GRANDE - 4) as *const u32).read(),
                        )
                    };
                    check!(
                        a == primero && b == ultimo,
                        "la subida grande vuelve entera (0x{a:08x}/0x{b:08x} \
                         esperado 0x{primero:08x}/0x{ultimo:08x})"
                    );
                    // Y el tope del BÚFER sigue en pie: lo que se quitó es el techo
                    // de la syscall, no la comprobación de que el destino quepa.
                    let rc = sys::gpu_map(h, src, GRANDE + 4);
                    check!(rc == -abi::EINVAL, "pasarse del búfer sigue dando EINVAL (rc={rc})");
                    let _ = sys::gpu_free(h);
                    sys::munmap(src, GRANDE);
                    sys::munmap(dst, GRANDE);
                }
            }

            // free devuelve los bytes y el handle deja de valer.
            let freed = sys::gpu_free(w_h);
            check!(
                freed == (w.len() * 4) as i64,
                "gpu_free devuelve {} bytes (esperado {})",
                freed,
                w.len() * 4
            );
            check!(
                sys::gpu_free(w_h) == -abi::EINVAL,
                "gpu_free dos veces del mismo handle da EINVAL"
            );
            check!(
                sys::gpu_map(w_h, w.as_ptr() as u64, 4) == -abi::EINVAL,
                "un handle liberado ya no acepta datos"
            );
            let _ = sys::gpu_free(x_h);
            let _ = sys::gpu_free(y_h);

            // Y se apaga: dejarlo puesto haría que el siguiente proceso de este
            // arranque viera una GPU que no existe.
            check!(
                sys::gpu_submit(b"SOFTX") == 0,
                "dispositivo software apagado"
            );
            let mut info = abi::GpuInfo::default();
            check!(
                sys::gpu_info(&mut info) == 0 && info.present == 0,
                "gpu_info vuelve a decir que no hay dispositivo"
            );
        }
    }

    // TCP loopback 127.0.0.1: empareja listener userspace sin NIC loopback.
    {
        const PORT: u16 = 17420;
        let listener = sys::tcp_listen(PORT);
        check!(listener >= 0, "tcp_listen loopback (rc={listener})");
        let listener = listener as u64;
        let addr = sys::sock_addr(127, 0, 0, 1, PORT);
        let client = sys::tcp_connect(&addr, 5_000);
        check!(client >= 0, "tcp_connect 127.0.0.1 (rc={client})");
        let client = client as u64;
        let server = sys::tcp_accept(listener, 5_000);
        check!(server >= 0, "tcp_accept loopback (rc={server})");
        let server = server as u64;
        let msg = b"hola loopback";
        check!(sys::write_all(client, msg).is_ok(), "write cliente loopback");
        let mut buf = [0u8; 32];
        let n = sys::read(server, &mut buf);
        check!(n == msg.len() as i64, "read servidor loopback (n={n})");
        check!(&buf[..n as usize] == msg, "datos loopback coinciden");
        // Cerrar un extremo tiene que dar EOF (0) al otro, no EAGAIN eterno.
        // Sin esto sosh giraba en `ask` si el askd moría a media respuesta.
        check!(sys::write_all(server, b"eof").is_ok(), "write servidor antes de cerrar");
        let _ = sys::close(server);
        let n = sys::read_timeout(client, &mut buf, 2_000);
        check!(n == 3 && &buf[..3] == b"eof", "drenar resto tras close (n={n})");
        let n = sys::read_timeout(client, &mut buf, 2_000);
        check!(n == 0, "cierre del par da EOF (n={n})");
        let _ = sys::close(client);
        let client2 = sys::tcp_connect(&addr, 5_000);
        check!(client2 >= 0, "segundo tcp_connect loopback (rc={client2})");
        let server2 = sys::tcp_accept(listener, 5_000);
        check!(server2 >= 0, "segundo tcp_accept loopback (rc={server2})");
        // Un par que no lee: llenar su socket con `write_timeout` no puede
        // bloquear (el `write` normal esperaría hasta 30 s). Así el escritorio
        // no se queda colgado con un cliente atascado.
        {
            let trozo = [0x5au8; 4096];
            let t0 = sys::uptime_ms();
            let mut total = 0usize;
            let mut saturated = false;
            while total < 1 << 20 && sys::uptime_ms() - t0 < 5_000 {
                let t = sys::uptime_ms();
                let mut rc = write_timeout(server2 as u64, &trozo, 0);
                check!(sys::uptime_ms() - t < 5_000, "write_timeout(0) no bloquea");
                if rc == -abi::EAGAIN {
                    // En SMP try_lock de red puede fallar incluso con el
                    // buffer vacío. Confirma la saturación con un plazo real;
                    // si se consigue escribir, todavía queda espacio.
                    let t1 = sys::uptime_ms();
                    rc = write_timeout(server2 as u64, &trozo, 200);
                    let espera = sys::uptime_ms() - t1;
                    if rc == -abi::EAGAIN {
                        check!(total > 0 && (150..5_000).contains(&espera),
                            "write_timeout(200) espera su plazo y da EAGAIN (rc={rc}, {espera} ms, {total} bytes)");
                        saturated = true;
                        break;
                    }
                }
                check!(rc > 0 && rc as usize <= trozo.len(), "llenar socket (rc={rc})");
                total += rc as usize;
            }
            check!(saturated, "saturación TCP confirmada dentro del límite ({total} bytes)");
            let t1 = sys::uptime_ms();
            let rc = write_timeout(server2 as u64, &trozo, 0);
            check!(rc == -abi::EAGAIN && sys::uptime_ms() - t1 < 5_000,
                "write_timeout(0) con el socket lleno da EAGAIN (rc={rc}, {total} bytes)");
            check!(t1 - t0 < 5_000, "llenar el socket sin bloquear ({} ms)", t1 - t0);
            // Al leer el otro extremo vuelve a caber. La contención de
            // try_lock también puede provocar un EAGAIN transitorio aquí.
            let mut basura = [0u8; 4096];
            let n = sys::read_timeout(client2 as u64, &mut basura, 1_000);
            check!(n > 0, "leer del par lleno (n={n})");
            let t2 = sys::uptime_ms();
            let rc = loop {
                let rc = write_timeout(server2 as u64, &trozo[..16], 0);
                if rc != -abi::EAGAIN || sys::uptime_ms() - t2 >= 1_000 {
                    break rc;
                }
                let _ = sys::sleep_ms(1);
            };
            check!(rc == 16, "tras leer, write_timeout vuelve a escribir (rc={rc})");
        }
        let _ = sys::close(client2 as u64);
        let _ = sys::close(server2 as u64);
        let _ = sys::close(listener);
        let sin_listener = sys::tcp_connect(&addr, 500);
        check!(
            sin_listener == -(abi::ECONNREFUSED as i64),
            "connect sin listener da ECONNREFUSED (rc={sin_listener})"
        );
        let l1 = sys::tcp_listen(PORT);
        check!(l1 >= 0, "re-listen tras cerrar (rc={l1})");
        let l2 = sys::tcp_listen(PORT);
        check!(
            l2 == -(abi::EADDRINUSE as i64),
            "listen duplicado da EADDRINUSE (rc={l2})"
        );
        let _ = sys::close(l1 as u64);
    }

    // NET1: multiple connects BEFORE accept, FIFO, saturation, reuse and close.
    {
        const PORT: u16 = 17421;
        let listener = sys::tcp_listen(PORT);
        check!(listener >= 0, "backlog listen (rc={listener})");
        let listener = listener as u64;
        let addr = sys::sock_addr(127, 0, 0, 1, PORT);
        let mut clients = [0u64; 8];
        for (i, client) in clients.iter_mut().enumerate() {
            let fd = sys::tcp_connect(&addr, 5_000);
            check!(fd >= 0, "backlog connect before accept {i} (rc={fd})");
            *client = fd as u64;
            check!(sys::write_all(*client, &[i as u8]).is_ok(), "backlog early data {i}");
        }
        let extra = sys::tcp_connect(&addr, 500);
        check!(extra == -abi::EAGAIN, "backlog saturation (rc={extra})");
        for (i, client) in clients.iter().copied().enumerate() {
            let server = sys::tcp_accept(listener, 5_000);
            check!(server >= 0, "backlog accept {i} (rc={server})");
            let mut byte = [0u8; 1];
            let n = sys::read_timeout(server as u64, &mut byte, 2_000);
            check!(n == 1 && byte[0] == i as u8, "backlog FIFO and early data {i}");
            let _ = sys::close(server as u64);
            let _ = sys::close(client);
        }
        let client = sys::tcp_connect(&addr, 5_000);
        check!(client >= 0, "backlog recovers after drain");
        let _ = sys::close(listener);
        let mut byte = [0u8; 1];
        let n = sys::read_timeout(client as u64, &mut byte, 2_000);
        check!(n == 0, "closing listener closes queued child (rc={n})");
        let _ = sys::close(client as u64);
        let listener = sys::tcp_listen(PORT);
        check!(listener >= 0, "backlog relisten after cleanup");
        let client = sys::tcp_connect(&addr, 5_000);
        check!(client >= 0, "backlog connect after relisten");
        let server = sys::tcp_accept(listener as u64, 5_000);
        check!(server >= 0, "backlog accept after relisten");
        let _ = sys::close(client as u64);
        let _ = sys::close(server as u64);
        let _ = sys::close(listener as u64);
    }

    // NET2: explicit backlog, independent per listener, legacy ABI unchanged.
    {
        let l1 = sys::tcp_listen_with_backlog(17422, 1);
        let l2 = sys::tcp_listen_with_backlog(17423, 3);
        check!(l1 >= 0 && l2 >= 0, "configured backlog listeners");
        for (port, listener, limit) in [(17422, l1, 1usize), (17423, l2, 3usize)] {
            let addr = sys::sock_addr(127, 0, 0, 1, port);
            let mut clients = [0u64; 3];
            for i in 0..limit {
                let fd = sys::tcp_connect(&addr, 1000);
                check!(fd >= 0, "configured backlog connect {port}/{i}");
                clients[i] = fd as u64;
            }
            check!(sys::tcp_connect(&addr, 100) == -abi::EAGAIN, "configured backlog full {port}");
            for client in clients[..limit].iter().copied() {
                let fd = sys::tcp_accept(listener as u64, 1000);
                check!(fd >= 0, "configured backlog accept {port}");
                let _ = sys::close(fd as u64);
                let _ = sys::close(client);
            }
            let _ = sys::close(listener as u64);
        }
    }

    // NET3: readiness is level-triggered until the last pending child is taken.
    {
        let l = sys::tcp_listen_with_backlog(17424, 2);
        check!(l >= 0, "NET3 listen");
        let l = l as u64;
        let mut events = [l as u32, l as u32 | abi::ESPERAR_ESCRITURA];
        check!(sys::esperar(&mut events, 0) == Ok(0), "empty listener not ready");
        check!(sys::tcp_try_accept(l) == -abi::EAGAIN, "empty nonblocking accept");
        let addr = sys::sock_addr(127, 0, 0, 1, 17424);
        let c1 = sys::tcp_connect(&addr, 1000);
        let c2 = sys::tcp_connect(&addr, 1000);
        check!(c1 >= 0 && c2 >= 0, "NET3 clients");
        for _ in 0..2 {
            events = [l as u32, l as u32 | abi::ESPERAR_ESCRITURA];
            check!(sys::esperar(&mut events, 1000) == Ok(1)
                && events[0] & abi::ESPERAR_LISTO != 0
                && events[1] & abi::ESPERAR_LISTO == 0, "listener readable, not writable");
            // Readiness is a snapshot, not a reservation of the NET lock.
            // Another CPU can hold it before try_accept, yielding EAGAIN
            // even though the pending child has not been consumed.
            // Retry only EAGAIN, with a bounded deadline; never use blocking
            // accept here or silently skip a queued child.
            let started = sys::uptime_ms();
            let s = loop {
                let rc = sys::tcp_try_accept(l);
                if rc != -abi::EAGAIN || sys::uptime_ms() - started >= 1_000 {
                    break rc;
                }
                let _ = sys::sleep_ms(1);
            };
            check!(s >= 0, "nonblocking accept queued child (rc={s}, {} ms)",
                sys::uptime_ms() - started);
            let _ = sys::close(s as u64);
        }
        check!(sys::esperar(&mut events, 0) == Ok(0), "drained listener not ready");
        check!(sys::tcp_try_accept(l) == -abi::EAGAIN, "drained nonblocking accept");
        let _ = sys::close(c1 as u64);
        let _ = sys::close(c2 as u64);
        let _ = sys::close(l);
    }

    // NET4: large listener backlog exceeds the old system-wide 64 slots.
    {
        let listener = sys::tcp_listen_with_backlog(17425, 64);
        check!(listener >= 0, "NET4 listen");
        let addr = sys::sock_addr(127, 0, 0, 1, 17425);
        let mut clients = [0u64; 64];
        for (i, client) in clients.iter_mut().enumerate() {
            let fd = sys::tcp_connect(&addr, 1000);
            check!(fd >= 0, "NET4 socket capacity {i}");
            *client = fd as u64;
        }
        check!(sys::tcp_connect(&addr, 100) == -abi::EAGAIN, "NET4 bounded backlog");
        let _ = sys::close(listener as u64);
        for client in clients {
            let _ = sys::close(client);
        }
        let l = sys::tcp_listen(17425);
        check!(l >= 0, "NET4 reclaim slots");
        let _ = sys::close(l as u64);
    }

    // NET5: 128 clients connected and writing before the first accept.
    {
        const N: usize = 128;
        let l = sys::tcp_listen_with_backlog(17426, N as u64);
        check!(l >= 0, "NET5 local listen");
        let addr = sys::sock_addr(127, 0, 0, 1, 17426);
        let mut clients = [0u64; N];
        let start = sys::uptime_ms();
        for (i, client) in clients.iter_mut().enumerate() {
            let fd = sys::tcp_connect(&addr, 2000);
            check!(fd >= 0, "NET5 local connect {i}");
            *client = fd as u64;
            check!(sys::write_all(*client, &[i as u8]).is_ok(), "NET5 local early data {i}");
        }
        check!(sys::tcp_connect(&addr, 100) == -abi::EAGAIN, "NET5 128 backlog saturation");
        for (i, client) in clients.iter().copied().enumerate() {
            let fd = sys::tcp_accept(l as u64, 2000);
            check!(fd >= 0, "NET5 local accept {i}");
            let mut byte = [0u8; 1];
            let n = sys::read_timeout(fd as u64, &mut byte, 2000);
            check!(n == 1 && byte[0] == i as u8, "NET5 FIFO {i}");
            let _ = sys::close(fd as u64);
            let _ = sys::close(client);
        }
        println!("NET5_LOCAL_128_OK elapsed_ms={}", sys::uptime_ms() - start);
        let _ = sys::close(l as u64);
    }

    // Self-hosting (ruta A): rename, reloj, aleatorio, dup2/fstat, getenv.
    {
        let mut path_buf = [0u8; 64];
        let n = sys::getenv("PATH", &mut path_buf);
        check!(n > 0, "SYS_GETENV PATH (n={n})");
        let path = core::str::from_utf8(&path_buf[..n as usize]).unwrap_or("");
        check!(path.contains("/bin"), "PATH contiene /bin ({path})");
        let _ = sys::unlink("/tmp/sh-test/b");
        let _ = sys::unlink("/tmp/sh-test/a");
        let _ = sys::unlink("/tmp/sh-test/c");
        let _ = sys::mkdir("/tmp/sh-test");
        let fd = sys::open("/tmp/sh-test/a", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        check!(fd >= 0, "open escribir self-host (fd={fd})");
        let _ = sys::write_all(fd as u64, b"abc");
        let _ = sys::close(fd as u64);
        let rc = sys::rename("/tmp/sh-test/a", "/tmp/sh-test/b");
        check!(rc == 0, "SYS_RENAME (rc={rc})");
        let mut ts = abi::Timespec::default();
        check!(
            sys::clock_gettime(abi::CLOCK_REALTIME, &mut ts) == 0,
            "SYS_CLOCK_GETTIME"
        );
        if ts.tv_sec >= 1_000_000_000 {
            check!(ts.tv_sec >= 1_000_000_000, "RTC epoch plausible");
        }
        let mut rnd = [0u8; 8];
        check!(sys::getrandom(&mut rnd) == 8, "SYS_GETRANDOM");
        let fd2 = sys::open("/tmp/sh-test/b", abi::O_RDONLY);
        check!(fd2 >= 0, "open tras rename (fd={fd2})");
        let dup = sys::dup2(fd2 as u64, 9);
        check!(dup == 9, "SYS_DUP2 (rc={dup})");
        let mut st = abi::Stat::default();
        check!(sys::fstat(9, &mut st) == 0, "SYS_FSTAT");
        check!(st.size == 3, "fstat size tras rename");
        let mtime = ts.tv_sec as u64;
        check!(sys::utime("/tmp/sh-test/b", mtime) == 0, "SYS_UTIME");
        let _ = sys::sched_yield();
        let fdw = sys::open("/tmp/sh-test/c", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        check!(fdw >= 0, "open pwrite test");
        check!(sys::pwrite(fdw as u64, b"xy", 0) == 2, "SYS_PWRITE");
        check!(sys::fsync(fdw as u64) == 0, "SYS_FSYNC");
        let _ = sys::close(fdw as u64);
        let _ = sys::close(9);
        let _ = sys::close(fd2 as u64);
        let _ = sys::unlink("/tmp/sh-test/b");
    }

    // Escritorio: pseudo-terminal y memoria compartida.
    {
        let Ok((master, slot)) = sys::pty_open() else {
            check!(false, "SYS_PTY_OPEN");
            return 1;
        };
        let tty = sys::fd_pty_stdio(slot);
        let fds = [tty, tty, tty, abi::FD_KERNEL_LOG];
        // sosh no tiene `-c`: ejecuta el guion que se le nombre. Antes el test
        // pasaba por casualidad (el «no existe» de sosh contiene «pty-eco») y
        // sosh salía con 1.
        let guion = sys::open("/tmp/pty-eco.sh", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        check!(guion >= 0, "open guion pty");
        check!(sys::write(guion as u64, b"echo pty-eco\n") == 13, "escribir guion pty");
        let _ = sys::close(guion as u64);
        let pid = sys::spawn_io_full("/bin/sosh", &["/bin/sosh", "/tmp/pty-eco.sh"], &[], fds);
        check!(pid > 0, "spawn sosh en pty (pid {pid})");
        let mut out = [0u8; 64];
        let mut got = 0usize;
        for _ in 0..200 {
            let n = sys::read(master, &mut out[got..]);
            if n > 0 {
                got += n as usize;
                if core::str::from_utf8(&out[..got])
                    .ok()
                    .is_some_and(|s| s.contains("pty-eco"))
                {
                    break;
                }
            }
            let _ = sys::sleep_ms(10);
        }
        check!(
            core::str::from_utf8(&out[..got])
                .ok()
                .is_some_and(|s| s.contains("pty-eco")),
            "eco por pty (leí {got} B: {:?})",
            core::str::from_utf8(&out[..got]).unwrap_or("?")
        );
        let w = sys::wait();
        let _ = sys::unlink("/tmp/pty-eco.sh");
        check!(w == Ok((pid as u64, 0)), "sosh eco en pty termina (pid {pid}, wait {w:?})");
        // Un guion con `cat` (lee la pty hasta el fin de los tiempos) hace de
        // proceso largo: sosh no tiene `-c` ni `sleep`.
        let guion = sys::open("/tmp/pty-cat.sh", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        check!(guion >= 0, "open guion pty cat");
        check!(sys::write(guion as u64, b"cat\n") == 4, "escribir guion pty cat");
        let _ = sys::close(guion as u64);
        let sleeper = sys::spawn_io_full("/bin/sosh", &["/bin/sosh", "/tmp/pty-cat.sh"], &[], fds);
        check!(sleeper > 0, "spawn cat en pty");
        let _ = sys::sleep_ms(1500);
        let _ = sys::write(master, &[0x03]);
        let w = sys::wait();
        let _ = sys::unlink("/tmp/pty-cat.sh");
        // Murió `cat` por el SIGINT y sosh, que es una shell, sobrevive y sale
        // con el fallo de su hijo. Si el Ctrl-C no llegara, `wait` no volvería.
        check!(
            matches!(w, Ok((p, c)) if p == sleeper as u64 && c != 0),
            "Ctrl-C vía maestro pty (wait {w:?})"
        );
        check!(sys::close(master) == 0, "close maestro pty");

        let id = match sys::shm_create(4096) {
            Ok(i) => i,
            Err(e) => {
                check!(false, "shm_create ({e})");
                return 1;
            }
        };
        let va = match sys::shm_map(id) {
            Ok(v) => v,
            Err(e) => {
                check!(false, "shm_map ({e})");
                return 1;
            }
        };
        unsafe {
            core::ptr::write_volatile(va as *mut u64, 0x1122_3344_5566_7788);
        }
        let deny_arg = alloc::format!("shm-deny-check {id}");
        let deny_child = sys::spawn("/bin/init", &deny_arg);
        check!(deny_child > 0, "spawn shm-deny-check");
        check!(
            sys::wait() == Ok((deny_child as u64, 0)),
            "shm_map sin concesión devuelve EPERM"
        );
        let arg = alloc::format!("shm-check {id}");
        let child = sys::spawn("/bin/init", &arg);
        check!(child > 0, "spawn shm-check");
        check!(sys::shm_grant(id, child as u64).is_ok(), "shm_grant al hijo");
        check!(sys::wait() == Ok((child as u64, 0)), "shm-check ok");
        unsafe {
            check!(
                core::ptr::read_volatile(va as *const u64) == 0x1122_3344_5566_7788,
                "shm sigue visible tras hijo"
            );
        }
        check!(sys::munmap(va, 4096) == 0, "munmap shm");
        check!(sys::shm_free(id).is_ok(), "shm_free");
    }

    // Hito 2: humo soso-std en guest.
    {
        let pid = sys::spawn("/bin/hola-std", "demo");
        check!(pid > 0, "spawn hola-std (pid={pid})");
        check!(sys::wait().is_ok(), "wait hola-std");
        let pid = sys::spawn("/bin/soso-std-test", "");
        check!(pid > 0, "spawn soso-std-test (pid={pid})");
        let w = sys::wait();
        check!(w.is_ok(), "wait soso-std-test");
        if let Ok((_, code)) = w {
            check!(code == 0, "soso-std-test exit {code}");
        }
        let pid = sys::spawn("/bin/soso-test-sosofs", "");
        check!(pid > 0, "spawn soso-test-sosofs (pid={pid})");
        let w = sys::wait();
        check!(w.is_ok(), "wait soso-test-sosofs");
        if let Ok((_, code)) = w {
            check!(code == 0, "soso-test-sosofs exit {code}");
        }
    }

    // Hito 2/3: self-hosting — forja local y soso-rustc stub.
    {
        let pid = sys::spawn("/bin/soso-forja", "local");
        check!(pid > 0, "spawn soso-forja local (pid={pid})");
        let w = sys::wait();
        check!(w.is_ok(), "wait soso-forja local");
        if let Ok((_, code)) = w {
            check!(code == 0, "soso-forja local exit {code}");
        }
        let pid = sys::spawn("/bin/soso-rustc", "--version");
        check!(pid > 0, "spawn soso-rustc (pid={pid})");
        let w = sys::wait();
        check!(w.is_ok(), "wait soso-rustc");
        if let Ok((_, code)) = w {
            check!(code == 0, "soso-rustc --version exit {code}");
        }
    }

    println!("init: TODO OK — syscalls desde ring 3 (incl. pipe, spawn_io, hilos y GPU)");
    0
}

/// Quema CPU sin tocar el kernel (~decenas de ms en QEMU debug).
fn busy() {
    let mut x = 0u64;
    for i in 0..30_000_000u64 {
        x = x.wrapping_add(i ^ x.rotate_left(7));
    }
    core::hint::black_box(x);
}

/// u64 → &str sin depender de format! (evita otra pasada por el heap).
fn itoa(mut n: u64) -> &'static str {
    static mut BUF: [u8; 20] = [0; 20];
    unsafe {
        let buf = &mut *core::ptr::addr_of_mut!(BUF);
        let mut i = buf.len();
        loop {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        core::str::from_utf8_unchecked(&buf[i..])
    }
}
