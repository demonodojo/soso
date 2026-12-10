//! Prueba guest de socker C1 (`docs/PLAN-CONTENEDORES.md`): vista de PIDs,
//! `ESRCH` al matar un pid del host desde dentro, tope de memoria por
//! `mmap`/`sbrk` y un bucle de CPU que se puede medir.
//!
//! Subcomandos (argv[1]):
//! - `vista`: getpid debe ser 1; `kill(<pid real pasado>, 0)` da ESRCH;
//!   `ps` sólo ve a los suyos; un hijo propio es vista 2 y se recoge.
//! - `mem`: reserva con `mmap` hasta que el kernel diga ENOMEM (con el
//!   tope llega; sin tope no) y toca las páginas para forzarlas.
//! - `cpu <ms>`: bucle ocupado contando vueltas hasta agotar `ms` de
//!   uptime; imprime las vueltas (la cuota adelgaza el contador).
//! - `nieto`: lanza un hijo que duerme 60 s (para `parar` por grupo) y
//!   duerme a su vez; si el nieto muere con el grupo, `socker parar`
//!   deja el árbol entero muerto.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use libsoso::{abi, println, sys};

libsoso::entry!(main);

fn main(args: &[String]) -> u8 {
    libsoso::heap_init();
    let sub = args.first().map(|s| s.as_str()).unwrap_or("");
    match sub {
        "vista" => vista(args.get(1).and_then(|s| s.parse::<i64>().ok())),
        "mem" => mem(),
        "cpu" => cpu(args.get(1).and_then(|s| s.parse::<u64>().ok()).unwrap_or(3000)),
        "nieto" => nieto(),
        "hijo" => 7,
        "duerme" => {
            sys::sleep_ms(60_000);
            0
        }
        "espera" => {
            let seg = args.get(1).and_then(|s| s.parse::<u64>().ok()).unwrap_or(1);
            sys::sleep_ms(seg.saturating_mul(1000));
            0
        }
        otro => {
            println!("socker-prueba: subcomando desconocido «{otro}»");
            2
        }
    }
}

fn vista(pid_host: Option<i64>) -> u8 {
    let mut fallo = 0u8;
    let yo = sys::getpid();
    println!("VISTA getpid={yo}");
    if yo != 1 {
        println!("VISTA_FALLO pid!=1");
        fallo = 1;
    }
    if let Some(ph) = pid_host {
        let r = sys::kill(ph, abi::SIGPROBE);
        println!("VISTA kill-host={r}");
        if r != -abi::ESRCH {
            println!("VISTA_FALLO kill-host!=ESRCH");
            fallo = 1;
        }
    }
    // ps dentro: sólo procesos de este contenedor, con pids de vista.
    let mut buf = [abi::ProcInfo::default(); 64];
    let n = sys::pslist(&mut buf);
    if n < 0 {
        println!("VISTA_FALLO pslist={n}");
        fallo = 1;
    } else {
        for p in &buf[..(n as usize).min(buf.len())] {
            println!("VISTA ps pid={} ppid={} pgid={}", p.pid, p.ppid, p.pgid);
            if p.pid == 0 {
                println!("VISTA_FALLO pid0-en-ps");
                fallo = 1;
            }
        }
    }
    // Un hijo propio: nace con vista 2 (el siguiente libre) y waitpid lo
    // devuelve con esa vista.
    let argv: [&str; 2] = ["/bin/socker-prueba", "hijo"];
    let pid = sys::spawn_io_raiz(argv[0], &argv, &[], [abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_KERNEL_LOG], "", "");
    println!("VISTA spawn-hijo={pid}");
    if pid < 0 {
        println!("VISTA_FALLO spawn-hijo={pid}");
        fallo = 1;
    } else {
        println!("VISTA hijo={pid}");
        match sys::waitpid(pid as i64, 0) {
            Ok(Some((2, abi::WAIT_EXIT, 7))) => println!("VISTA hijo-recogido=7"),
            otro => {
                println!("VISTA_FALLO waitpid-hijo={otro:?}");
                fallo = 1;
            }
        }
    }
    if fallo == 0 {
        println!("VISTA_OK");
    }
    fallo
}

/// Reserva anónima repetida (tocando cada primera página) hasta que el
/// kernel diga ENOMEM. Imprime cuántas reservas entraron; con tope de
/// 24 MiB y reservas de 8 MiB tienen que entrar pocas (la imagen ya ocupa
/// lo suyo), y el sistema sigue vivo porque el proceso sólo recibe el error.
fn mem() -> u8 {
    const RESERVA: u64 = 8 * 1024 * 1024;
    let mut n = 0u32;
    let mut tope_en = false;
    loop {
        let r = sys::mmap(0, RESERVA, u64::MAX, 0);
        if r < 0 {
            println!("MEM enomem-tras={n} err={r}");
            if r == -abi::ENOMEM {
                tope_en = true;
            }
            break;
        }
        // Materializar: tocar **todas** las paginas. La reserva es
        // perezosa y el tope se cobra al mapear de verdad, asi que hay
        // que forzar cada fault.
        let base = r as u64;
        let mut off = 0u64;
        while off < RESERVA {
            unsafe {
                core::ptr::write_volatile((base + off) as *mut u8, 0xAB);
            }
            off += 4096;
        }
        n += 1;
        if n > 256 {
            break;
        }
    }
    // El brk también está topado: pedir 64 MiB de golpe debe dar ENOMEM.
    let antes = sys::sbrk(0);
    let r = sys::sbrk((64 * 1024 * 1024) as i64);
    println!("MEM sbrk-64m={r}");
    let _ = if r >= 0 { sys::sbrk(-((64 * 1024 * 1024) as i64)) } else { r };
    let _ = antes;
    if tope_en {
        println!("MEM_OK");
        0
    } else {
        println!("MEM_FALLO sin-enomem");
        1
    }
}

/// Bucle ocupado durante `ms` de reloj de pared: cuenta vueltas. Con cuota
/// del 50 % el contador tiene que salir claramente menor que sin cuota.
fn cpu(ms: u64) -> u8 {
    let t0 = sys::uptime_ms().max(0) as u64;
    let mut vueltas: u64 = 0;
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    loop {
        for _ in 0..4096 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            x ^= x >> 29;
        }
        vueltas += 1;
        if (vueltas & 0x3f) == 0 && (sys::uptime_ms().max(0) as u64).saturating_sub(t0) >= ms {
            break;
        }
    }
    println!("CPU vueltas={vueltas} x={x}");
    0
}

/// Duerme 60 s tras lanzar un hijo que también duerme: `socker parar` debe
/// matar al grupo entero (padre e hijo), no sólo a este proceso.
fn nieto() -> u8 {
    let argv: [&str; 2] = ["/bin/socker-prueba", "duerme"];
    let pid = sys::spawn_io_raiz(argv[0], &argv, &[], [abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_KERNEL_LOG], "", "");
    println!("NIETO hijo={pid}");
    if pid < 0 {
        return 1;
    }
    sys::sleep_ms(60_000);
    0
}
