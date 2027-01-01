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
//! - `red`: bucle local propio del contenedor (C3). Escucha en 18500,
//!   conecta consigo mismo y hace eco; el mismo puerto en otro contenedor
//!   (o en el host) es otro 127.0.0.1: re-listen dentro da `EADDRINUSE` y
//!   conectar a un puerto que sólo escucha el host da `ECONNREFUSED`.
//! - `red-escucha <puerto> <seg>`: escucha y duerme (para que otro
//!   contenedor, o el host, intente conectar al mismo puerto).
//! - `red-conecta <puerto>`: conecta a 127.0.0.1:puerto; marca
//!   `REDCONECTA_RECHAZADO` si da `ECONNREFUSED`.
//! - `redext`: IP propia del contenedor (C5). `netinfo` debe dar la IP
//!   del manifiesto; escucha en 18501, acepta una conexión por ella y
//!   hace eco (`REDEXT_OK`).
//! - `redext-conecta <a.b.c.d>`: conecta a a.b.c.d:18501; marca
//!   `REDEXTCONECTA_OK host=…` al conectar (y cierra) o
//!   `REDEXTCONECTA_RECHAZADO` si da `ECONNREFUSED`.
//! - `redext-escucha <seg>`: escucha en 18501 sin aceptar y duerme
//!   (para que otro contenedor conecte por la IP alias).
//! - `emite`: escribe dos líneas separadas por una espera; sirve para
//!   comprobar `socker logs -f` en vivo (la segunda llega sin cerrar el
//!   log, y `logs -f` termina cuando este proceso muere).
//! - `capas`: prueba C2 dentro del contenedor con imagen. Lee
//!   `/base.txt` (de la capa), escribe `editado` encima (copy-up), borra
//!   `/borrable.txt` (whiteout) y lista `/`. El llamante comprueba desde
//!   fuera que la capa y el host quedan intactos y que la capa de
//!   escritura es pequeña.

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
        "privada" => privada(args.get(1)),
        "sin-pendientes" => {
            let fd = sys::tcp_listen(18501);
            if fd < 0 {return 1;}
            let rc = sys::tcp_accept(fd as u64, 250);
            let _ = sys::close(fd as u64);
            if rc != -abi::EAGAIN {return 1;}
            println!("COLA_TCP_LIMPIA");
            0
        }
        "v12-read" => v12_read(),
        "v12-exec" => v12_exec(),
        "v12-mmap" => v12_mmap(),
        "v12-append" => v12_append(),
        "v12-paths" => v12_paths(),
        "v12-mutations" => v12_mutations(),
        "v12-root" => v12_root(),
        "v12-candidate-credentials" => v12_candidate_credentials(),
        "v12-candidate-desktop-reuse" => v12_candidate_desktop_reuse(),
        "v12-candidate-models" => v12_candidate_models(false, None),
        "v12-candidate-models-shared" => v12_candidate_models(true, None),
        "v12-candidate-models-linux" => v12_candidate_models_linux(),
        "v12-candidate-native-apps" => v12_candidate_native_apps(),
        "v12-candidate-tls" => v12_candidate_tls(),
        "v12-candidate-models-stream" => match args.get(1).and_then(|s| s.parse::<u64>().ok()) {
            Some(mib @ 1..=4096) => v12_candidate_models(false, Some(mib)),
            _ => 1,
        },
        "v12-candidate-models-concurrent" => v12_candidate_models_concurrent(),
        "v12-root-write" => v12_root_write(),
        "v12-root-crash" => v12_root_crash(),
        "v12-root-namespace" => v12_root_namespace(),
        "v12-root-overlay" => v12_root_overlay(),
        "v12-overlay-guest" => v12_overlay_guest(),
        "v12-socker-dentro" => v12_socker_dentro(),
        "v12-socker-servicio" => v12_socker_servicio(),
        "v12-namespace-rw" => v12_namespace_guest(false),
        "v12-namespace-ro" => v12_namespace_guest(true),
        "v12-namespace-path-leaf" => 0,
        "v12-namespace-hold" => {
            // The parent releases this process only after checking that
            // concurrent namespace admission and topology changes fail.
            for _ in 0..6000 {
                let fd=sys::open("/release",abi::O_RDONLY);
                if fd>=0 {
                    return if sys::close(fd as u64)==0 {0} else {1};
                }
                sys::sleep_ms(10);
            }
            1
        },
        "v12-namespace-quota" => v12_namespace_quota(),
        "v12-namespace-quota-child" => {
            let fd=sys::open("/quota-file",abi::O_WRONLY | abi::O_APPEND);
            if fd<0 {1} else {
                let n=sys::raw4(abi::SYS_WRITE,fd as u64,b"x".as_ptr() as u64,1,0);
                if n == -abi::ENOSPC && sys::close(fd as u64)==0 {0} else {1}
            }
        },
        "v12-namespace-stdio" => {
            let mut buf=[0;6];
            if sys::read(0,&mut buf)==6 && &buf==b"inside" {0} else {1}
        },
        "logs-mixed" => {
            println!("LOG_MIXED_STDOUT");
            if sys::write_all(2, b"LOG_MIXED_STDERR\n").is_err() { return 1; }
            sys::sleep_ms(250);
            println!("LOG_MIXED_DONE");
            0
        }
        "identidad" => {
            println!("IDENTIDAD pid={}", sys::getpid());
            0
        }
        "seguridad-syscalls" => seguridad_syscalls(),
        "seguridad-cap-drop" => seguridad_cap_drop(),
        "seguridad-cap-revoke-child" => {
            let deadline = sys::uptime_ms().saturating_add(5_000);
            loop {
                let rc = sys::raw4(abi::SYS_LOG_READ, 0, 0, 0, 0);
                if rc == -abi::EPERM {
                    return if sys::raw4(abi::SYS_CAP_REVOKE_CHILD, 0, abi::CAP_LOG_READ, 0, 0) == -abi::EPERM { 7 } else { 1 };
                }
                if rc != 0 || sys::uptime_ms() >= deadline { return 1; }
                sys::sleep_ms(1);
            }
        },
        "seguridad-cap-drop-child" => {
            let Some(parent) = args.get(1).and_then(|s| s.parse::<i64>().ok()) else { return 1; };
            if sys::raw4(abi::SYS_LOG_READ, 0, 0, 0, 0) == -abi::EPERM
                && sys::kill(parent, abi::SIGPROBE) == -abi::EPERM
                && sys::kill(sys::getpid() as i64, abi::SIGPROBE) >= 0 { 7 } else { 1 }
        },
        "seguridad-cap-hijo" => {
            // Inherits the parent's network-admission restriction.
            if sys::raw4(abi::SYS_TCP_LISTEN, 18588, 0, 0, 0) != -abi::EPERM
                || sys::raw4(abi::SYS_RESTRICT_SYSCALLS, 0, 0, 0, 0) != 0
                || sys::raw4(abi::SYS_TCP_LISTEN, 18588, 0, 0, 0) != -abi::EPERM { return 1; }
            for nr in [abi::SYS_HALT, abi::SYS_DISK_READ, abi::SYS_DISK_WRITE, abi::SYS_NETCFG, abi::SYS_UPD_WRITE, abi::SYS_LOG_READ, abi::SYS_GPU_INFO] {
                if sys::raw4(nr, 0, 0, 0, 0) != -abi::EPERM { return 1; }
            }
            7
        },
        "seguridad-raiz" => seguridad_raiz(),
        "seguridad-enlaces" => seguridad_enlaces(),
        "compose-stale-state" => compose_stale_state(),
        "compose-exports" => {
            if compose_ro_guest(true) != 0 { return 1; }
            for path in ["/run/secrets/token", "/settings"] {
                let fd = sys::open(path, abi::O_RDONLY);
                let mut buf = [0; 8];
                if fd < 0 || sys::read(fd as u64, &mut buf) != 5 || &buf[..5] != b"safe\n"
                    || sys::close(fd as u64) < 0
                    || sys::open(path, abi::O_WRONLY | abi::O_TRUNC) != -abi::EROFS
                    || sys::unlink(path) != -abi::EROFS { return 1; }
            }
            if sys::open("/run/secrets/other", abi::O_RDONLY) >= 0 { return 1; }
            println!("COMPOSE_EXPORTS_OK");
            0
        }
        "v12-exports" => {
            // Compose config/secret on v12: one host file each, read-only.
            for path in ["/run/secrets/token", "/settings"] {
                let fd = sys::open(path, abi::O_RDONLY);
                let mut buf = [0; 8];
                if fd < 0 || sys::read(fd as u64, &mut buf) != 5 || &buf[..5] != b"safe\n"
                    || sys::close(fd as u64) < 0 { println!("V12_EXPORTS_FAIL read {path}"); return 1; }
                for flags in [abi::O_WRONLY, abi::O_WRONLY | abi::O_TRUNC, abi::O_RDWR] {
                    let rc = sys::open(path, flags);
                    if rc != -abi::EACCES && rc != -abi::EROFS {
                        println!("V12_EXPORTS_FAIL write {path} {rc}"); return 1;
                    }
                }
                if sys::unlink(path) >= 0 || sys::rename(path, "/moved") >= 0 {
                    println!("V12_EXPORTS_FAIL remove {path}"); return 1;
                }
            }
            for path in ["/run/secrets/other", "/run/secrets/token/../other", "/var/socker-projects"] {
                if sys::open(path, abi::O_RDONLY) >= 0 { println!("V12_EXPORTS_FAIL {path}"); return 1; }
            }
            println!("V12_EXPORTS_OK");
            0
        }
        "compose-ro-host" => compose_ro_host(),
        "compose-ro-guest" => compose_ro_guest(true),
        "compose-ro-cli" => {
            let rc = compose_ro_guest(true);
            if rc == 0 { println!("COMPOSE_RO_CLI_OK"); }
            rc
        },
        "compose-ro-child" => compose_ro_guest(false),
        "seguridad-procesos" => seguridad_procesos(),
        "seguridad-shm" => seguridad_shm(),
        "seguridad-red" => seguridad_red(args.get(1)),
        "seguridad-cuota" => seguridad_cuota(),
        "seguridad-dispositivos" => seguridad_dispositivos(),
        "seguridad-fuzz" => seguridad_fuzz(args.get(1)),
        "seguridad-smp" => seguridad_smp(args.get(1)),
        "seguridad-integral-a" => seguridad_integral_a(),
        "seguridad-integral-b" => seguridad_integral_b(args.get(1)),
        "seguridad-log-hijo" => {
            let denied = sys::raw4(abi::SYS_WRITE, 3, 0, 0, 0) == -abi::EPERM
                && sys::raw4(abi::SYS_DUP, 3, 0, 0, 0) == -abi::EPERM
                && sys::raw4(abi::SYS_DUP2, 3, 1, 0, 0) == -abi::EPERM
                && sys::raw4(abi::SYS_DUP2, 3, 3, 0, 0) == -abi::EPERM;
            if denied { 7 } else { 1 }
        },
        "seguridad-cuota-hijo" => if sys::sbrk(16 * 1024 * 1024) == -abi::ENOMEM { 7 } else { 1 },
        "vista" => vista(args.get(1).and_then(|s| s.parse::<i64>().ok())),
        "mem" => mem(),
        "cpu" => cpu(args.get(1).and_then(|s| s.parse::<u64>().ok()).unwrap_or(3000)),
        "nieto" => nieto(),
        "capas" => capas(),
        "disco" => disco(),
        "emite" => emite(),
        "red" => red(),
        "red-escucha" => red_escucha(args.get(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(18500), args.get(2).and_then(|s| s.parse::<u64>().ok()).unwrap_or(10)),
        "red-conecta" => red_conecta(args.get(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(18500)),
        "redext" => redext(),
        "redext-escucha" => redext_escucha(args.get(1).and_then(|s| s.parse::<u64>().ok()).unwrap_or(60)),
        "redext-conecta" => redext_conecta(args.get(1)),
        "redext-nombre" => redext_nombre(args.get(1)),
        "red-huerfano" => red_huerfano(args.get(1)),
        "alias-retirado" => alias_retirado(args.get(1)),
        "tcp-externo" => tcp_externo(args.get(1).and_then(|s| s.parse().ok())),
        "udp-propia" => udp_propia(args.get(1).and_then(|s| s.parse().ok())),
        "udp-bind-check" => udp_bind_check(args.get(1).and_then(|s| s.parse().ok()), args.get(2).is_some_and(|s| s == "busy")),
        "udp-escucha-propia" => udp_escucha_propia(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(15)),
        "env" => env_prueba(args.get(1).map(|s| s.as_str()).unwrap_or("")),
        "redpropia" => redpropia(),
        "conecta-propia" => conecta_propia(args.get(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(18502)),
        "conecta-host" => conecta_host(args.get(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(18601), false),
        "conecta-host-rechaza" => conecta_host(args.get(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(18502), true),
        "resuelve" => resuelve(args.get(1)),
        "resuelve-replicas" => {
            if args.len() != 4 { return 2; }
            let mut a = [0u8; 4];
            let mut b = [0u8; 4];
            if sys::dns_resolve(&args[2], &mut a).is_err() || sys::dns_resolve(&args[3], &mut b).is_err()
                || a == b || a == [0; 4] || b == [0; 4] { return 1; }
            let mut vistos = [false; 2];
            for _ in 0..8 {
                let mut ip = [0u8; 4];
                if sys::dns_resolve(&args[1], &mut ip).is_err() { return 1; }
                if ip == a { vistos[0] = true; }
                else if ip == b { vistos[1] = true; }
                else { return 1; }
            }
            if vistos == [true, true] { println!("SCALE_DNS_OK"); 0 } else { 1 }
        }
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

fn capas() -> u8 {
    let mut fallo = 0u8;
    let leer = |ruta: &str| -> String {
        let fd = sys::open(ruta, abi::O_RDONLY);
        if fd < 0 {
            return alloc::format!("ERR{fd}");
        }
        let mut out = String::new();
        let mut buf = [0u8; 256];
        loop {
            let n = sys::read(fd as u64, &mut buf);
            if n <= 0 {
                break;
            }
            out.push_str(core::str::from_utf8(&buf[..n as usize]).unwrap_or(""));
        }
        let _ = sys::close(fd as u64);
        out
    };
    println!("CAPAS base={}", leer("/base.txt"));
    println!("CAPAS bin-sosh-existe={}", {
        let mut st = abi::Stat::default();
        if sys::stat("/bin/sosh", &mut st) >= 0 { 1 } else { 0 }
    });
    // Copy-up: escribir /base.txt crea la copia en la capa de escritura.
    let fd = sys::open("/base.txt", abi::O_WRONLY | abi::O_TRUNC);
    if fd < 0 {
        println!("CAPAS_FALLO abrir-base={fd}");
        fallo = 1;
    } else {
        let _ = sys::write_all(fd as u64, b"editado\n");
        let _ = sys::close(fd as u64);
        println!("CAPAS tras-copyup={}", leer("/base.txt"));
    }
    // Whiteout: borrar un fichero que solo vive en la capa.
    let r = sys::unlink("/borrable.txt");
    println!("CAPAS rm-borrable={r}");
    let mut st = abi::Stat::default();
    let r2 = sys::stat("/borrable.txt", &mut st);
    println!("CAPAS stat-borrable={r2}");
    if r2 >= 0 {
        println!("CAPAS_FALLO borrable-visible");
        fallo = 1;
    }
    // Listado fusionado: sin .socker-ocultos ni borrable.txt.
    let fd = sys::open("/", abi::O_RDONLY);
    let mut vistos_ocultos = false;
    let mut vistos_borrable = false;
    if fd >= 0 {
        let mut ents = [abi::Dirent::default(); 32];
        loop {
            let n = sys::getdents(fd as u64, &mut ents);
            if n <= 0 { break; }
            let cuantas = (n as usize / abi::DIRENT_SIZE).min(ents.len());
            for e in &ents[..cuantas] {
                let nombre = libsoso::str_hasta_nul(e.name_bytes());
                if nombre == ".socker-ocultos" { vistos_ocultos = true; }
                if nombre == "borrable.txt" { vistos_borrable = true; }
            }
        }
        let _ = sys::close(fd as u64);
    }
    println!("CAPAS ls-ocultos={vistos_ocultos} borrable={vistos_borrable}");
    if vistos_ocultos || vistos_borrable {
        println!("CAPAS_FALLO listado");
        fallo = 1;
    }
    if fallo == 0 { println!("CAPAS_OK"); }
    fallo
}

/// Cuota de disco (C4): escribe en bloques hasta que el kernel responde
/// `ENOSPC`. Con la cuota de 1 MiB del paso guest, el corte llega muy por
/// debajo del tope de seguridad; sin cuota, el bucle llenaría el volumen y
/// el paso tardaría minutos, así que el tope es sólo de seguridad.
fn disco() -> u8 {
    const BLOQUE: usize = 64 * 1024;
    const MAXIMO: u64 = 64 * 1024 * 1024;
    let fd = sys::open("/relleno", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 {
        println!("DISCO_FALLO abrir={fd}");
        return 1;
    }
    let fd = fd as u64;
    // The guest configures 1 MiB. Positioned growth must observe that limit
    // just like sequential writes, even when other CPUs use PROCS.
    let growth = sys::raw4(abi::SYS_FTRUNCATE, fd, 2 * 1024 * 1024, 0, 0);
    if growth != -abi::ENOSPC {
        println!("DISCO_FALLO ftruncate={growth}");
        let _ = sys::close(fd);
        return 1;
    }
    let ceros = [0u8; BLOQUE];
    let mut escrito: u64 = 0;
    let fallo: Option<i64> = loop {
        match sys::write_all(fd, &ceros) {
            Ok(()) => {
                escrito += BLOQUE as u64;
                if escrito >= MAXIMO {
                    println!("DISCO_FALLO sin-enospc escrito={escrito}");
                    let _ = sys::close(fd);
                    return 1;
                }
            }
            Err(e) => break Some(e),
        }
    };
    let _ = sys::close(fd);
    println!("DISCO escrito={escrito} err={}", fallo.unwrap_or(0));
    if fallo == Some(-(abi::ENOSPC as i64)) {
        println!("DISCO_OK");
        0
    } else {
        println!("DISCO_FALLO err={:?}", fallo.unwrap());
        1
    }
}

/// Bucle local (C3): el 127.0.0.1 es del contenedor. Mismo puerto que el
/// host, sin verse: el `listen` propio no estorba al del host y un
/// `connect` aquí no alcanza al listener del host.
fn red() -> u8 {
    const PUERTO: u16 = 18500;
    let mut fallo = 0u8;
    let escucha = sys::tcp_listen(PUERTO);
    println!("RED listen={escucha}");
    if escucha < 0 {
        println!("RED_FALLO listen={escucha}");
        return 1;
    }
    let escucha = escucha as u64;
    // Re-escuchar el mismo puerto dentro del mismo contenedor: en uso.
    let otra = sys::tcp_listen(PUERTO);
    println!("RED relisten={otra}");
    if otra != -(abi::EADDRINUSE as i64) {
        println!("RED_FALLO relisten={otra}");
        fallo = 1;
    }
    let addr = sys::sock_addr(127, 0, 0, 1, PUERTO);
    let cli = sys::tcp_connect(&addr, 5_000);
    println!("RED connect={cli}");
    if cli < 0 {
        println!("RED_FALLO connect={cli}");
        return 1;
    }
    let cli = cli as u64;
    let ser = sys::tcp_accept(escucha, 5_000);
    println!("RED accept={ser}");
    if ser < 0 {
        println!("RED_FALLO accept={ser}");
        return 1;
    }
    let ser = ser as u64;
    let _ = sys::write_all(cli, b"hola-red");
    let mut buf = [0u8; 32];
    let n = sys::read_timeout(ser, &mut buf, 5_000);
    println!("RED echo-n={n}");
    if n != 8 || &buf[..8] != b"hola-red" {
        println!("RED_FALLO eco");
        fallo = 1;
    }
    let _ = sys::close(cli);
    let _ = sys::close(ser);
    let _ = sys::close(escucha);
    // Sin listener propio ya: conectar debe dar ECONNREFUSED (y no caer en
    // el listener del host, que escucha el mismo puerto en el suyo).
    let sin = sys::tcp_connect(&addr, 500);
    println!("RED sin-listener={sin}");
    if sin != -(abi::ECONNREFUSED as i64) {
        println!("RED_FALLO sin-listener={sin}");
        fallo = 1;
    }
    if fallo == 0 {
        println!("RED_OK");
    }
    fallo
}

/// Escucha sin aceptar nada y duerme: el bucle local de otro contenedor
/// (o el del host) no debe alcanzarla aunque sea el mismo puerto.
fn red_escucha(puerto: u16, seg: u64) -> u8 {
    let escucha = sys::tcp_listen(puerto);
    if escucha < 0 {
        println!("REDESCUCHA_FALLO listen={escucha} puerto={puerto}");
        return 1;
    }
    println!("REDESCUCHA_OK puerto={puerto}");
    sys::sleep_ms(seg.saturating_mul(1000));
    let _ = sys::close(escucha as u64);
    println!("REDESCUCHA_FIN puerto={puerto}");
    0
}

/// Conecta a 127.0.0.1:puerto desde este bucle local: si sólo escucha otro
/// contenedor (o el host), debe dar `ECONNREFUSED`, no conectar.
fn red_conecta(puerto: u16) -> u8 {
    let addr = sys::sock_addr(127, 0, 0, 1, puerto);
    let rc = sys::tcp_connect(&addr, 1000);
    println!("REDCONECTA puerto={puerto} rc={rc}");
    if rc == -(abi::ECONNREFUSED as i64) {
        println!("REDCONECTA_RECHAZADO puerto={puerto}");
        0
    } else {
        if rc >= 0 { let _ = sys::close(rc as u64); }
        println!("REDCONECTA_FALLO puerto={puerto} rc={rc}");
        1
    }
}

fn privada(arg: Option<&String>) -> u8 {
    let Some(ip) = arg.and_then(|s| parse_ipv4(s)) else {
        return 1;
    };
    let destino = abi::SockAddr {
        addr: ip,
        port: 18501,
        _pad: 0,
    };
    let tcp = sys::tcp_connect(&destino, 1000);
    if tcp >= 0 {
        let _ = sys::close(tcp as u64);
    }
    let local = sys::sock_addr(0, 0, 0, 0, 18509);
    let fd = sys::raw4(abi::SYS_UDP_BIND, &local as *const _ as u64, 0, 0, 0);
    if fd < 0 {
        return 1;
    }
    let udp = sys::raw4(
        abi::SYS_UDP_SEND_TO,
        fd as u64,
        b"a".as_ptr() as u64,
        1,
        &destino as *const _ as u64,
    );
    let _ = sys::close(fd as u64);
    if tcp == -abi::ENETUNREACH && udp == -abi::ENETUNREACH {
        println!("PRIVADA_AISLADA");
    } else if tcp >= 0 {
        println!("PRIVADA_VISIBLE");
    } else {
        println!("PRIVADA_FALLO tcp={tcp} udp={udp}");
        return 1;
    }
    0
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut ip = [0u8; 4];
    let mut it = s.split('.');
    for slot in ip.iter_mut() {
        *slot = it.next()?.parse().ok()?;
    }
    if it.next().is_some() {
        return None;
    }
    Some(ip)
}

/// IP propia (C5): `netinfo` debe enseñar la del contenedor, no la del
/// host; y el `listen` va a esa dirección, con eco por ella. El otro
/// extremo (el host o el otro contenedor) conecta desde fuera.
fn redext() -> u8 {
    const PUERTO: u16 = 18501;
    let mut fallo = 0u8;
    let mut info = abi::NetInfo::default();
    let rc = sys::netinfo(&mut info);
    println!("REDEXT netinfo-rc={rc} addr={}.{}.{}.{}", info.addr[0], info.addr[1], info.addr[2], info.addr[3]);
    if rc < 0 || info.addr == [0; 4] || info.addr[0] == 127 {
        println!("REDEXT_FALLO netinfo addr={:?}", info.addr);
        return 1;
    }
    let escucha = sys::tcp_listen(PUERTO);
    println!("REDEXT listen={escucha}");
    if escucha < 0 {
        println!("REDEXT_FALLO listen={escucha}");
        return 1;
    }
    let escucha = escucha as u64;
    let ser = sys::tcp_accept(escucha, 20_000);
    println!("REDEXT accept={ser}");
    if ser < 0 {
        println!("REDEXT_FALLO accept={ser}");
        return 1;
    }
    let ser = ser as u64;
    let mut buf = [0u8; 32];
    let n = sys::read_timeout(ser, &mut buf, 5_000);
    println!("REDEXT eco-n={n}");
    if n <= 0 {
        println!("REDEXT_FALLO eco");
        fallo = 1;
    } else {
        let _ = sys::write_all(ser, &buf[..n as usize]);
    }
    let _ = sys::close(ser);
    let _ = sys::close(escucha);
    if fallo == 0 {
        println!("REDEXT_OK");
    }
    fallo
}

/// Escucha en la IP propia sin aceptar y duerme: deja el puerto ocupado
/// en esa dirección para que otro contenedor pruebe el suyo.
fn redext_escucha(seg: u64) -> u8 {
    const PUERTO: u16 = 18501;
    let escucha = sys::tcp_listen(PUERTO);
    if escucha < 0 {
        println!("REDEXTESCUCHA_FALLO listen={escucha}");
        return 1;
    }
    println!("REDEXTESCUCHA_OK");
    sys::sleep_ms(seg.saturating_mul(1000));
    let _ = sys::close(escucha as u64);
    0
}

/// Conecta a `ip:18501` (la IP alias de un contenedor, o la del host):
/// marca el resultado; al conectar manda un «ping» y lee el eco.
fn redext_conecta(arg: Option<&String>) -> u8 {
    const PUERTO: u16 = 18501;
    let Some(ip) = arg.and_then(|s| parse_ipv4(s)) else {
        println!("REDEXTCONECTA_FALLO sin-ip");
        return 1;
    };
    let addr = sys::sock_addr(ip[0], ip[1], ip[2], ip[3], PUERTO);
    let rc = sys::tcp_connect(&addr, 5_000);
    println!("REDEXTCONECTA rc={rc} a={}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
    if rc == -(abi::ECONNREFUSED as i64) {
        println!("REDEXTCONECTA_RECHAZADO");
        return 0;
    }
    if rc < 0 {
        println!("REDEXTCONECTA_FALLO rc={rc}");
        return 1;
    }
    let cli = rc as u64;
    let _ = sys::write_all(cli, b"ping");
    let mut buf = [0u8; 32];
    let n = sys::read_timeout(cli, &mut buf, 5_000);
    let _ = sys::close(cli);
    if n == 4 && &buf[..4] == b"ping" {
        println!("REDEXTCONECTA_OK");
        0
    } else {
        println!("REDEXTCONECTA_FALLO eco-n={n}");
        1
    }
}

/// Conecta por **nombre de contenedor** (C6): `sys::dns_resolve` debe
/// responder la IP alias del contenedor nombrado desde la tabla del
/// kernel, sin salir al DNS externo. Marca `REDEXTNOMBRE_OK` con eco.
fn redext_nombre(arg: Option<&String>) -> u8 {
    const PUERTO: u16 = 18501;
    let Some(nombre) = arg else {
        println!("REDEXTNOMBRE_FALLO sin-nombre");
        return 1;
    };
    let mut ip = [0u8; 4];
    let rc = sys::dns_resolve(nombre, &mut ip);
    let rc_num = match rc {
        Ok(()) => 0,
        Err(e) => e,
    };
    println!(
        "REDEXTNOMBRE resuelve-rc={rc_num} nombre={nombre} ip={}.{}.{}.{}",
        ip[0], ip[1], ip[2], ip[3]
    );
    if rc.is_err() || ip == [0; 4] {
        println!("REDEXTNOMBRE_FALLO resuelve");
        return 1;
    }
    let addr = sys::sock_addr(ip[0], ip[1], ip[2], ip[3], PUERTO);
    let cli = sys::tcp_connect(&addr, 5_000);
    if cli < 0 {
        println!("REDEXTNOMBRE_FALLO connect={cli}");
        return 1;
    }
    let cli = cli as u64;
    let _ = sys::write_all(cli, b"ping");
    let mut buf = [0u8; 32];
    let n = sys::read_timeout(cli, &mut buf, 5_000);
    let _ = sys::close(cli);
    if n == 4 && &buf[..4] == b"ping" {
        println!("REDEXTNOMBRE_OK");
        0
    } else {
        println!("REDEXTNOMBRE_FALLO eco-n={n}");
        1
    }
}

/// Red propia (C7): `netinfo` debe dar una dirección 10/8 con la puerta en
/// su mismo /30 (`.1`), no la de la interfaz. Escucha en 18502, se conecta a
/// **su propia dirección** (entrega interna del kernel) y hace eco; después
/// espera una segunda conexión, la del puerto publicado desde el host.
fn redpropia() -> u8 {
    const PUERTO: u16 = 18502;
    let mut fallo = 0u8;
    let mut info = abi::NetInfo::default();
    let rc = sys::netinfo(&mut info);
    let gw_esperada = [info.addr[0], info.addr[1], info.addr[2], (info.addr[3] & 0xfc) | 1];
    println!(
        "REDPROPIA netinfo-rc={rc} addr={}.{}.{}.{} gw={}.{}.{}.{} prefijo={}",
        info.addr[0], info.addr[1], info.addr[2], info.addr[3],
        info.gateway[0], info.gateway[1], info.gateway[2], info.gateway[3],
        info.prefix_len
    );
    if rc < 0 || info.addr[0] != 10 || info.addr[3] & 3 != 2 || info.gateway != gw_esperada {
        println!("REDPROPIA_FALLO netinfo addr={:?} gw={:?}", info.addr, info.gateway);
        return 1;
    }
    // Keep an unrelated UDP listener live for the host-port collision test.
    let udp_addr = sys::sock_addr(0, 0, 0, 0, 18504);
    let udp = sys::raw4(abi::SYS_UDP_BIND, &udp_addr as *const _ as u64, 0, 0, 0);
    if udp < 0 { println!("SEC_UDP_HOLDER_FAILED {udp}"); return 1; }
    println!("SEC_UDP_HOLDER_OK");
    let escucha = sys::tcp_listen(PUERTO);
    println!("REDPROPIA listen={escucha}");
    if escucha < 0 {
        println!("REDPROPIA_FALLO listen={escucha}");
        return 1;
    }
    let escucha = escucha as u64;
    // Conexión a la propia dirección de la subred: el kernel la entrega por
    // su bucle local, sin tocar la NIC.
    let addr = sys::sock_addr(info.addr[0], info.addr[1], info.addr[2], info.addr[3], PUERTO);
    let cli = sys::tcp_connect(&addr, 5_000);
    println!("REDPROPIA connect-propia={cli}");
    if cli < 0 {
        println!("REDPROPIA_FALLO connect-propia={cli}");
        return 1;
    }
    let cli = cli as u64;
    let ser = sys::tcp_accept(escucha, 5_000);
    if ser < 0 {
        println!("REDPROPIA_FALLO accept-propia={ser}");
        return 1;
    }
    let ser = ser as u64;
    let _ = sys::write_all(cli, b"propia");
    let mut buf = [0u8; 32];
    let n = sys::read_timeout(ser, &mut buf, 5_000);
    if n == 6 && &buf[..6] == b"propia" {
        let _ = sys::write_all(ser, &buf[..6]);
    } else {
        println!("REDPROPIA_FALLO eco-propia n={n}");
        fallo = 1;
    }
    let n = sys::read_timeout(cli, &mut buf, 5_000);
    if n == 6 && &buf[..6] == b"propia" {
        println!("REDPROPIA_OK");
    } else {
        println!("REDPROPIA_FALLO eco-vuelta n={n}");
        fallo = 1;
    }
    let _ = sys::close(cli);
    let _ = sys::close(ser);
    // Dos conexiones más: la de otro proceso del mismo contenedor (por su
    // subred) y la del puerto publicado, que entra desde el host.
    for i in 0..2 {
        let ser = sys::tcp_accept(escucha, 20_000);
        if ser < 0 {
            println!("REDPROPIA_FALLO accept-extra={ser} i={i}");
            let _ = sys::close(escucha);
            return 1;
        }
        let ser = ser as u64;
        let n = sys::read_timeout(ser, &mut buf, 5_000);
        if n > 0 {
            let _ = sys::write_all(ser, &buf[..n as usize]);
            println!("REDPROPIA_EXTRA_OK i={i}");
        } else {
            println!("REDPROPIA_FALLO eco-extra n={n} i={i}");
            fallo = 1;
        }
        let _ = sys::close(ser);
    }
    let _ = sys::close(escucha);
    let _ = sys::close(udp as u64);
    fallo
}

/// Eco TCP con un servidor del banco de pruebas fuera de la VM.
fn tcp_externo(puerto: Option<u16>) -> u8 {
    let Some(puerto) = puerto else { return 2 };
    let fd = sys::tcp_connect(&sys::sock_addr(10, 0, 2, 2, puerto), 5_000);
    if fd < 0 {
        println!("TCPEXTERNO_FALLO connect={fd}");
        return 1;
    }
    let datos = b"socker TCP";
    let _ = sys::write_all(fd as u64, datos);
    let mut buf = [0; 32];
    let n = sys::read_timeout(fd as u64, &mut buf, 5_000);
    if n != datos.len() as i64 || &buf[..datos.len()] != datos {
        println!("TCPEXTERNO_FALLO recv={n}");
        return 1;
    }
    println!("TCPEXTERNO_OK");
    0
}

/// Eco UDP por la subred del contenedor o por el NAT hacia el host QEMU.
fn udp_bind_check(port: Option<u16>, busy: bool) -> u8 {
    let Some(port) = port else { return 1; };
    let local = sys::sock_addr(0, 0, 0, 0, port);
    let fd = sys::raw4(abi::SYS_UDP_BIND, &local as *const _ as u64, 0, 0, 0);
    if busy {
        if fd >= 0 { let _ = sys::close(fd as u64); }
        if fd != -abi::EADDRINUSE { return 1; }
        println!("SEC_UDP_PORT_BUSY_OK");
    } else {
        if fd < 0 || sys::close(fd as u64) < 0 { return 1; }
        println!("SEC_UDP_PORT_FREE_OK");
    }
    0
}

fn udp_propia(puerto_externo: Option<u16>) -> u8 {
    fn bind(addr: &abi::SockAddr) -> i64 {
        sys::raw4(abi::SYS_UDP_BIND, addr as *const _ as u64, 0, 0, 0)
    }
    let mut info = abi::NetInfo::default();
    if sys::netinfo(&mut info) < 0 || info.prefix_len != 30 {
        return 1;
    }
    let fd = bind(&sys::sock_addr(0, 0, 0, 0, 18503));
    if fd < 0 {
        println!("UDPPROPIA_FALLO bind={fd}");
        return 1;
    }
    if bind(&sys::sock_addr(10, 0, 2, 15, 0)) != -abi::EADDRNOTAVAIL {
        println!("UDPPROPIA_FALLO bind de la interfaz");
        return 1;
    }
    let destino = if let Some(puerto) = puerto_externo {
        sys::sock_addr(10, 0, 2, 2, puerto)
    } else {
        abi::SockAddr { addr: info.addr, port: 18503, _pad: 0 }
    };
    let datos = b"socker UDP";
    let n = sys::raw4(
        abi::SYS_UDP_SEND_TO, fd as u64, datos.as_ptr() as u64, datos.len() as u64,
        &destino as *const _ as u64,
    );
    if n != datos.len() as i64 {
        println!("UDPPROPIA_FALLO send={n}");
        return 1;
    }
    let mut buf = [0; 32];
    let mut io = abi::UdpRecv { plazo_ms: 5_000, ..Default::default() };
    let n = sys::raw4(
        abi::SYS_UDP_RECV_FROM, fd as u64, buf.as_mut_ptr() as u64, buf.len() as u64,
        &mut io as *mut _ as u64,
    );
    if n != datos.len() as i64 || &buf[..datos.len()] != datos
        || io.origen.addr != destino.addr || io.origen.port != destino.port
    {
        println!("UDPPROPIA_FALLO recv={n} origen={:?}:{}", io.origen.addr, io.origen.port);
        return 1;
    }
    println!("UDPPROPIA_OK");
    0
}

/// Servidor de eco para comprobar `--publicar-udp` desde el host/QEMU.
fn udp_escucha_propia(segundos: u64) -> u8 {
    let addr = sys::sock_addr(0, 0, 0, 0, 18504);
    let fd = sys::raw4(abi::SYS_UDP_BIND, &addr as *const _ as u64, 0, 0, 0);
    if fd < 0 {
        println!("UDPPUBLICADO_FALLO bind={fd}");
        return 1;
    }
    println!("UDPPUBLICADO_LISTO");
    let ms = segundos.min(i64::MAX as u64 / 1000) as i64 * 1000;
    let limite = sys::uptime_ms().saturating_add(ms);
    while sys::uptime_ms() < limite {
        let mut buf = [0u8; 128];
        let mut io = abi::UdpRecv { plazo_ms: 1000, ..Default::default() };
        let n = sys::raw4(
            abi::SYS_UDP_RECV_FROM,
            fd as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            &mut io as *mut _ as u64,
        );
        if n < 0 {
            continue;
        }
        let n = n as usize;
        let enviado = sys::raw4(
            abi::SYS_UDP_SEND_TO,
            fd as u64,
            buf.as_ptr() as u64,
            n as u64,
            &io.origen as *const _ as u64,
        );
        if enviado != n as i64 {
            println!("UDPPUBLICADO_FALLO send={enviado}");
            let _ = sys::close(fd as u64);
            return 1;
        }
        println!("UDPPUBLICADO_ECO");
    }
    let _ = sys::close(fd as u64);
    0
}

fn env_prueba(clave: &str) -> u8 {
    let mut valor = [0u8; 256];
    let n = sys::getenv(clave, &mut valor);
    if n < 0 || n as usize > valor.len() {
        println!("ENV_FALLO clave={clave} rc={n}");
        return 1;
    }
    println!("ENV {clave}={}", core::str::from_utf8(&valor[..n as usize]).unwrap_or("?"));
    0
}

/// Conecta a la dirección propia del llamante (su subred virtual) y comprueba
/// el eco: sirve desde un `socker run` nuevo sobre el mismo contenedor.
fn conecta_propia(puerto: u16) -> u8 {
    let mut info = abi::NetInfo::default();
    if sys::netinfo(&mut info) < 0 || info.addr[0] != 10 {
        println!("CONECTAPROPIA_FALLO netinfo addr={:?}", info.addr);
        return 1;
    }
    let addr = sys::sock_addr(info.addr[0], info.addr[1], info.addr[2], info.addr[3], puerto);
    let cli = sys::tcp_connect(&addr, 5_000);
    if cli < 0 {
        println!("CONECTAPROPIA_FALLO connect={cli}");
        return 1;
    }
    let cli = cli as u64;
    let _ = sys::write_all(cli, b"ping");
    let mut buf = [0u8; 32];
    let n = sys::read_timeout(cli, &mut buf, 5_000);
    let _ = sys::close(cli);
    if n == 4 && &buf[..4] == b"ping" {
        println!("CONECTAPROPIA_OK");
        0
    } else {
        println!("CONECTAPROPIA_FALLO eco-n={n}");
        1
    }
}

/// Conecta a la IP del host en `puerto` (el publicado). `rechaza` invierte la
/// prueba: el puerto **de dentro** no debe estar abierto en la IP del host.
fn conecta_host(puerto: u16, rechaza: bool) -> u8 {
    let mut info = abi::NetInfo::default();
    if sys::netinfo(&mut info) < 0 || info.addr == [0; 4] {
        println!("CONECTAHOST_FALLO netinfo addr={:?}", info.addr);
        return 1;
    }
    let addr = sys::sock_addr(info.addr[0], info.addr[1], info.addr[2], info.addr[3], puerto);
    let rc = sys::tcp_connect(&addr, 5_000);
    if rechaza {
        if rc == -(abi::ECONNREFUSED as i64) {
            println!("CONECTAHOST_RECHAZADO puerto={puerto}");
            0
        } else {
            if rc >= 0 {
                let _ = sys::close(rc as u64);
            }
            println!("CONECTAHOST_FALLO abierto puerto={puerto} rc={rc}");
            1
        }
    } else if rc < 0 {
        println!("CONECTAHOST_FALLO connect={rc} puerto={puerto}");
        1
    } else {
        let cli = rc as u64;
        let _ = sys::write_all(cli, b"ping");
        let mut buf = [0u8; 32];
        let n = sys::read_timeout(cli, &mut buf, 5_000);
        let _ = sys::close(cli);
        if n == 4 && &buf[..4] == b"ping" {
            println!("CONECTAHOST_OK puerto={puerto}");
            0
        } else {
            println!("CONECTAHOST_FALLO eco-n={n} puerto={puerto}");
            1
        }
    }
}

/// Resuelve un nombre y lo imprime (`RESUELVE <nombre>=<ip>` o lo que
/// devuelva el resolver): sirve para comprobar que un nombre que no es
/// de ningún contenedor **no** se responde en local (C6).
fn resuelve(arg: Option<&String>) -> u8 {
    let Some(nombre) = arg else {
        println!("RESUELVE_FALLO sin-nombre");
        return 1;
    };
    let mut ip = [0u8; 4];
    let rc = sys::dns_resolve(nombre, &mut ip);
    let rc_num = match rc {
        Ok(()) => 0,
        Err(e) => e,
    };
    println!(
        "RESUELVE nombre={nombre} rc={rc_num} ip={}.{}.{}.{}",
        ip[0], ip[1], ip[2], ip[3]
    );
    if rc_num == 0 && ip != [0; 4] {
        0
    } else {
        1
    }
}

/// Deja vivo un descendiente con la red heredada tras salir la semilla.
fn red_huerfano(segundos: Option<&String>) -> u8 {
    let Some(segundos) = segundos else { return 2 };
    let argv = ["/bin/socker-prueba", "espera", segundos.as_str()];
    let pid = sys::spawn_io_raiz(
        argv[0],
        &argv,
        &[],
        [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG],
        "",
        "",
    );
    if pid < 0 {
        println!("VIDARED_FALLO descendiente={pid}");
        return 1;
    }
    println!("VIDARED_DESCENDIENTE_OK");
    0
}

/// Desde el sistema, ligar a un alias liberado da EADDRNOTAVAIL.
fn alias_retirado(arg: Option<&String>) -> u8 {
    let Some(ip) = arg.and_then(|s| parse_ipv4(s)) else { return 2 };
    let addr = abi::SockAddr { addr: ip, port: 0, _pad: 0 };
    let rc = sys::raw4(abi::SYS_UDP_BIND, &addr as *const _ as u64, 0, 0, 0);
    if rc != -abi::EADDRNOTAVAIL {
        println!("VIDARED_FALLO alias todavía presente: bind={rc}");
        return 1;
    }
    println!("VIDARED_ALIAS_RETIRADO");
    0
}

/// Primera línea inmediata, espera, segunda línea: da tiempo a que
/// `socker logs -f` la vea en vivo antes de que este proceso muera y el
/// log se vuelque al cerrar su stdout.
fn emite() -> u8 {
    println!("EMITE uno");
    sys::sleep_ms(1500);
    println!("EMITE dos");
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

/// Run only in the disposable QEMU guest. Authorization must precede argument
/// validation and any device action. A failing regression cannot touch a real host.
fn seguridad_cap_drop() -> u8 {
    // Disposable host guest only: this child attenuates itself, never its shell.
    let log = || sys::raw4(abi::SYS_LOG_READ, 0, 0, 0, 0);
    let drop = |mask| sys::raw4(abi::SYS_CAP_DROP, mask, 0, 0, 0);
    let revoke = |pid, mask| sys::raw4(abi::SYS_CAP_REVOKE_CHILD, pid, mask, 0, 0);
    if revoke(sys::getpid() as u64, abi::CAP_LOG_READ) != -abi::EPERM
        || revoke(u64::MAX, abi::CAP_LOG_READ) != -abi::ESRCH { return 1; }
    let argv = ["/bin/socker-prueba", "seguridad-cap-revoke-child"];
    let remote = sys::spawn_io_raiz(argv[0], &argv, &[],
        [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG], "", "");
    if remote <= 0 || revoke(remote as u64, 1 << 63) != -abi::EINVAL
        || revoke(remote as u64, abi::CAP_LOG_READ | abi::CAP_SECURITY_ADMIN) != 0
        || log() != 0 || !matches!(sys::waitpid(remote, 0), Ok(Some((child, abi::WAIT_EXIT, 7))) if child as u64 == remote as u64)
        || revoke(remote as u64, abi::CAP_LOG_READ) != -abi::ESRCH { return 1; }
    if log() != 0 || drop(1 << 63) != -abi::EINVAL || log() != 0
        || drop(abi::CAP_LOG_READ) != 0 || log() != -abi::EPERM
        || drop(abi::CAP_LOG_READ) != 0 || log() != -abi::EPERM { return 1; }
    // Exercise bounded overwrite and kernel-owned identity. Audit is
    // separate from the application log and requires SecurityAdmin.
    for _ in 0..(abi::SECURITY_AUDIT_CAPACITY + 8) {
        if log() != -abi::EPERM { return 1; }
    }
    let mut record = abi::SecurityAuditRecord::default();
    let read = |index, out: &mut abi::SecurityAuditRecord| sys::raw4(
        abi::SYS_SECURITY_AUDIT_READ, index, out as *mut _ as u64, 0, 0);
    if read(abi::SECURITY_AUDIT_CAPACITY as u64, &mut record) != -abi::ENOENT { return 1; }
    let mut found = false;
    for index in 0..abi::SECURITY_AUDIT_CAPACITY as u64 {
        if read(index, &mut record) != 0 { return 1; }
        if record.pid == sys::getpid() as u64 && record.namespace == 0
            && record.syscall == abi::SYS_LOG_READ && record.errno == -abi::EPERM
            && record.linux_abi == 0 && record.sequence != 0 { found = true; break; }
    }
    if !found || drop(abi::CAP_SECURITY_ADMIN) != 0
        || read(0, &mut record) != -abi::EPERM { return 1; }
    if drop(abi::CAP_PROCESS_ADMIN) != 0 || sys::kill(sys::getpid() as i64, abi::SIGPROBE) < 0 { return 1; }
    let parent = alloc::format!("{}", sys::getpid());
    let argv = ["/bin/socker-prueba", "seguridad-cap-drop-child", parent.as_str()];
    let pid = sys::spawn_io_raiz(argv[0], &argv, &[],
        [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG], "", "");
    if pid <= 0 || !matches!(sys::waitpid(pid as i64, 0),
        Ok(Some((child, abi::WAIT_EXIT, 7))) if child as u64 == pid as u64) { return 1; }
    println!("SEC_CAP_DROP_OK");
    0
}

fn seguridad_syscalls() -> u8 {
    let denied = [
        abi::SYS_HALT,
        abi::SYS_SECURITY_AUDIT_READ,
        abi::SYS_CAP_REVOKE_CHILD,
        abi::SYS_DISK_LIST,
        abi::SYS_DISK_READ,
        abi::SYS_DISK_WRITE,
        abi::SYS_BOOTREQ_WRITE,
        abi::SYS_BOOTREQ_READ,
        abi::SYS_UPD_WRITE,
        abi::SYS_UPD_READ,
        abi::SYS_FS_RESIZE,
        abi::SYS_FATLOG_FLUSH,
        abi::SYS_LOG_READ,
        abi::SYS_NETCFG,
        abi::SYS_TXN_CONFIRM,
        abi::SYS_TXN_LOCK,
        abi::SYS_SOM_BEGIN,
        abi::SYS_SOM_PUT,
        abi::SYS_SOM_COMMIT,
        abi::SYS_SOM_ABORT,
        abi::SYS_SOM_SCRATCH_ALLOC,
        abi::SYS_SOM_SCRATCH_WRITE,
        abi::SYS_SOM_SCRATCH_READ,
        abi::SYS_SOM_SCRATCH_FREE,
        abi::SYS_GPU_INFO,
        abi::SYS_GPU_ALLOC,
        abi::SYS_GPU_MAP,
        abi::SYS_GPU_READ,
        abi::SYS_GPU_FREE,
        abi::SYS_GPU_SUBMIT,
        abi::SYS_GPU_WAIT,
        abi::SYS_WIFI_SCAN,
        abi::SYS_WIFI_STATUS,
        abi::SYS_WIFI_CONNECT,
        abi::SYS_AUDIO_OPEN,
        abi::SYS_AUDIO_READ,
        abi::SYS_AUDIO_CLOSE,
        abi::SYS_FB_INFO,
        abi::SYS_FB_SET_MODE,
        abi::SYS_FB_PRESENT,
        abi::SYS_FB_PRESENT_RECT,
        abi::SYS_FB_KEEPALIVE,
        abi::SYS_INPUT_POLL,
        abi::SYS_BATERIA,
        abi::SYS_MEMINFO,
        abi::SYS_IOSTAT,
        abi::SYS_FSINFO,
        u64::MAX,
    ];
    // All host capability classes must also be denied to descendants.
    for nr in denied {
        let rc = sys::raw4(nr, 0, 0, 0, 0);
        if rc != -abi::EPERM {
            println!("SEC_SYSCALL_FALLO nr={nr} rc={rc}");
            return 1;
        }
    }
    if sys::getpid() != 1 {
        return 1;
    }
    let fd = sys::open("/etc/socker", abi::O_RDONLY);
    if fd < 0 {
        return 1;
    }
    let _ = sys::close(fd as u64);
    // Restriction cannot be widened, and ordinary file access remains usable.
    let restrict = |mask| sys::raw4(abi::SYS_RESTRICT_SYSCALLS, mask, 0, 0, 0);
    if restrict(1 << 63) != -abi::EINVAL || restrict(abi::RESTRICT_NETWORK_ADMISSION) != 0
        || sys::raw4(abi::SYS_TCP_LISTEN, 18588, 0, 0, 0) != -abi::EPERM { return 1; }
    let argv = ["/bin/socker-prueba", "seguridad-cap-hijo"];
    let pid = sys::spawn_io_raiz(argv[0], &argv, &[], [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG], "", "");
    if pid != 2 || !matches!(sys::waitpid(pid as i64, 0), Ok(Some((2, abi::WAIT_EXIT, 7)))) { return 1; }
    if restrict(abi::RESTRICT_NEW_TASKS) != 0
        || sys::raw4(abi::SYS_SPAWN_IO, 0, 0, 0, 0) != -abi::EPERM { return 1; }
    let fd = sys::open("/etc/socker", abi::O_RDONLY);
    if fd < 0 || sys::close(fd as u64) < 0 { return 1; }
    println!("SEC_SYSCALL_OK");
    0
}

fn seguridad_raiz() -> u8 {
    let argv = ["/bin/socker-prueba", "hijo"];
    let stdio = [abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_KERNEL_LOG];
    let rc = sys::spawn_io_raiz(argv[0], &argv, &[], stdio, "", "/");
    if rc != -abi::EPERM {
        println!("SEC_RAIZ_FALLO configuración={rc}");
        return 1;
    }
    // A caller cannot configure a new memory budget even without a root.
    let rc = sys::raw4(abi::SYS_SPAWN_IO, 0, 0, 0, 1);
    if rc != -abi::EPERM {
        println!("SEC_RAIZ_FALLO presupuesto={rc}");
        return 1;
    }
    // A byte-aligned ABI buffer is valid; reject its invalid nested pointer
    // without misaligned typed access or creating a task.
    let mut storage = [0u64; core::mem::size_of::<abi::SpawnIo>() / 8 + 1];
    let ptr = unsafe { storage.as_mut_ptr().cast::<u8>().add(1) };
    let malformed = abi::SpawnIo { path_ptr: 1, path_len: 1, ..Default::default() };
    unsafe { core::ptr::write_unaligned(ptr.cast::<abi::SpawnIo>(), malformed); }
    let rc = sys::raw4(abi::SYS_SPAWN_IO, ptr as u64, 0, 0, 0);
    if rc != -abi::EFAULT {
        println!("SEC_RAIZ_FALLO abi_buffer={rc}"); return 1;
    }
    // Ordinary descendants inherit the existing security identity.
    let pid = sys::spawn_io_raiz(argv[0], &argv, &[], stdio, "", "");
    if pid != 2 || !matches!(sys::waitpid(pid as i64, 0), Ok(Some((2, abi::WAIT_EXIT, 7)))) {
        println!("SEC_RAIZ_FALLO herencia={pid}");
        return 1;
    }
    // A traversal spelling must still resolve to an ordinary local file.
    let fd = sys::open("/../../tmp/sec-boundary", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 { return 1; }
    if sys::write_all(fd as u64, b"local").is_err() { return 1; }
    let _ = sys::close(fd as u64);
    let fd = sys::open("/tmp/sec-boundary", abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut marker = [0u8; 5];
    let n = sys::read(fd as u64, &mut marker);
    let _ = sys::close(fd as u64);
    if n != 5 || &marker != b"local" { return 1; }
    // /models is now a normal virtual path, not an implicit host mount.
    let dir = "/models";
    if sys::raw4(abi::SYS_MKDIR, dir.as_ptr() as u64, dir.len() as u64, 0, 0) < 0 {
        println!("SEC_RAIZ_FALLO mkdir");
        return 1;
    }
    let fd = sys::open("/models/sec-local", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 { return 1; }
    let ok = sys::write_all(fd as u64, b"local").is_ok();
    let _ = sys::close(fd as u64);
    if !ok { return 1; }
    let target = "/models/sec-local";
    let link = "/sec-link";
    if sys::raw4(abi::SYS_SYMLINK, target.as_ptr() as u64, target.len() as u64, link.as_ptr() as u64, link.len() as u64) < 0 {
        return 1;
    }
    let fd = sys::open(link, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut buf = [0u8; 5];
    let n = sys::read(fd as u64, &mut buf);
    let _ = sys::close(fd as u64);
    if n != 5 || &buf != b"local" { return 1; }
    println!("SEC_RAIZ_OK");
    0
}

// Exercise the kernel ABI directly; Socker does not yet expose RO mounts.
fn compose_ro_host() -> u8 {
    let args = ["/bin/socker-prueba", "compose-ro-guest"];
    let stdio = [abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_KERNEL_LOG];
    let root = "/var/contenedores/compose-ro-test/rootfs";
    let block = alloc::format!("{root}\nvol_ro=/data|/var/volumenes/compose-ro-data/datos");
    let pid = sys::spawn_io_raiz(args[0], &args, &[], stdio, "", &block);
    if pid < 0 || !matches!(sys::waitpid(pid, 0), Ok(Some((_, abi::WAIT_EXIT, 0)))) {
        println!("COMPOSE_RO_FAIL spawn={pid}");
        return 1;
    }
    let alias = alloc::format!("{block}\nvol=/alias|/var/volumenes/compose-ro-data/datos");
    if sys::spawn_io_raiz(args[0], &args, &[], stdio, "", &alias) != -abi::EINVAL {
        return 1;
    }
    // Opening the source from the host is legitimate, but importing that
    // writable description as stdout would bypass the child's RO mount.
    let writer = sys::open("/var/volumenes/compose-ro-data/datos/marker",
        abi::O_WRONLY | abi::O_APPEND);
    if writer < 0 { return 1; }
    let redirected = [abi::FD_INHERIT_TTY, writer as u64, abi::FD_INHERIT_TTY, abi::FD_KERNEL_LOG];
    let rc = sys::spawn_io_raiz(args[0], &args, &[], redirected, "", &block);
    if rc != -abi::EACCES || sys::close(writer as u64) < 0 { return 1; }
    let fd = sys::open("/var/volumenes/compose-ro-data/datos/marker", abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut buf = [0u8; 8];
    let n = sys::read(fd as u64, &mut buf);
    let _ = sys::close(fd as u64);
    if n != 5 || &buf[..5] != b"safe\n" { return 1; }
    println!("COMPOSE_RO_KERNEL_OK");
    0
}

fn compose_ro_guest(parent: bool) -> u8 {
    let marker = "/data/marker";
    let fd = sys::open(marker, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut buf = [0u8; 8];
    if sys::read(fd as u64, &mut buf) != 5 || &buf[..5] != b"safe\n" { return 1; }
    let dup = sys::raw4(abi::SYS_DUP, fd as u64, 0, 0, 0);
    if dup < 0 { return 1; }
    for f in [fd as u64, dup as u64] {
        if sys::raw4(abi::SYS_PWRITE, f, b"x".as_ptr() as u64, 1, 0) != -abi::EBADF
            || sys::raw4(abi::SYS_FTRUNCATE, f, 0, 0, 0) != -abi::EBADF
            || sys::close(f) < 0 {
            return 1;
        }
    }
    for (path, flags) in [
        (marker, abi::O_WRONLY | abi::O_TRUNC),
        ("/data/new", abi::O_WRONLY | abi::O_CREAT),
        ("/data/../data/marker", abi::O_WRONLY),
    ] {
        if sys::open(path, flags) != -abi::EROFS { return 1; }
    }
    let mutate = |nr, path: &str| sys::raw4(nr, path.as_ptr() as u64, path.len() as u64, 0, 0);
    if mutate(abi::SYS_UTIME, marker) != -abi::EROFS
        || mutate(abi::SYS_TRUNCATE, marker) != -abi::EROFS
        || mutate(abi::SYS_UNLINK, marker) != -abi::EROFS
        || mutate(abi::SYS_MKDIR, "/data/sub") != -abi::EROFS { return 1; }
    let pair = |nr, a: &str, b: &str| sys::raw4(nr, a.as_ptr() as u64, a.len() as u64, b.as_ptr() as u64, b.len() as u64);
    if pair(abi::SYS_RENAME, marker, "/data/moved") != -abi::EROFS
        || pair(abi::SYS_LINK, marker, "/tmp/ro-hard") != -abi::EROFS
        || pair(abi::SYS_SYMLINK, marker, "/data/ro-link") != -abi::EROFS { return 1; }
    if parent {
        if pair(abi::SYS_SYMLINK, marker, "/ro-alias") < 0
            || sys::open("/ro-alias", abi::O_WRONLY) != -abi::EROFS { return 1; }
        let args = ["/bin/socker-prueba", "compose-ro-child"];
        let pid = sys::spawn_io_raiz(args[0], &args, &[], [abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_KERNEL_LOG], "", "");
        if pid < 0 || !matches!(sys::waitpid(pid, 0), Ok(Some((_, abi::WAIT_EXIT, 0)))) { return 1; }
    }
    0
}

fn seguridad_enlaces() -> u8 {
    let link = |target: &str, name: &str| {
        sys::raw4(abi::SYS_SYMLINK, target.as_ptr() as u64, target.len() as u64, name.as_ptr() as u64, name.len() as u64)
    };
    let unlink = |name: &str| {
        sys::raw4(abi::SYS_UNLINK, name.as_ptr() as u64, name.len() as u64, 0, 0)
    };
    let rename = |old: &str, new: &str| {
        sys::raw4(abi::SYS_RENAME, old.as_ptr() as u64, old.len() as u64, new.as_ptr() as u64, new.len() as u64)
    };
    // Reject malformed names and targets before any namespace mutation.
    if link("", "/tmp/sec-empty") != -abi::ENOENT { return 1; }
    if link("a\0b", "/tmp/sec-nul-target") != -abi::EINVAL { return 1; }
    if link("valid", "/tmp/sec-nul\0name") != -abi::EINVAL { return 1; }
    if sys::open("/tmp/sec-nul\0name", abi::O_RDONLY) != -abi::EINVAL { return 1; }
    if link("/../../", "/sec-anchor") < 0 { return 1; }
    for anchor in ["/", "/..", "/sec-anchor/"] {
        if unlink(anchor) != -abi::EPERM || rename(anchor, "/tmp/sec-moved") != -abi::EPERM {
            println!("SEC_LINK_FALLO anchor={anchor}");
            return 1;
        }
    }
    // Removing the link itself is legitimate and leaves the root intact.
    if unlink("/sec-anchor") < 0 { return 1; }
    if link("/sec-loop", "/sec-loop") < 0 { return 1; }
    if sys::open("/sec-loop", abi::O_RDONLY) != -40 {
        println!("SEC_LINK_FALLO loop");
        return 1;
    }
    if unlink("/sec-loop") < 0 { return 1; }
    // A hard link between ordinary writable files is still supported.
    let src = "/tmp/sec-file";
    let dst = "/tmp/sec-hard";
    let fd = sys::open(src, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 { return 1; }
    let ok = sys::write_all(fd as u64, b"ok").is_ok();
    let _ = sys::close(fd as u64);
    if !ok { return 1; }
    let rc = sys::raw4(abi::SYS_LINK, src.as_ptr() as u64, src.len() as u64, dst.as_ptr() as u64, dst.len() as u64);
    if rc < 0 { println!("SEC_LINK_FALLO hard={rc}"); return 1; }
    let fd = sys::open(dst, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut buf = [0u8; 2];
    let n = sys::read(fd as u64, &mut buf);
    let _ = sys::close(fd as u64);
    if n != 2 || &buf != b"ok" { return 1; }
    // Positive controls for atomic component inspection: a directory link
    // followed by a file, and a final link to the same bytes.
    if link("/tmp", "/sec-probe-dir") < 0 || link("sec-file", "/tmp/sec-probe-final") < 0 { return 1; }
    for path in ["/sec-probe-dir/sec-file", "/tmp/sec-probe-final"] {
        let fd = sys::open(path, abi::O_RDONLY);
        if fd < 0 { return 1; }
        let n = sys::read(fd as u64, &mut buf);
        let _ = sys::close(fd as u64);
        if n != 2 || &buf != b"ok" { return 1; }
    }
    if sys::open("/tmp/sec-probe-final/child", abi::O_RDONLY) != -abi::ENOTDIR { return 1; }
    if unlink("/sec-probe-dir") < 0 || unlink("/tmp/sec-probe-final") < 0 { return 1; }
    // A cached read-only descriptor must not acquire write rights through
    // positioned writes, truncate, or a duplicate. Keep a writable control.
    let ro = sys::open(src, abi::O_RDONLY);
    if ro < 0 { return 1; }
    let dup = sys::raw4(abi::SYS_DUP, ro as u64, 0, 0, 0);
    if dup < 0 { return 1; }
    for fd in [ro as u64, dup as u64] {
        if sys::raw4(abi::SYS_PWRITE, fd, b"x".as_ptr() as u64, 1, 0) != -abi::EBADF
            || sys::raw4(abi::SYS_PWRITE, fd, 0, 0, 0) != -abi::EBADF
            || sys::raw4(abi::SYS_FTRUNCATE, fd, 0, 0, 0) != -abi::EBADF
            || sys::close(fd) < 0 { return 1; }
    }
    let writable = sys::open(src, abi::O_WRONLY);
    if writable < 0
        || sys::raw4(abi::SYS_PWRITE, writable as u64, b"o".as_ptr() as u64, 1, 0) != 1
        || sys::raw4(abi::SYS_FTRUNCATE, writable as u64, 2, 0, 0) != 0
        || sys::close(writable as u64) < 0 { return 1; }
    // Both names are validated before a rename can alter either entry.
    if rename(src, "/tmp/sec-invalid\0name") != -abi::EINVAL { return 1; }
    let fd = sys::open(src, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let n = sys::read(fd as u64, &mut buf);
    let _ = sys::close(fd as u64);
    if n != 2 || &buf != b"ok" { return 1; }
    // The exclusive admission must reserve the name even before close.
    let flags = abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL;
    let first = sys::open("/tmp/sec-exclusive", flags);
    if first < 0 { return 1; }
    if sys::open("/tmp/sec-exclusive", flags) != -abi::EEXIST
        || sys::write_all(first as u64, b"winner").is_err()
        || sys::close(first as u64) < 0 { return 1; }
    let fd = sys::open("/tmp/sec-exclusive", abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut winner = [0u8; 6];
    if sys::read(fd as u64, &mut winner) != 6 || &winner != b"winner"
        || sys::close(fd as u64) < 0 { return 1; }
    // Dirty writeback from an unlinked inode must never overwrite its successor.
    let name = "/tmp/sec-stale-writeback";
    let stale = sys::open(name, flags);
    if stale < 0 || sys::write_all(stale as u64, b"stale").is_err() || unlink(name) < 0 { return 1; }
    let fresh = sys::open(name, flags);
    if fresh < 0 || sys::write_all(fresh as u64, b"fresh").is_err()
        || sys::close(fresh as u64) < 0 { return 1; }
    if sys::close(stale as u64) != -abi::ENOENT { return 1; }
    let fd = sys::open(name, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut actual = [0u8; 5];
    if sys::read(fd as u64, &mut actual) != 5 || &actual != b"fresh"
        || sys::close(fd as u64) < 0 { return 1; }
    if unlink(name) < 0 { return 1; }
    println!("SEC_LINK_OK");
    0
}

fn seguridad_procesos() -> u8 {
    // Self-duplication preserves a live descriptor and rejects a closed one.
    let fd = sys::open("/tmp/sec-dup2", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 { return 1; }
    let dup2 = |a, b| sys::raw4(abi::SYS_DUP2, a, b, 0, 0);
    if dup2(fd as u64, fd as u64) != fd { return 1; }
    if sys::write_all(fd as u64, b"ok").is_err() { return 1; }
    let _ = sys::close(fd as u64);
    if dup2(fd as u64, fd as u64) != -abi::EBADF { return 1; }
    let argv = ["/bin/socker-prueba", "hijo"];
    let fd = sys::raw4(abi::SYS_PTY_OPEN, 0, 0, 0, 0);
    if fd < 0 { return 1; }
    let master = (fd as u64) >> 32;
    let slot = (fd as u64 & 0xff) as u8;
    let spec = abi::FD_PTY_TTY_BASE - u64::from(slot);
    // Closed masters must not authorize attaching to the selected terminal.
    let _ = sys::close(master);
    let r = sys::spawn_io_raiz(argv[0], &argv, &[], [spec, spec, spec, abi::FD_KERNEL_LOG], "", "");
    if r != -abi::EPERM {
        println!("SEC_PROC_FALLO terminal={r}");
        return 1;
    }
    let r = sys::kill(-777, abi::SIGPROBE);
    if r != -abi::ESRCH { return 1; }
    let pid = sys::spawn_io_raiz(argv[0], &argv, &[], [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG], "", "");
    if pid != 2 || !matches!(sys::waitpid(pid as i64, 0), Ok(Some((2, abi::WAIT_EXIT, 7)))) { return 1; }
    // The per-container budget must be reusable even when unread data is discarded.
    for _ in 0..2 {
        let mut pipes = alloc::vec::Vec::new();
        for _ in 0..64 {
            let pair = sys::raw4(abi::SYS_PIPE, 0, 0, 0, 0);
            if pair < 0 { println!("SEC_PIPE_ADMISSION_FAILED {pair}"); return 1; }
            let r = pair as u64 & 0xffff_ffff;
            let w = (pair as u64) >> 32;
            if sys::write_all(w, b"unread").is_err() { return 1; }
            pipes.push((r, w));
        }
        let extra = sys::raw4(abi::SYS_PIPE, 0, 0, 0, 0);
        if extra != -abi::ENOSPC {
            println!("SEC_PIPE_LIMIT_FAILED {extra}"); return 1;
        }
        for (r, w) in pipes {
            if sys::close(r) < 0 || sys::close(w) < 0 { return 1; }
        }
    }
    println!("SEC_PROC_OK");
    0
}

fn seguridad_shm() -> u8 {
    let raw = |nr, a, b| sys::raw4(nr, a, b, 0, 0);
    if raw(abi::SYS_SHM_CREATE, 64 * 1024 * 1024, 0) != -abi::ENOMEM { return 1; }
    let id = raw(abi::SYS_SHM_CREATE, 8192, 0);
    if id <= 0 { return 1; }
    let va = raw(abi::SYS_SHM_MAP, id as u64, 0);
    if va <= 0 { return 1; }
    if raw(abi::SYS_SHM_FREE, id as u64, 0) != 0 { return 1; }
    if raw(abi::SYS_SHM_FREE, id as u64, 0) != -abi::EPERM { return 1; }
    if raw(abi::SYS_MUNMAP, va as u64, 4096) != -abi::EINVAL { return 1; }
    unsafe {
        let ptr = va as *mut u8;
        core::ptr::write_volatile(ptr, 42);
        if core::ptr::read_volatile(ptr) != 42 { return 1; }
    }
    if raw(abi::SYS_MUNMAP, va as u64, 8192) != 0 { return 1; }
    let fresh = raw(abi::SYS_SHM_CREATE, 8192, 0);
    if fresh <= 0 || fresh == id { return 1; }
    if raw(abi::SYS_SHM_MAP, id as u64, 0) != -abi::EINVAL { return 1; }
    if raw(abi::SYS_SHM_FREE, id as u64, 0) != -abi::EINVAL { return 1; }
    if raw(abi::SYS_SHM_FREE, fresh as u64, 0) != 0 { return 1; }
    println!("SEC_SHM_OK");
    0
}

fn seguridad_red(arg: Option<&String>) -> u8 {
    let Some(foreign) = arg.and_then(|s| parse_ipv4(s)) else { return 1; };
    let mut info = abi::NetInfo::default();
    if sys::netinfo(&mut info) < 0 || info.addr == foreign { return 1; }
    let ping = |addr: [u8; 4]| sys::raw4(abi::SYS_PING, u32::from_be_bytes(addr) as u64, 1, 0, 0);
    if ping([127, 0, 0, 1]) != 0 || ping(info.addr) != 0
        || ping(foreign) != -abi::EPERM || ping([192, 0, 2, 1]) != -abi::EPERM
        || ping([0; 4]) != -abi::EINVAL {
        println!("SEC_ICMP_POLICY_FAILED"); return 1;
    }
    let bind = |addr| {
        let local = abi::SockAddr { addr, port: 0, _pad: 0 };
        sys::raw4(abi::SYS_UDP_BIND, &local as *const _ as u64, 0, 0, 0)
    };
    let r = bind(foreign);
    if r != -abi::EADDRNOTAVAIL {
        if r >= 0 { let _ = sys::close(r as u64); }
        println!("SEC_RED_FALLO bind={r}");
        return 1;
    }
    // Both an explicit bind and wildcard bind in an assigned-IP container
    // must use that exact NIC endpoint (TCP_ADDRS queries actual UDP binding).
    for requested in [info.addr, [0; 4]] {
        let r = bind(requested);
        if r < 0 { println!("SEC_RED_FALLO own={r}"); return 1; }
        let mut endpoints = [abi::SockAddr::default(); 2];
        if sys::raw4(abi::SYS_TCP_ADDRS, r as u64, endpoints.as_mut_ptr() as u64, 0, 0) != 0
            || endpoints[0].addr != info.addr || endpoints[0].port == 0
            || sys::close(r as u64) < 0 {
            println!("SEC_UDP_ENDPOINT_FAILED"); return 1;
        }
    }
    // Exhaust descriptors without consuming network slots; a failed listen
    // must release its port so it can be bound again after freeing one fd.
    let fd = sys::open("/etc/socker", abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut copies = alloc::vec::Vec::new();
    // The FD quota is derived from system resources, not 256 slots.
    // Reserve bookkeeping before dup so the test cannot leak an untracked FD.
    loop {
        if copies.try_reserve(1).is_err() {
            println!("SEC_FD_EXHAUST_BOOKKEEPING_FAILED count={}", copies.len());
            return 1;
        }
        let copy = sys::raw4(abi::SYS_DUP, fd as u64, 0, 0, 0);
        if copy == -abi::EMFILE { break; }
        if copy < 0 {
            println!("SEC_FD_EXHAUST_FAILED fd={copy} count={}", copies.len());
            return 1;
        }
        copies.push(copy as u64);
    }
    println!("SEC_FD_EXHAUST_OK duplicates={}", copies.len());
    // A full descriptor table must not publish a file or allocate a cache
    // reference for each rejected open. Check the name after freeing a slot.
    let rejected = "/tmp/sec-fd-full";
    let create = abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL;
    for _ in 0..16 {
        if sys::open("/etc/socker", abi::O_RDONLY) != -abi::EMFILE
            || sys::open(rejected, create) != -abi::EMFILE { return 1; }
    }
    if sys::tcp_listen(18519) != -abi::EMFILE { return 1; }
    let pipe = || sys::raw4(abi::SYS_PIPE, 0, 0, 0, 0);
    let pty = || sys::raw4(abi::SYS_PTY_OPEN, 0, 0, 0, 0);
    for _ in 0..64 {
        if pipe() != -abi::EMFILE || pty() != -abi::EMFILE { return 1; }
    }
    let Some(last) = copies.pop() else { return 1; };
    let _ = sys::close(last);
    if sys::open(rejected, abi::O_RDONLY) != -abi::ENOENT { return 1; }
    let fresh = sys::open(rejected, create);
    if fresh < 0 || sys::close(fresh as u64) < 0 { return 1; }
    if sys::raw4(abi::SYS_UNLINK, rejected.as_ptr() as u64, rejected.len() as u64, 0, 0) < 0 { return 1; }
    if pipe() != -abi::EMFILE { return 1; }
    let terminal = pty();
    if terminal < 0 { return 1; }
    let _ = sys::close((terminal as u64) >> 32);
    let listener = sys::tcp_listen(18519);
    if listener < 0 { println!("SEC_RED_FALLO rollback={listener}"); return 1; }
    let _ = sys::close(listener as u64);
    // Close from the tail, avoiding repeated compaction of the occupied
    // prefix. The test still exhausts the real quota and checks every close.
    for copy in copies.into_iter().rev() { if sys::close(copy)<0{return 1;} }
    let _ = sys::close(fd as u64);
    // UDP admission is per container and released by close.
    for _ in 0..2 {
        let mut udp = alloc::vec::Vec::new();
        for _ in 0..8 {
            let fd = bind([127, 0, 0, 1]);
            if fd < 0 { println!("SEC_UDP_ADMISSION_FAILED {fd}"); return 1; }
            udp.push(fd as u64);
        }
        if bind([127, 0, 0, 1]) != -abi::EMFILE { return 1; }
        for fd in udp { if sys::close(fd) < 0 { return 1; } }
    }
    // Local datagrams are intentionally lossy beyond the byte budget.
    let destination = abi::SockAddr { addr: [127, 0, 0, 1], port: 18520, _pad: 0 };
    let receiver = sys::raw4(abi::SYS_UDP_BIND, &destination as *const _ as u64, 0, 0, 0);
    let sender = bind([127, 0, 0, 1]);
    if receiver < 0 || sender < 0 { return 1; }
    let payload = alloc::vec![0x5au8; 60_000];
    for _ in 0..5 {
        let n = sys::raw4(abi::SYS_UDP_SEND_TO, sender as u64, payload.as_ptr() as u64,
            payload.len() as u64, &destination as *const _ as u64);
        if n != payload.len() as i64 { return 1; }
    }
    let mut buffer = alloc::vec![0u8; payload.len()];
    let mut io = abi::UdpRecv::default();
    let mut receive = || sys::raw4(abi::SYS_UDP_RECV_FROM, receiver as u64,
        buffer.as_mut_ptr() as u64, buffer.len() as u64, &mut io as *mut _ as u64);
    for _ in 0..4 {
        if receive() != payload.len() as i64 { return 1; }
    }
    if receive() != -abi::EAGAIN { println!("SEC_UDP_BYTE_LIMIT_FAILED"); return 1; }
    if sys::close(sender as u64) < 0 || sys::close(receiver as u64) < 0 { return 1; }
    println!("SEC_RED_OK");
    0
}

fn seguridad_cuota() -> u8 {
    if sys::sbrk(16 * 1024 * 1024) < 0 { return 1; }
    let argv = ["/bin/socker-prueba", "seguridad-cuota-hijo"];
    let pid = sys::spawn_io_raiz(argv[0], &argv, &[], [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG], "", "");
    if pid != 2 || !matches!(sys::waitpid(pid as i64, 0), Ok(Some((2, abi::WAIT_EXIT, 7)))) {
        println!("SEC_CUOTA_FALLO pid={pid}");
        return 1;
    }
    // A huge offset or length must not trigger an uncharged kernel allocation.
    let fd = sys::open("/tmp/sec-buffer-bound", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 { return 1; }
    let fd = fd as u64;
    let data = b"ok";
    if sys::write_all(fd, data).is_err() { return 1; }
    let huge = 1u64 << 40;
    if sys::raw4(abi::SYS_FTRUNCATE, fd, huge, 0, 0) != -abi::ENOMEM
        || sys::raw4(abi::SYS_PWRITE, fd, data.as_ptr() as u64, 2, huge) != -abi::ENOMEM
        || sys::raw4(abi::SYS_SEEK, fd, huge, abi::SEEK_SET, 0) != huge as i64 {
        println!("SEC_BUFFER_LIMIT_FAILED"); return 1;
    }
    let mut bytes = [0u8; 2];
    if sys::read(fd, &mut bytes) != 0
        || sys::raw4(abi::SYS_SEEK, fd, 0, abi::SEEK_SET, 0) != 0
        || sys::read(fd, &mut bytes) != 2 || &bytes != data
        || sys::close(fd) < 0 { return 1; }
    println!("SEC_CUOTA_OK");
    0
}

fn seguridad_dispositivos() -> u8 {
    // The global diagnostic descriptor is intentionally supplied by the
    // parent for this regression. It must still be denied in the child.
    let argv = ["/bin/socker-prueba", "seguridad-log-hijo"];
    let pid = sys::spawn_io_raiz(argv[0], &argv, &[], [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG], "", "");
    if pid != 2 || !matches!(sys::waitpid(pid as i64, 0), Ok(Some((2, abi::WAIT_EXIT, 7)))) {
        println!("SEC_DEV_FALLO pid={pid}");
        return 1;
    }
    println!("SEC_DEV_OK");
    0
}

// All workers share the process address space and descriptor table.
static SMP_START: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static SMP_READY: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static SMP_OK: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

// Keep the contested name alive until every worker has attempted O_EXCL.
static SMP_FILE_WINNERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
const SMP_CONTESTED: &str = "/tmp/sec-smp-exclusive";
fn smp_vfs_udp(id: u64, round: u8) -> bool {
    let path = alloc::format!("/tmp/sec-smp-{id}-{round}");
    let flags = abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL;
    let fd = sys::open(&path, flags);
    if fd < 0 { return false; }
    let bytes = [id as u8, round];
    let wrote = sys::write_all(fd as u64, &bytes).is_ok();
    let closed = sys::close(fd as u64) == 0;
    if !wrote || !closed { return false; }
    let fd = sys::open(&path, abi::O_RDONLY);
    if fd < 0 { return false; }
    let mut actual = [0u8; 2];
    let ok = sys::read(fd as u64, &mut actual) == 2 && actual == bytes;
    let closed = sys::close(fd as u64) == 0;
    if !ok || !closed || sys::raw4(abi::SYS_UNLINK, path.as_ptr() as u64, path.len() as u64, 0, 0) != 0
        || sys::open(&path, abi::O_RDONLY) != -abi::ENOENT { return false; }

    let address = sys::sock_addr(127, 0, 0, 1, 18640 + id as u16);
    let sock = sys::raw4(abi::SYS_UDP_BIND, &address as *const _ as u64, 0, 0, 0);
    if sock < 0 { return false; }
    let sent = sys::raw4(abi::SYS_UDP_SEND_TO, sock as u64, bytes.as_ptr() as u64,
        bytes.len() as u64, &address as *const _ as u64);
    let mut io = abi::UdpRecv::default();
    let received = sys::raw4(abi::SYS_UDP_RECV_FROM, sock as u64,
        actual.as_mut_ptr() as u64, actual.len() as u64, &mut io as *mut _ as u64);
    let closed = sys::close(sock as u64) == 0;
    sent == 2 && received == 2 && actual == bytes && closed
}

extern "C" fn seguridad_smp_worker(id: u64) {
    use core::sync::atomic::{AtomicU32, Ordering};
    SMP_READY.fetch_add(1, Ordering::Release);
    while SMP_START.load(Ordering::Acquire) == 0 { let _ = sys::sched_yield(); }
    if SMP_START.load(Ordering::Acquire) != 1 { return; }
    let contested = sys::open(SMP_CONTESTED, abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL);
    if contested >= 0 {
        SMP_FILE_WINNERS.fetch_add(1, Ordering::AcqRel);
        if sys::write_all(contested as u64, &[id as u8]).is_err()
            || sys::close(contested as u64) != 0 { return; }
    } else if contested != -abi::EEXIST { return; }
    for round in 0..8 {
        if !smp_vfs_udp(id, round) {
            println!("SEC_SMP_VFS_UDP_FAILED worker={id} round={round}");
            return;
        }
    }
    let word = AtomicU32::new(0);
    let addr = &word as *const AtomicU32 as *const u32;
    for round in 0..32u8 {
        if sys::futex_wait_timeout(addr, 0, 1) != -abi::ETIMEDOUT
            || sys::futex_wake(addr, 1) != 0 { return; }
        let Ok((r,w)) = sys::pipe() else { return; };
        let expected = [id as u8, round];
        let mut got = [0u8; 2];
        let ok = sys::write_all(w, &expected).is_ok()
            && sys::read(r, &mut got) == 2 && got == expected;
        let cr = sys::close(r);
        let cw = sys::close(w);
        if !ok || cr < 0 || cw < 0 { return; }
    }
    SMP_OK.fetch_add(1, Ordering::Release);
}

fn seguridad_smp(arg: Option<&String>) -> u8 {
    use core::sync::atomic::Ordering;
    let Some(expected) = arg.and_then(|s| s.parse::<i64>().ok()) else { return 1; };
    let cpus = sys::ncpu();
    if sys::getpid() != 1 || cpus < 1 || (expected != 0 && cpus != expected) {
        println!("SEC_SMP_BAD_CPU_COUNT expected={expected} actual={cpus}"); return 1;
    }
    let mut handles = alloc::vec::Vec::new();
    for id in 0..4 {
        match libsoso::thread::spawn_que_vuelve(seguridad_smp_worker, id, 64 * 1024) {
            Ok(h) => handles.push(h),
            Err(e) => {
                SMP_START.store(2, Ordering::Release);
                for h in handles { let _ = h.join(); }
                println!("SEC_SMP_SPAWN_FAILED {e}"); return 1;
            }
        }
    }
    let deadline = sys::uptime_ms().saturating_add(10_000);
    while SMP_READY.load(Ordering::Acquire) != 4 {
        if sys::uptime_ms() >= deadline {
            SMP_START.store(2, Ordering::Release);
            for h in handles { let _ = h.join(); }
            return 1;
        }
        let _ = sys::sched_yield();
    }
    SMP_START.store(1, Ordering::Release);
    let mut joined = true;
    for h in handles { if h.join().is_err() { joined = false; } }
    if !joined || SMP_OK.load(Ordering::Acquire) != 4 {
        println!("SEC_SMP_WORKER_FAILED"); return 1;
    }
    if SMP_FILE_WINNERS.load(Ordering::Acquire) != 1 {
        println!("SEC_SMP_EXCLUSIVE_FAILED"); return 1;
    }
    let fd = sys::open(SMP_CONTESTED, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut winner = [0xffu8; 1];
    if sys::read(fd as u64, &mut winner) != 1 || winner[0] >= 4
        || sys::close(fd as u64) != 0
        || sys::raw4(abi::SYS_UNLINK, SMP_CONTESTED.as_ptr() as u64, SMP_CONTESTED.len() as u64, 0, 0) != 0 {
        return 1;
    }
    println!("SEC_SMP_VFS_UDP_OK workers=4 rounds=8");
    println!("SEC_SMP_OK cpus={cpus} workers=4 rounds=32");
    0
}

fn seguridad_fuzz(arg: Option<&String>) -> u8 {
    // Reproducible, bounded adversarial smoke test. Never run against a
    // real host; this guest is disposable and must be confined.
    if sys::getpid() != 1 { return 1; }
    let seed = match arg {
        None => 0x4d595df4d0f33173u64,
        Some(s) => match u64::from_str_radix(s, 16) {
            Ok(v) if v != 0 => v,
            _ => return 1,
        },
    };
    println!("SEC_FUZZ_SEED_START {seed:016x}");
    let mut state = seed;
    let fd = sys::open("/tmp/sec-fuzz-local", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 { return 1; }
    if sys::write_all(fd as u64, b"sec").is_err() || sys::close(fd as u64) < 0 { return 1; }
    for case in 0..128 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let nr = 0x10000 | (state & 0xffff);
        if sys::raw4(nr, state, !state, 0, 0) != -abi::EPERM {
            println!("SEC_FUZZ_FALLO syscall case={case}");
            return 1;
        }
        let invalid = u64::MAX - (state & 4095);
        let rc = sys::raw4(abi::SYS_OPEN, invalid, 16, abi::O_RDONLY, 0);
        if rc != -abi::EFAULT {
            println!("SEC_FUZZ_FALLO pointer seed={seed:016x} case={case} rc={rc}");
            return 1;
        }
        let malformed = [0xffu8, (state & 0x7f) as u8];
        let rc = sys::raw4(abi::SYS_OPEN, malformed.as_ptr() as u64, 2, abi::O_RDONLY, 0);
        if rc != -abi::EINVAL {
            println!("SEC_FUZZ_FALLO utf8 seed={seed:016x} case={case} rc={rc}");
            return 1;
        }
        let rc = sys::raw4(abi::SYS_OPEN, malformed.as_ptr() as u64, 4097 + (state & 4095), abi::O_RDONLY, 0);
        if rc != -abi::ENAMETOOLONG {
            println!("SEC_FUZZ_FALLO length seed={seed:016x} case={case} rc={rc}");
            return 1;
        }
        let mut prefix = String::from("/");
        for i in 0..(1 + state % 12) {
            prefix.push_str(if (state >> i) & 1 == 0 { "../" } else { "./" });
        }
        let own = alloc::format!("{prefix}tmp/sec-fuzz-local");
        let fd = sys::open(&own, abi::O_RDONLY);
        if fd < 0 { println!("SEC_FUZZ_FALLO local seed={seed:016x} case={case} rc={fd}"); return 1; }
        let mut bytes = [0u8; 3];
        let n = sys::read(fd as u64, &mut bytes);
        let close = sys::close(fd as u64);
        if n != 3 || &bytes != b"sec" || close < 0 {
            println!("SEC_FUZZ_FALLO content seed={seed:016x} case={case}"); return 1;
        }
        let rc = sys::raw4(abi::SYS_STAT, own.as_ptr() as u64, own.len() as u64, invalid, 0);
        if rc != -abi::EFAULT {
            println!("SEC_FUZZ_FALLO copyout seed={seed:016x} case={case} rc={rc}"); return 1;
        }
        let forbidden = alloc::format!("{prefix}etc/soso-release");
        let fd = sys::open(&forbidden, abi::O_RDONLY);
        if fd >= 0 {
            let _ = sys::close(fd as u64);
            println!("SEC_FUZZ_FALLO containment case={case}");
            return 1;
        }
    }
    // Reject invalid ranges before inspecting page tables; verify an ordinary
    // anonymous mapping remains usable after the negative controls.
    for (addr, len) in [(0u64, 4096u64), (0x0000_8000_0000_0000, 4096), (u64::MAX - 4095, 8192)] {
        if sys::raw4(abi::SYS_MPROTECT, addr, len, abi::PROT_READ, 0) != -abi::EINVAL {
            println!("SEC_MPROTECT_RANGE_FAILED"); return 1;
        }
    }
    let va = sys::mmap(0, 4096, u64::MAX, 0);
    if va <= 0 { return 1; }
    let va = va as u64;
    let rw = abi::PROT_READ | abi::PROT_WRITE;
    if sys::raw4(abi::SYS_MPROTECT, va, 4096, rw | abi::PROT_EXEC, 0) != -abi::EINVAL
        || sys::raw4(abi::SYS_MPROTECT, va, 4096, abi::PROT_READ, 0) != 0
        || sys::raw4(abi::SYS_MPROTECT, va, 4096, rw, 0) != 0 { return 1; }
    unsafe {
        let p = va as *mut u8;
        core::ptr::write_volatile(p, 0x5a);
        if core::ptr::read_volatile(p) != 0x5a { return 1; }
    }
    if sys::raw4(abi::SYS_MUNMAP, va, 4096, 0, 0) != 0 { return 1; }
    // Timed-out waits must not remain eligible for a later wake.
    let words = [0u32; 32];
    for word in &words {
        let addr = word as *const u32 as u64;
        if sys::raw4(abi::SYS_FUTEX, abi::FUTEX_WAIT, addr, 0, 1) != -abi::ETIMEDOUT
            || sys::raw4(abi::SYS_FUTEX, abi::FUTEX_WAKE, addr, 0, 1) != 0 {
            println!("SEC_FUTEX_TIMEOUT_FAILED"); return 1;
        }
    }
    println!("SEC_FUZZ_SEED_OK {seed:016x} cases=128");
    println!("SEC_FUZZ_OK");
    0
}

fn sec_marker(data: &[u8]) -> bool {
    let fd = sys::open("/tmp/sec-marker", abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
    if fd < 0 { return false; }
    let ok = sys::write_all(fd as u64, data).is_ok();
    let closed = sys::close(fd as u64);
    ok && closed >= 0
}

fn seguridad_integral_a() -> u8 {
    if sys::getpid() != 1 || !sec_marker(b"SEC_MARKER_A\n") { return 1; }
    let id = sys::raw4(abi::SYS_SHM_CREATE, 4096, 0, 0, 0);
    if id <= 0 { return 1; }
    println!("SEC_INTEGRAL_SHM={id}");
    sys::sleep_ms(120_000);
    let _ = sys::raw4(abi::SYS_SHM_FREE, id as u64, 0, 0, 0);
    0
}

fn seguridad_integral_b(arg: Option<&String>) -> u8 {
    let Some(id) = arg.and_then(|s| s.parse::<u64>().ok()) else { return 1; };
    if sys::getpid() != 1 { return 1; }
    for path in ["/tmp/sec-marker", "/tmp/sec-host-marker",
        "/var/contenedores/sec-int-a/rootfs/tmp/sec-marker"] {
        let fd = sys::open(path, abi::O_RDONLY);
        if fd >= 0 {
            let _ = sys::close(fd as u64);
            println!("SEC_INTEGRAL_FALLO fs");
            return 1;
        }
    }
    for nr in [abi::SYS_SHM_MAP, abi::SYS_SHM_FREE] {
        let rc = sys::raw4(nr, id, 0, 0, 0);
        if rc != -abi::EPERM {
            println!("SEC_INTEGRAL_FALLO shm={rc}");
            return 1;
        }
    }
    if !sec_marker(b"SEC_MARKER_B\n") { return 1; }
    println!("SEC_INTEGRAL_B_OK");
    0
}

fn v12_read() -> u8 {
    let path = "/@v12/probe";
    if sys::open("/@v12/private", abi::O_RDONLY) != -abi::EACCES
        || sys::open("/@v12/created", abi::O_WRONLY | abi::O_APPEND | abi::O_CREAT | abi::O_EXCL) != -abi::EROFS
        || sys::open(path, abi::O_RDWR) != -abi::EROFS
        || sys::open(path, abi::O_WRONLY) != -abi::EROFS
        || sys::open("/@v12/../probe", abi::O_RDONLY) >= 0 { return 1; }
    let fd = sys::open(path, abi::O_RDONLY);
    if fd < 0 { println!("V12_OPEN_FAILED {fd}"); return 1; }
    let fd = fd as u64;
    let mut stat = abi::Stat::default();
    let fstat = |out: &mut abi::Stat| sys::raw4(abi::SYS_FSTAT, fd, out as *mut _ as u64, 0, 0);
    if fstat(&mut stat) != 0 || stat.size != 9 || stat.file_type != abi::FT_FILE
        || sys::raw4(abi::SYS_FSTAT, fd, u64::MAX, 0, 0) != -abi::EFAULT {
        println!("V12_NATIVE_FSTAT_FAILED"); return 1;
    }
    let mut data = [0u8; 64];
    if sys::read(fd, &mut data) != 9 || &data[..9] != b"v12 probe"
        || sys::read(fd, &mut data) != 0
        || sys::mmap(0, 4096, fd, 0) >= 0
        || sys::raw4(abi::SYS_WRITE, fd, data.as_ptr() as u64, 1, 0) >= 0
        || sys::close(fd) < 0 || sys::read(fd, &mut data) != -abi::EBADF { return 1; }
    // Duplicates share the open-description position and retain the lease
    // until the final close, but do not grant any additional rights.
    let fd = sys::open(path, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let dup = sys::raw4(abi::SYS_DUP, fd as u64, 0, 0, 0);
    if dup < 0 || sys::read(fd as u64, &mut data[..4]) != 4
        || &data[..4] != b"v12 " || sys::close(fd as u64)<0
        || sys::read(dup as u64, &mut data[..5]) != 5
        || &data[..5] != b"probe" || sys::close(dup as u64)<0 { return 1; }
    // More opens than registry capacity: each close must release its lease.
    for _ in 0..260 {
        let fd = sys::open(path, abi::O_RDONLY);
        if fd < 0 || sys::close(fd as u64) < 0 { return 1; }
    }
    println!("V12_NATIVE_READ_OK");
    0
}

fn v12_exec() -> u8 {
    let spawn = |path: &str| sys::spawn_io_raiz(path, &[path], &[],
        [abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY, abi::FD_KERNEL_LOG], "", "");
    if spawn("/@v12/bin/pie-noexec") != -abi::EACCES
        || spawn("/@v12/bin/pie-missing") >= 0 { return 1; }
    for path in ["/@v12/bin/pie-ok", "/@v12/bin/pie-linked", "/@v12/bin/pie-dlopen"] {
        let pid = spawn(path);
        if pid <= 0 || !matches!(sys::waitpid(pid, 0), Ok(Some((_, abi::WAIT_EXIT, 0)))) {
            println!("V12_EXEC_FAILED path={path} pid={pid}");
            return 1;
        }
    }
    println!("V12_NATIVE_EXEC_OK");
    0
}

fn v12_mmap() -> u8 {
    let fd = sys::open("/@v12/probe", abi::O_RDONLY);
    if fd < 0 { return 1; }
    let fd = fd as u64;
    if sys::mmap(0, 10, fd, 0) >= 0 || sys::mmap(0, 1, fd, 1) >= 0 { return 1; }
    let address = sys::mmap(0, 9, fd, 0);
    if address <= 0 { return 1; }
    let va = address as u64;
    if sys::close(fd) < 0 { return 1; }
    let bytes = unsafe { core::slice::from_raw_parts(va as *const u8, 4096) };
    if &bytes[..9] != b"v12 probe" || bytes[9..].iter().any(|&b| b != 0) { return 1; }
    for prot in [abi::PROT_READ | abi::PROT_WRITE, abi::PROT_READ | abi::PROT_EXEC, 0] {
        if sys::raw4(abi::SYS_MPROTECT, va, 4096, prot, 0) >= 0
            || sys::raw4(abi::SYS_MPROTECT, va+1, 1, prot, 0) >= 0 { return 1; }
    }
    if sys::raw4(abi::SYS_MREMAP, va, 4096, 8192, 0) >= 0
        || sys::raw4(abi::SYS_MUNMAP, va+1, 4096, 0, 0) >= 0
        || sys::raw4(abi::SYS_MUNMAP, va, 4096, 0, 0) < 0 { return 1; }
    println!("V12_NATIVE_MMAP_OK");
    0
}

fn v12_append() -> u8 {
    let path = "/@v12/probe";
    let append = abi::O_WRONLY | abi::O_APPEND;
    if sys::open("/@v12/private", append) != -abi::EACCES
        || sys::open("/@v12/private", abi::O_WRONLY | abi::O_TRUNC) != -abi::EACCES
        || sys::open("/@v12/missing", abi::O_WRONLY | abi::O_TRUNC) != -abi::ENOENT { return 1; }
    // Ordinary create must keep the original inode and content on reopen;
    // truncation must be explicit, and a write-only handle cannot read.
    let scratch = "/@v12/open-flags";
    let fd = sys::open(scratch, abi::O_WRONLY | abi::O_CREAT);
    if fd < 0 || sys::write_all(fd as u64, b"abcdef").is_err()
        || sys::close(fd as u64) < 0 { return 1; }
    let fd = sys::open(scratch, abi::O_WRONLY | abi::O_CREAT);
    let mut scratch_bytes = [0; 6];
    if fd < 0 || sys::read(fd as u64, &mut scratch_bytes) >= 0
        || sys::write_all(fd as u64, b"XY").is_err()
        || sys::close(fd as u64) < 0 { return 1; }
    let fd = sys::open(scratch, abi::O_RDONLY);
    if fd < 0 || sys::read(fd as u64, &mut scratch_bytes) != 6
        || &scratch_bytes != b"XYcdef" || sys::close(fd as u64) < 0 { return 1; }
    let fd = sys::open(scratch, abi::O_WRONLY | abi::O_TRUNC);
    if fd < 0 || sys::write_all(fd as u64, b"z").is_err()
        || sys::close(fd as u64) < 0 { return 1; }
    let fd = sys::open(scratch, abi::O_RDONLY);
    if fd < 0 || sys::read(fd as u64, &mut scratch_bytes) != 1
        || scratch_bytes[0] != b'z' || sys::close(fd as u64) < 0
        || sys::raw4(abi::SYS_UNLINK, scratch.as_ptr() as u64, scratch.len() as u64, 0, 0) != 0 { return 1; }
    let fd = sys::open(path, append);
    if fd < 0 { println!("V12_APPEND_OPEN_FAILED {fd}"); return 1; }
    let fd = fd as u64;
    let mut data = [0u8; 64];
    if sys::read(fd, &mut data) >= 0
        || sys::mmap(0, 1, fd, 0) >= 0
        || sys::write_all(fd, b" appended").is_err()
        || sys::close(fd) < 0 { return 1; }
    let fd = sys::open(path, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let n = sys::read(fd as u64, &mut data);
    if sys::close(fd as u64) < 0 || n != 18 || &data[..18] != b"v12 probe appended" { return 1; }
    // Exclusive create is admitted only by the explicit write fixture.
    let create = append | abi::O_CREAT | abi::O_EXCL;
    let existing = sys::open(path, create);
    let private = sys::open("/@v12/private", create);
    if existing != -abi::EEXIST || private != -abi::EEXIST {
        println!("V12_CREATE_COLLISION_FAILED {existing} {private}"); return 1;
    }
    // Fill only the process FD table using legacy descriptors. The new
    // file must not be published when the FD cannot be admitted.
    // /etc/socker is a container-only marker, absent from the host fixture.
    // build_user writes /etc/soso-release before mkfs_rootfs builds the image.
    let legacy = sys::open("/etc/soso-release", abi::O_RDONLY);
    if legacy < 0 { println!("V12_CREATE_LEGACY_OPEN_FAILED {legacy}"); return 1; }
    let mut copies = alloc::vec::Vec::new();
    loop {
        if copies.try_reserve(1).is_err() {
            println!("V12_CREATE_DUP_BOOKKEEPING_FAILED {}", copies.len()); return 1;
        }
        let copy = sys::raw4(abi::SYS_DUP, legacy as u64, 0, 0, 0);
        if copy == -abi::EMFILE { break; }
        if copy < 0 {
            println!("V12_CREATE_DUP_FAILED {copy}"); return 1;
        }
        copies.push(copy as u64);
    }
    println!("V12_CREATE_FD_EXHAUST_OK duplicates={}", copies.len());
    let exhausted = sys::open("/@v12/no-slot", create);
    if exhausted != -abi::EMFILE {
        println!("V12_CREATE_EXHAUSTION_FAILED {exhausted}"); return 1;
    }
    // Exercise reuse of an interior hole before draining from the tail.
    let middle=copies.len()/2;
    if let Some(&hole)=copies.get(middle){
        if sys::close(hole)<0{return 1;}
        let replacement=sys::raw4(abi::SYS_DUP,legacy as u64,0,0,0);
        if replacement!=hole as i64{return 1;}
    }
    for copy in copies.into_iter().rev() { if sys::close(copy) < 0 { return 1; } }
    println!("V12_CREATE_FD_DRAIN_OK");
    if sys::close(legacy as u64) < 0
        || sys::open("/@v12/no-slot", abi::O_RDONLY) != -abi::ENOENT { return 1; }
    let new = sys::open("/@v12/created", create);
    if new < 0 { println!("V12_CREATE_FAILED {new}"); return 1; }
    if sys::open("/@v12/created", create) != -abi::EEXIST
        || sys::read(new as u64, &mut data) >= 0
        || sys::write_all(new as u64, b"created").is_err()
        || sys::close(new as u64) < 0 { return 1; }
    let read = sys::open("/@v12/created", abi::O_RDONLY);
    if read < 0 || sys::read(read as u64, &mut data) != 7
        || &data[..7] != b"created" || sys::close(read as u64) < 0 { return 1; }
    println!("V12_NATIVE_CREATE_OK");
    // Positioned writes must not silently acquire append semantics.
    let path = "/@v12/positioned";
    let fd = sys::open(path, create);
    if fd < 0 { return 1; }
    let initial = b"abcdef";
    if sys::write_all(fd as u64, initial).is_err()
        || sys::raw4(abi::SYS_PWRITE, fd as u64, initial.as_ptr() as u64, 1, 0) >= 0
        || sys::close(fd as u64) < 0 { return 1; }
    if sys::open("/@v12/private", abi::O_RDWR) != -abi::EACCES { return 1; }
    let fd = sys::open(path, abi::O_RDWR);
    if fd < 0 { return 1; }
    let fd = fd as u64;
    let patch = b"XY";
    let pwrite = |offset| sys::raw4(abi::SYS_PWRITE, fd, patch.as_ptr() as u64, 2, offset);
    if pwrite(2) != 2 || pwrite(7) >= 0
        || sys::write_all(fd, b"Z").is_err()
        || sys::read(fd, &mut data) != 5 || &data[..5] != b"bXYef"
        || sys::raw4(abi::SYS_FTRUNCATE, fd, 8, 0, 0) != 0
        || sys::raw4(abi::SYS_FTRUNCATE, fd, 4, 0, 0) != 0
        || sys::raw4(abi::SYS_FSYNC, fd, 0, 0, 0) != 0
        || sys::close(fd) < 0 { return 1; }
    let fd = sys::open(path, abi::O_RDONLY);
    if fd < 0 || sys::read(fd as u64, &mut data) != 4 || &data[..4] != b"ZbXY"
        || sys::raw4(abi::SYS_PWRITE, fd as u64, patch.as_ptr() as u64, 2, 0) >= 0
        || sys::raw4(abi::SYS_FTRUNCATE, fd as u64, 0, 0, 0) >= 0
        || sys::close(fd as u64) < 0 { return 1; }
    println!("V12_NATIVE_POSITIONED_OK");
    println!("V12_NATIVE_APPEND_OK");
    0
}

fn v12_mutations() -> u8 {
    let path_call = |nr, p: &str| sys::raw4(nr,p.as_ptr() as u64,p.len() as u64,0,0);
    let rename = |old: &str, new: &str| sys::raw4(abi::SYS_RENAME,
        old.as_ptr() as u64,old.len() as u64,new.as_ptr() as u64,new.len() as u64);
    let create = abi::O_WRONLY | abi::O_APPEND | abi::O_CREAT | abi::O_EXCL;
    for p in ["/@v12/native-tree", "/@v12/native-tree/sub", "/@v12/native-empty"] {
        if path_call(abi::SYS_MKDIR,p) != 0 { return 1; }
    }
    for (p, bytes) in [("/@v12/native-tree/sub/data", &b"new"[..]),
        ("/@v12/native-tree/sub/dest", &b"old"[..])] {
        let fd = sys::open(p,create);
        if fd < 0 || sys::write_all(fd as u64,bytes).is_err() || sys::close(fd as u64)<0 { return 1; }
    }
    if rename("/@v12/native-tree","/@v12/native-tree/sub/cycle") >= 0
        || rename("/@v12/native-tree","/native-escape") != -18
        || path_call(abi::SYS_UNLINK,"/@v12/native-tree") != -abi::ENOTEMPTY
        || rename("/@v12/native-tree/sub/data","/@v12/native-tree/sub/dest") != 0
        || rename("/@v12/native-tree","/@v12/native-empty") != 0
        || path_call(abi::SYS_UNLINK,"/@v12/native-empty/sub/dest") != 0
        || path_call(abi::SYS_UNLINK,"/@v12/native-empty/sub") != 0
        || path_call(abi::SYS_UNLINK,"/@v12/native-empty") != 0 { return 1; }
    // cwd must track the original directory through rename, not a new
    // directory created under its old spelling.
    if path_call(abi::SYS_MKDIR,"/@v12/cwd-old") != 0
        || path_call(abi::SYS_CHDIR,"/@v12/cwd-old") != 0
        || rename("/@v12/cwd-old","/@v12/cwd-moved") != 0
        || path_call(abi::SYS_MKDIR,"/@v12/cwd-old") != 0
        || path_call(abi::SYS_MKDIR,"child") != 0 { return 1; }
    let mut cwd = [0u8; 128];
    if sys::raw4(abi::SYS_GETCWD,cwd.as_mut_ptr() as u64,cwd.len() as u64,0,0)<0
        || &cwd[..15] != b"/@v12/cwd-moved" { return 1; }
    if path_call(abi::SYS_UNLINK,"/@v12/cwd-old") != 0
        || path_call(abi::SYS_UNLINK,"child") != 0
        || path_call(abi::SYS_UNLINK,"/@v12/cwd-moved") != 0
        || path_call(abi::SYS_MKDIR,"must-not-rebind") >= 0
        || path_call(abi::SYS_CHDIR,"/") != 0 { return 1; }
    println!("V12_NATIVE_MUTATIONS_OK");
    0
}

fn v12_paths() -> u8 {
    let mut st = abi::Stat::default();
    let stat = |path: &str, st: &mut abi::Stat| sys::raw4(abi::SYS_STAT,
        path.as_ptr() as u64, path.len() as u64, st as *mut _ as u64, 0);
    if stat("/@v12/probe", &mut st) != 0 || st.size != 9
        || stat("/@v12/private", &mut st) != -abi::EACCES
        || stat("/@v12", &mut st) != 0 || st.file_type != abi::FT_DIR { return 1; }
    let path = "/@v12/new";
    if sys::raw4(abi::SYS_MKDIR,path.as_ptr() as u64,path.len() as u64,0,0) != -abi::EROFS { return 1; }
    let fd = sys::open("/@v12", abi::O_RDONLY);
    if fd < 0 { return 1; }
    let fd = fd as u64;
    let mut entry = abi::Dirent::default();
    let mut seen = false;
    let mut count = 0;
    loop {
        let n = sys::raw4(abi::SYS_GETDENTS, fd, &mut entry as *mut _ as u64, abi::DIRENT_SIZE as u64, 0);
        if n == 0 { break; }
        if n != abi::DIRENT_SIZE as i64 || count >= 64 { return 1; }
        if entry.name_bytes() == b"probe" && entry.file_type == abi::FT_FILE { seen = true; }
        count += 1;
    }
    if !seen || sys::close(fd) < 0 { return 1; }
    let chdir = |p: &str| sys::raw4(abi::SYS_CHDIR,p.as_ptr() as u64,p.len() as u64,0,0);
    if chdir("/@v12/bin") != 0 || stat("../probe", &mut st) != 0 || st.size != 9
        || chdir("../..") >= 0 || chdir("..") != 0 || stat("./probe", &mut st) != 0
        || chdir("/") != 0 { return 1; }
    println!("V12_NATIVE_PATH_OK");
    0
}

// Threads share the mapping, not just its backing inode. The parent
// owns this context until every started worker has been joined.
struct SharedModelProbe {
    base: u64,
    expected: [u8; 32],
    ready: core::sync::atomic::AtomicU32,
    start: core::sync::atomic::AtomicU32,
    passed: core::sync::atomic::AtomicU32,
}

extern "C" fn shared_model_worker(arg: u64) {
    use core::sync::atomic::Ordering;
    let probe = unsafe { &*(arg as *const SharedModelProbe) };
    probe.ready.fetch_add(1, Ordering::Release);
    while probe.start.load(Ordering::Acquire) == 0 {
        let _ = sys::sched_yield();
    }
    if probe.start.load(Ordering::Acquire) != 1 { return; }
    for _ in 0..64 {
        for (i, &expected) in probe.expected.iter().enumerate() {
            let at = probe.base + 4080 + i as u64;
            if unsafe { core::ptr::read_volatile(at as *const u8) } != expected {
                return;
            }
        }
        let _ = sys::sched_yield();
    }
    probe.passed.fetch_add(1, Ordering::Release);
}

fn v12_model_shared_probe(path: &str, expected: [u8; 32]) -> bool {
    use core::sync::atomic::{AtomicU32, Ordering};
    let fd = sys::open(path, abi::O_RDONLY);
    if fd < 0 { return false; }
    let base = sys::mmap(0, 8192, fd as u64, 0);
    if sys::close(fd as u64) < 0 || base < 0 { return false; }
    let base = base as u64;
    let probe = SharedModelProbe {
        base, expected,
        ready: AtomicU32::new(0),
        start: AtomicU32::new(0),
        passed: AtomicU32::new(0),
    };
    let mut handles = alloc::vec::Vec::new();
    for _ in 0..4 {
        match libsoso::thread::spawn_que_vuelve(
            shared_model_worker, &probe as *const SharedModelProbe as u64, 64 * 1024
        ) {
            Ok(h) => handles.push(h),
            Err(_) => break,
        }
    }
    let deadline = sys::uptime_ms().saturating_add(10_000);
    while probe.ready.load(Ordering::Acquire) != handles.len() as u32
        && sys::uptime_ms() < deadline {
        let _ = sys::sched_yield();
    }
    // Shared protected mappings cannot be explicitly unmapped yet. Check
    // both guards before releasing the workers into the same lazy pages.
    let ready = handles.len() == 4 && probe.ready.load(Ordering::Acquire) == 4;
    // Make the first page resident before attempting mprotect: a rejected
    // request must preserve its reclaim entry. The second page stays lazy.
    let first_ok = ready && probe.expected[..16].iter().enumerate().all(|(i, &byte)| {
        (unsafe { core::ptr::read_volatile((base + 4080 + i as u64) as *const u8) }) == byte
    });
    let guarded = first_ok && sys::munmap(base, 4096) == -abi::EBUSY
        && sys::mprotect(base, 8192, abi::PROT_READ | abi::PROT_WRITE) < 0;
    probe.start.store(if guarded { 1 } else { 2 }, Ordering::Release);
    let mut joined = true;
    for h in handles {
        if h.join().is_err() { joined = false; }
    }
    let ok = guarded && joined && probe.passed.load(Ordering::Acquire) == 4;
    // The last exiting thread can still hold its kernel Arc briefly after
    // publishing the join word. Do not treat that safe EBUSY as corruption.
    let deadline = sys::uptime_ms().saturating_add(5_000);
    let removed = loop {
        let rc = sys::munmap(base, 8192);
        if rc == 0 { break true; }
        if rc != -abi::EBUSY || sys::uptime_ms() >= deadline { break false; }
        let _ = sys::sched_yield();
    };
    ok && removed
}

// Keep independent virtual aliases resident together, with no explicit
// munmap between passes. This tests the real allocator watermark, rather
// than the deterministic one-page fixture. Requires a sufficiently large
// supplied shard; do not silently substitute the tiny smoke-test model.
fn v12_model_stream_probe(path: &str, size: u64, mib: u64) -> bool {
    const PAGE: u64 = 4096;
    let len = (size.min(64 * 1024 * 1024) / PAGE) * PAGE;
    if len < 16 * 1024 * 1024 {
        println!("V12_MODEL_STREAM_SHARD_TOO_SMALL bytes={len}");
        return false;
    }
    let Some(target) = mib.checked_mul(1024 * 1024) else { return false; };
    let aliases = target.div_ceil(len);
    if aliases == 0 || aliases > 256 { return false; }
    let fd = sys::open(path, abi::O_RDONLY);
    if fd < 0 { return false; }
    let fd = fd as u64;
    let mut expected = alloc::vec::Vec::new();
    if expected.try_reserve_exact((len / PAGE) as usize).is_err() { return false; }
    let mut page = [0u8; PAGE as usize];
    for _ in 0..len / PAGE {
        if sys::read(fd, &mut page) != PAGE as i64 { return false; }
        expected.push([page[0], page[PAGE as usize - 1]]);
    }
    let mut maps = alloc::vec::Vec::new();
    if maps.try_reserve_exact(aliases as usize).is_err() { return false; }
    for _ in 0..aliases {
        let base = sys::mmap(0, len, fd, 0);
        if base < 0 { return false; }
        maps.push(base as u64);
    }
    if sys::close(fd) != 0 { return false; }
    println!("V12_MODEL_STREAM_BEGIN bytes={} aliases={aliases}", aliases * len);
    // Two full sweeps, same order: the first working set exceeds RAM;
    // the second must revisit pages that have already been reclaimed.
    for pass in 0..2 {
        for &base in &maps {
            for (i, &pair) in expected.iter().enumerate() {
                let ptr = (base + i as u64 * PAGE) as *const u8;
                if (unsafe { core::ptr::read_volatile(ptr) }) != pair[0]
                    || (unsafe { core::ptr::read_volatile(ptr.add(PAGE as usize - 1)) }) != pair[1]
                {
                    println!("V12_MODEL_STREAM_MISMATCH pass={pass} page={i}");
                    return false;
                }
            }
        }
        println!("V12_MODEL_STREAM_PASS_OK pass={pass}");
    }
    for base in maps {
        if sys::munmap(base, len) != 0 { return false; }
    }
    true
}

// Pass the discovered model path to a genuinely Linux-marked ELF. Its
// exit status is authoritative even when stdout is not inherited.
fn v12_candidate_models_linux() -> u8 {
    let dir = sys::open("/models", abi::O_RDONLY);
    if dir < 0 { return 1; }
    let mut entry = [abi::Dirent::default(); 1];
    let mut models = alloc::vec::Vec::new();
    loop {
        let n = sys::getdents(dir as u64, &mut entry);
        if n == 0 { break; }
        if n != abi::DIRENT_SIZE as i64 { return 1; }
        if entry[0].file_type != abi::FT_DIR { continue; }
        let Ok(name) = core::str::from_utf8(entry[0].name_bytes()) else { return 1; };
        if name != "." && name != ".." {
            models.push(alloc::format!("/models/{name}/shards"));
        }
    }
    if sys::close(dir as u64) != 0 { return 1; }
    let mut selected = None;
    for shards in models {
        let fd = sys::open(&shards, abi::O_RDONLY);
        if fd < 0 { return 1; }
        loop {
            let n = sys::getdents(fd as u64, &mut entry);
            if n == 0 { break; }
            if n != abi::DIRENT_SIZE as i64 { return 1; }
            if entry[0].file_type != abi::FT_FILE { continue; }
            let Ok(name) = core::str::from_utf8(entry[0].name_bytes()) else { return 1; };
            let path = alloc::format!("{shards}/{name}");
            let mut st = abi::Stat::default();
            if sys::stat(&path, &mut st) != 0 { return 1; }
            if st.size >= 3 * 4096 {
                selected = Some(path);
                break;
            }
        }
        if sys::close(fd as u64) != 0 { return 1; }
        if selected.is_some() { break; }
    }
    let Some(path) = selected else { return 1; };
    let exe = "/bin/v12-linux-models";
    let args = [exe, path.as_str()];
    let stdio = [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG];
    let pid = sys::spawn_io_raiz(exe, &args, &[], stdio, "", "");
    if pid < 0 { println!("V12_LINUX_MODELS_SPAWN_FAILED {pid}"); return 1; }
    match sys::waitpid(pid, 0) {
        Ok(Some((_, abi::WAIT_EXIT, 0))) => {
            println!("V12_CANDIDATE_LINUX_MODELS_OK");
            0
        }
        status => {
            println!("V12_LINUX_MODELS_FAILED {status:?}");
            1
        }
    }
}

fn v12_candidate_models(shared: bool, stream_mib: Option<u64>) -> u8 {
    // The mounted inode, not an on-disk placeholder, must be visible
    // through paginated root getdents. One entry per call catches duplicates
    // and skips at the synthetic entry boundary.
    let mut mount_stat = abi::Stat::default();
    if sys::stat("/models", &mut mount_stat) < 0 || mount_stat.file_type != abi::FT_DIR { return 1; }
    let root = sys::open("/", abi::O_RDONLY);
    if root < 0 { return 1; }
    let mut row = [abi::Dirent::default(); 1];
    let mut seen = 0;
    let mut ended = false;
    for _ in 0..4096 {
        let n = sys::getdents(root as u64, &mut row);
        if n == 0 { ended = true; break; }
        if n != abi::DIRENT_SIZE as i64 { return 1; }
        if row[0].name_bytes() == b"models" {
            if row[0].ino != mount_stat.ino || row[0].file_type != abi::FT_DIR { return 1; }
            seen += 1;
        }
    }
    if !ended || seen != 1 || sys::getdents(root as u64, &mut row) != 0
        || sys::close(root as u64) < 0 { return 1; }
    let dir=sys::open("/models",abi::O_RDONLY);
    if dir<0{return 1;}
    let mut entry=[abi::Dirent::default();1];
    let mut model=None;
    loop {
        let n=sys::getdents(dir as u64,&mut entry);
        if n==0{break;}
        if n!=abi::DIRENT_SIZE as i64{return 1;}
        if entry[0].file_type==abi::FT_DIR && !matches!(entry[0].name_bytes(),b"."|b"..") {
            if let Ok(name)=core::str::from_utf8(entry[0].name_bytes()){
                model=Some(alloc::format!("/models/{name}"));break;
            }
        }
    }
    if sys::close(dir as u64)<0{return 1;}
    let Some(model)=model else{return 1;};
    let path=alloc::format!("{model}/manifest.som");
    let mut st=abi::Stat::default();
    if sys::stat(&path,&mut st)<0 || st.file_type!=abi::FT_FILE || st.size<32
        || sys::open(&path,abi::O_WRONLY)!=-abi::EROFS
        || sys::open(&path,abi::O_RDWR|abi::O_TRUNC)!=-abi::EROFS
        || sys::open("/models/../etc/soso-release",abi::O_RDONLY)>=0 {return 1;}
    if sys::chdir(&model)<0{return 1;}
    let mut parent = abi::Stat::default();
    if sys::stat("..", &mut parent) < 0 || parent.ino != mount_stat.ino
        || sys::stat("manifest.som/..", &mut parent) != -abi::ENOTDIR
        || sys::stat("manifest.som/.", &mut parent) != -abi::ENOTDIR
        || sys::stat("absent-model-navigation-fixture/..", &mut parent) != -abi::ENOENT
        || sys::chdir("..") < 0 || sys::chdir("..") != -abi::EACCES
        || sys::chdir(&model) < 0 { return 1; }
    let fd=sys::open("manifest.som",abi::O_RDONLY);
    if fd<0{return 1;}
    let fd=fd as u64;
    let dup=sys::dup(fd);
    if dup<0{return 1;}
    let mut bytes=[0u8;32];
    let mut desc=abi::Stat::default();
    if sys::fstat(fd,&mut desc)<0 || desc.ino!=st.ino || desc.size!=st.size
        || sys::read(fd,&mut bytes[..16])!=16
        || sys::read(dup as u64,&mut bytes[16..])!=16{return 1;}
    let map=sys::mmap(0,32,fd,0);
    if map<0{return 1;}
    // An untouched protected mapping is not a valid syscall output
    // buffer, and faulting it in must not grant write access either.
    if sys::raw4(abi::SYS_FSTAT, fd, map as u64, 0, 0) != -abi::EFAULT {
        return 1;
    }
    if unsafe { core::ptr::read_volatile(map as *const u8) } != bytes[0]
        || sys::raw4(abi::SYS_FSTAT, fd, map as u64, 0, 0) != -abi::EFAULT
        || sys::raw4(abi::SYS_READ, fd, map as u64, 1, 0) != -abi::EFAULT {
        return 1;
    }
    if sys::close(fd)<0 || sys::close(dup as u64)<0{return 1;}
    let mapped=unsafe{core::slice::from_raw_parts(map as *const u8,32)};
    if mapped!=bytes || unsafe{core::ptr::read_volatile((map as *const u8).add(32))}!=0
        || sys::mprotect(map as u64,4096,abi::PROT_READ|abi::PROT_WRITE)>=0
        || sys::mprotect(map as u64,4096,abi::PROT_READ|abi::PROT_EXEC)>=0
        || sys::mremap(map as u64,4096,8192,0)>=0
        || sys::munmap(map as u64,32)<0 || sys::chdir("/")<0{return 1;}
    // Find a real shard rather than assuming a model name. Exercise
    // nonsequential faults, a hole in the middle and FD-independent lifetime.
    let shards=alloc::format!("{model}/shards");
    let dir=sys::open(&shards,abi::O_RDONLY);
    if dir<0{return 1;}
    let mut largest=None;
    loop {
        let n=sys::getdents(dir as u64,&mut entry);
        if n==0{break;}
        if n!=abi::DIRENT_SIZE as i64{return 1;}
        if entry[0].file_type!=abi::FT_FILE{continue;}
        let Ok(name)=core::str::from_utf8(entry[0].name_bytes())else{return 1;};
        let path=alloc::format!("{shards}/{name}");
        let mut st=abi::Stat::default();
        if sys::stat(&path,&mut st)<0{return 1;}
        if st.size>=3*4096 && largest.as_ref().is_none_or(|(_,size):&(alloc::string::String,u64)|st.size>*size) {
            largest=Some((path,st.size));
        }
    }
    if sys::close(dir as u64)<0{return 1;}
    let Some((path,size))=largest else{return 1;};
    if let Some(mib) = stream_mib {
        if !v12_model_stream_probe(&path, size, mib) { return 1; }
        println!("V12_CANDIDATE_MODELS_STREAM_OK");
        return 0;
    }
    let len=(size.min(64*1024*1024)/4096)*4096;
    let fd=sys::open(&path,abi::O_RDONLY);
    if fd<0{return 1;}
    let fd=fd as u64;
    let mut first=[0u8;32];
    let mut last=[0u8;32];
    if sys::read(fd,&mut first)!=32
        || sys::seek(fd,(len-4096) as i64,0)!=(len-4096) as i64
        || sys::read(fd,&mut last)!=32{return 1;}
    let base=sys::mmap(0,len,fd,0);
    if base<0 || sys::close(fd)<0{return 1;}
    let base=base as u64;
    // Volatile reads make the post-eviction access observable even with
    // LTO: reusing the first comparison could hide a missing refill.
    let matches_page = |va: u64, expected: &[u8; 32]| {
        expected.iter().enumerate().all(|(i, &byte)| {
            (unsafe { core::ptr::read_volatile((va as *const u8).add(i)) }) == byte
        })
    };
    // Touch the last page first: the integrity check must not depend on
    // a previous fault in the first page of the extent.
    if !matches_page(base+len-4096, &last) || !matches_page(base, &first) {
        return 1;
    }
    if sys::munmap(base+4096,4096)<0
        || !matches_page(base+len-4096, &last)
        // The physical-pressure fixture may now have reclaimed the first
        // page. Re-read it before removing its mapping.
        || !matches_page(base, &first)
        || sys::munmap(base,4096)<0 || sys::munmap(base+8192,len-8192)<0{return 1;}
    // Map a nonzero file offset and a partial final page. Remove the
    // first virtual page before faulting the second: the surviving region
    // must keep its file offset and original requested byte boundary.
    let fd = sys::open(&path, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let fd = fd as u64;
    let mut expected = [0u8; 17];
    if sys::seek(fd, 8192, 0) != 8192 || sys::read(fd, &mut expected) != 17 {
        return 1;
    }
    let partial = sys::mmap(0, 4096 + 17, fd, 4096);
    if partial < 0 || sys::close(fd) < 0 { return 1; }
    let partial = partial as u64;
    if sys::munmap(partial, 4096) < 0 { return 1; }
    let tail = (partial + 4096) as *const u8;
    if unsafe { core::slice::from_raw_parts(tail, 17) } != expected
        || unsafe { core::slice::from_raw_parts(tail.add(17), 4096 - 17) }
            .iter().any(|&b| b != 0)
        || sys::munmap(partial + 4096, 4096) < 0 {
        return 1;
    }
    // Copyin from two untouched pages of an immutable model mapping:
    // the write must prefault both pages and preserve the source bytes.
    let fd = sys::open(&path, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let fd = fd as u64;
    let mut cross = [0u8; 32];
    if sys::seek(fd, 4080, 0) != 4080 || sys::read(fd, &mut cross) != 32 {
        return 1;
    }
    let mapping = sys::mmap(0, 8192, fd, 0);
    if mapping < 0 || sys::close(fd) < 0 { return 1; }
    let output = alloc::format!("/v12-model-copy-{}", sys::getpid());
    let out = sys::open(&output, abi::O_RDWR | abi::O_CREAT | abi::O_EXCL);
    if out < 0 { return 1; }
    let out = out as u64;
    let mut copied = [0u8; 32];
    let ok = sys::raw4(abi::SYS_WRITE, out, mapping as u64 + 4080, 32, 0) == 32
        && sys::seek(out, 0, 0) == 0
        && sys::read(out, &mut copied) == 32
        && copied == cross;
    let closed = sys::close(out) == 0;
    let removed = sys::unlink(&output) == 0;
    let unmapped = sys::munmap(mapping as u64, 8192) == 0;
    if !(ok && closed && removed && unmapped) { return 1; }
    println!("V12_CANDIDATE_MODELS_COPYIN_OK");
    if shared {
        if !v12_model_shared_probe(&path, cross) { return 1; }
        println!("V12_CANDIDATE_MODELS_SHARED_OK");
    }
    println!("V12_CANDIDATE_MODELS_LAZY_OK bytes={len}");
    println!("V12_CANDIDATE_MODELS_IO_OK");
    0
}

// Independent address spaces repeatedly fault the same immutable backing.
fn v12_candidate_models_concurrent() -> u8 {
    let exe = "/bin/socker-prueba";
    let args = [exe, "v12-candidate-models"];
    let stdio = [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG];
    for _ in 0..3 {
        let first = sys::spawn_io_raiz(exe, &args, &[], stdio, "", "");
        if first < 0 { return 1; }
        let second = sys::spawn_io_raiz(exe, &args, &[], stdio, "", "");
        let a = sys::waitpid(first, 0);
        if second < 0 { return 1; }
        let b = sys::waitpid(second, 0);
        if !matches!(a, Ok(Some((_, abi::WAIT_EXIT, 0))))
            || !matches!(b, Ok(Some((_, abi::WAIT_EXIT, 0))))
        {
            return 1;
        }
    }
    println!("V12_CANDIDATE_MODELS_CONCURRENT_OK");
    0
}

// Run actual distributed binaries, not equivalent syscalls in the test.
// Child exit status and file contents must both be correct.
fn v12_candidate_native_apps() -> u8 {
    let dir = alloc::format!("/tmp/v12-apps-{}", sys::getpid());
    let src = alloc::format!("{dir}/source");
    let dst = alloc::format!("{dir}/copy");
    let moved = alloc::format!("{dir}/moved");
    let piped = alloc::format!("{dir}/pipe");
    let listing = alloc::format!("{dir}/listing");
    let overridden = alloc::format!("{dir}/overridden");
    let diverted = alloc::format!("{dir}/diverted");
    let empty = alloc::format!("{dir}/empty");
    let stdio = [abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_CLOSED, abi::FD_KERNEL_LOG];
    let run = |exe: &str, args: &[&str]| {
        let pid = sys::spawn_io_raiz(exe, args, &[], stdio, "", "");
        let ok = pid > 0 && matches!(sys::waitpid(pid, 0), Ok(Some((_, abi::WAIT_EXIT, 0))));
        if !ok { println!("V12_NATIVE_APP_FAILED {exe}"); }
        ok
    };
    if !run("/bin/mkdir", &["/bin/mkdir", &dir]) { return 1; }
    let fd = sys::open(&src, abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL);
    if fd < 0 { return 1; }
    let mut payload = [0u8; 12 * 1024 + 17];
    for (i, b) in payload.iter_mut().enumerate() { *b = (i.wrapping_mul(31) ^ (i >> 8)) as u8; }
    let written = sys::write_all(fd as u64, &payload).is_ok();
    let closed = sys::close(fd as u64) == 0;
    if !written || !closed
        || !run("/bin/cp", &["/bin/cp", &src, &dst])
        || !run("/bin/mv", &["/bin/mv", &dst, &moved])
        || sys::open(&dst, abi::O_RDONLY) != -abi::ENOENT
    { return 1; }
    let cmd = alloc::format!(
        "cat < {moved} | cat > {piped} && echo v12-tail >> {piped} && ls {dir} > {listing}"
    );
    if !run("/bin/sosh", &["/bin/sosh", "-c", &cmd]) { return 1; }
    // A replacement stdin must release the unused reader before opening
    // the file; a replacement stdout must release the unused writer so
    // the downstream cat reaches EOF instead of waiting on the shell.
    let cmd = alloc::format!(
        "echo ignored | cat < {src} > {overridden} && echo v12-tail 1>&2 2> {diverted} | cat > {empty}"
    );
    if !run("/bin/sosh", &["/bin/sosh", "-c", &cmd]) { return 1; }
    let exact = |path: &str, expected: &[u8]| {
        let fd = sys::open(path, abi::O_RDONLY);
        if fd < 0 { return false; }
        let mut buf = [0u8; 32];
        let n = sys::read(fd as u64, &mut buf);
        let matches = n >= 0 && n as usize <= buf.len() && &buf[..n as usize] == expected;
        let eof = sys::read(fd as u64, &mut buf) == 0;
        let closed = sys::close(fd as u64) == 0;
        matches && eof && closed
    };
    if !exact(&diverted, b"v12-tail\n") || !exact(&empty, b"") { return 1; }
    let verify = |path: &str, suffix: &[u8]| {
        let fd = sys::open(path, abi::O_RDONLY);
        if fd < 0 { return false; }
        let mut buf = [0u8; 1024];
        let mut off = 0usize;
        let mut ok = true;
        loop {
            let n = sys::read(fd as u64, &mut buf);
            if n < 0 { ok = false; break; }
            if n == 0 { break; }
            for &b in &buf[..n as usize] {
                let expected = if off < payload.len() { payload.get(off) }
                    else { suffix.get(off - payload.len()) };
                if expected != Some(&b) { ok = false; break; }
                off += 1;
            }
            if !ok { break; }
        }
        let closed = sys::close(fd as u64) == 0;
        ok && closed && off == payload.len() + suffix.len()
    };
    let fd = sys::open(&listing, abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut text = [0u8; 1024];
    let n = sys::read(fd as u64, &mut text);
    let closed = sys::close(fd as u64) == 0;
    if n <= 0 || !closed { return 1; }
    let Ok(listed) = core::str::from_utf8(&text[..n as usize]) else { return 1; };
    if !["source", "moved", "pipe"].iter().all(|name|
        listed.lines().any(|line| line.split_whitespace().last() == Some(*name)))
        || !verify(&src, b"") || !verify(&moved, b"") || !verify(&piped, b"v12-tail\n")
        || !verify(&overridden, b"")
        || !run("/bin/soso-std-test", &["/bin/soso-std-test"])
        || !run("/bin/rm", &["/bin/rm", "-r", &dir])
        || sys::open(&dir, abi::O_RDONLY) != -abi::ENOENT
    { return 1; }
    println!("V12_CANDIDATE_NATIVE_APPS_OK");
    0
}

// Test the real listener and its per-connection executable on loopback.
// An invalid destination is rejected by the child before any DNS or
// outbound connection. This is service readiness, not a TLS handshake.
fn v12_candidate_tls() -> u8 {
    let addr = sys::sock_addr(127, 0, 0, 1, 7443);
    let deadline = sys::uptime_ms().saturating_add(15_000);
    let fd = loop {
        let rc = sys::tcp_connect(&addr, 1000);
        if rc >= 0 { break rc as u64; }
        if sys::uptime_ms() >= deadline { return 1; }
        let _ = sys::sleep_ms(100);
    };
    let expected = b"ERR destino inv\xc3\xa1lido\n";
    let mut response = [0u8; 64];
    let mut used = 0usize;
    let mut ok = sys::write_all(fd, b"localhost:0\n").is_ok();
    while ok && used < response.len() {
        let n = sys::read_timeout(fd, &mut response[used..], 5000);
        if n <= 0 { ok = false; break; }
        used += n as usize;
        if response[..used].contains(&b'\n') { break; }
    }
    let closed = sys::close(fd) == 0;
    if !ok || !closed || &response[..used] != expected {
        println!("V12_CANDIDATE_TLS_BAD_RESPONSE bytes={used}");
        return 1;
    }
    println!("V12_CANDIDATE_TLS_SERVICE_OK");
    0
}

/// After the installed-root desktop probe exits, an ordinary SSH child
/// must be able to acquire every PTY and the old WM listener again.
fn v12_candidate_desktop_reuse() -> u8 {
    // All eight PTYs must be free. Duplicate a master, close its original
    // and prove the slot cannot be allocated while the copy survives.
    let mut masters = [0u64; 8];
    let mut slots = 0u16;
    for fd in &mut masters {
        let Ok((master, slot)) = sys::pty_open() else { return 1; };
        if slot >= 8 || slots & (1u16 << slot) != 0 { return 1; }
        slots |= 1u16 << slot;
        *fd = master;
    }
    if slots != 0xff || sys::pty_open() != Err(-abi::EMFILE) { return 1; }
    let dup = sys::dup(masters[0]);
    if dup < 0 || sys::close(masters[0]) < 0
        || sys::pty_resize(dup as u64, 81, 25) < 0
        || sys::pty_open() != Err(-abi::EMFILE) { return 1; }
    if sys::close(dup as u64) < 0 { return 1; }
    let Ok((replacement, _)) = sys::pty_open() else { return 1; };
    masters[0] = replacement;
    // A dup2 onto another master releases only the replaced slot.
    if sys::dup2(masters[0], masters[1]) != masters[1] as i64 { return 1; }
    let Ok((extra, _)) = sys::pty_open() else { return 1; };
    if sys::pty_open() != Err(-abi::EMFILE) { return 1; }
    if sys::close(extra) < 0 { return 1; }
    for fd in masters { if sys::close(fd) < 0 { return 1; } }
    // Same port as proto.sal::puerto_wm; no display capability is required
    // to reclaim an ordinary listener after the test desktop has exited.
    let listener = sys::tcp_listen(7430);
    if listener < 0 || sys::close(listener as u64) < 0 { return 1; }
    if sys::raw4(abi::SYS_FB_SET_MODE,0,0,0,0) != -abi::EPERM { return 1; }
    println!("V12_CANDIDATE_DESKTOP_REUSE_OK");
    0
}

fn v12_candidate_credentials() -> u8 {
    // An authenticated SSH session and its ordinary child must never
    // inherit PID 0's raw disk or host-update capabilities.
    for nr in [abi::SYS_DISK_READ,abi::SYS_DISK_WRITE,abi::SYS_LOG_READ,
        abi::SYS_SOM_BEGIN,abi::SYS_SOM_SCRATCH_ALLOC,abi::SYS_FB_INFO,
        abi::SYS_FB_SET_MODE,abi::SYS_FB_PRESENT,abi::SYS_INPUT_POLL,
        abi::SYS_GPU_INFO,abi::SYS_GPU_ALLOC,abi::SYS_GPU_SUBMIT,abi::SYS_AUDIO_OPEN] {
        if sys::raw4(nr,0,0,0,0)!=-abi::EPERM {
            println!("V12_CANDIDATE_CAPABILITY_LEAK {nr}");
            return 1;
        }
    }
    let mut st=abi::Stat::default();
    if sys::stat("/etc/soso-release",&mut st)<0 {return 1;}
    println!("V12_CANDIDATE_CREDENTIALS_OK");
    0
}

fn v12_root() -> u8 {
    // No host capabilities, despite UID 0. No legacy root exists.
    if sys::raw4(abi::SYS_DISK_WRITE,0,0,0,0) != -abi::EPERM
        || sys::open("/private", abi::O_RDONLY) != -abi::EACCES
        || sys::open("/probe", abi::O_RDWR) != -abi::EROFS
        || sys::open("/probe", abi::O_WRONLY | abi::O_APPEND) != -abi::EROFS { return 1; }
    let fd = sys::open("/probe", abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut data = [0u8; 16];
    if sys::read(fd as u64, &mut data) != 9 || &data[..9] != b"v12 probe"
        || sys::close(fd as u64) < 0 { return 1; }
    println!("V12_ROOT_RING3_OK");
    0
}

fn v12_root_write() -> u8 {
    // Primary v12, with no legacy filesystem and no host capabilities.
    if sys::raw4(abi::SYS_DISK_WRITE,0,0,0,0) != -abi::EPERM
        || sys::open("/private", abi::O_RDONLY) != -abi::EACCES
        || sys::open("/private", abi::O_RDWR) != -abi::EACCES { return 1; }
    let mkdir = |p: &str| sys::raw4(abi::SYS_MKDIR,p.as_ptr() as u64,p.len() as u64,0,0);
    let chdir = |p: &str| sys::raw4(abi::SYS_CHDIR,p.as_ptr() as u64,p.len() as u64,0,0);
    let rename = |old: &str,new: &str| sys::raw4(abi::SYS_RENAME,
        old.as_ptr() as u64,old.len() as u64,new.as_ptr() as u64,new.len() as u64);
    if mkdir("/state") != 0 || chdir("/state") != 0 { return 1; }
    let flags = abi::O_WRONLY | abi::O_APPEND | abi::O_CREAT | abi::O_EXCL;
    let fd = sys::open("temporary", flags);
    if fd < 0 || sys::write_all(fd as u64,b"root v12 durable").is_err()
        || sys::close(fd as u64)<0 || rename("temporary","result") != 0 { return 1; }
    let fd = sys::open("./result",abi::O_RDWR);
    if fd < 0 || sys::raw4(abi::SYS_FTRUNCATE,fd as u64,20,0,0) != 0
        || sys::raw4(abi::SYS_FSYNC,fd as u64,0,0,0) != 0
        || sys::close(fd as u64)<0 { return 1; }
    let mut bytes=[0xff;20];
    let fd=sys::open("result",abi::O_RDONLY);
    if fd<0 || sys::read(fd as u64,&mut bytes)!=20 || &bytes[..16]!=b"root v12 durable"
        || bytes[16..].iter().any(|&b|b!=0) || sys::close(fd as u64)<0 { return 1; }
    let result = "result";
    if sys::raw4(abi::SYS_CHMOD,result.as_ptr() as u64,result.len() as u64,0o640,0)!=0
        || sys::raw4(abi::SYS_CHOWN,result.as_ptr() as u64,result.len() as u64,u64::MAX,0)!=0
        || sys::raw4(abi::SYS_CHOWN,result.as_ptr() as u64,result.len() as u64,1000,0)>=0
        || sys::raw4(abi::SYS_CHOWN_ADMIN,result.as_ptr() as u64,result.len() as u64,1000,0)!=-abi::EPERM
        || sys::raw4(abi::SYS_CHMOD,result.as_ptr() as u64,result.len() as u64,0o600,0)!=0 { return 1; }
    let marker = sys::open("/.v12-large",abi::O_RDONLY);
    if marker >= 0 {
        let mut data = [0;5];
        if sys::read(marker as u64,&mut data)!=5 || &data!=b"large" || sys::close(marker as u64)<0 { return 1; }
        let fd = sys::open("/d19/f899",abi::O_RDONLY);
        if fd<0 || sys::read(fd as u64,&mut data)!=0 || sys::close(fd as u64)<0 { return 1; }
        let dir = sys::open("/d19",abi::O_RDONLY);
        if dir<0 { return 1; }
        let mut entry = abi::Dirent::default();
        let mut count=0;
        loop {
            let n=sys::raw4(abi::SYS_GETDENTS,dir as u64,&mut entry as *mut _ as u64,abi::DIRENT_SIZE as u64,0);
            if n==0 {break;}
            if n!=abi::DIRENT_SIZE as i64 || count>=900 {return 1;}
            count+=1;
        }
        if count!=900 || sys::close(dir as u64)<0 {return 1;}
        println!("V12_LARGE_ROOT_OK");
    } else if marker != -abi::ENOENT { return 1; }
    println!("V12_ROOT_WRITE_RING3_OK");
    0
}

fn v12_root_crash() -> u8 {
    // All cases publish exactly one transaction; the host controls the
    // selected operation through an immutable fixture file.
    let fd = sys::open("/.v12-op", abi::O_RDONLY);
    let mut op = [0u8; 2];
    if fd < 0 || sys::read(fd as u64, &mut op) != 2 || sys::close(fd as u64)<0 { return 1; }
    let one = |nr, p: &str, arg| sys::raw4(nr,p.as_ptr() as u64,p.len() as u64,arg,0);
    let pair = |nr, a: &str, b: &str| sys::raw4(nr,a.as_ptr() as u64,a.len() as u64,b.as_ptr() as u64,b.len() as u64);
    let result = match &op {
        b"00" => pair(abi::SYS_RENAME,"/cut-source","/cut-dest"),
        b"01" => {
            let fd = sys::open("/cut-new", abi::O_WRONLY | abi::O_APPEND | abi::O_CREAT | abi::O_EXCL);
            if fd < 0 { fd } else { sys::close(fd as u64) }
        }
        b"02" => one(abi::SYS_UNLINK,"/cut-source",0),
        b"03" => one(abi::SYS_MKDIR,"/cut-newdir",0),
        b"04" => one(abi::SYS_UNLINK,"/cut-empty",0),
        b"05" => pair(abi::SYS_SYMLINK,"/cut-source","/cut-sym"),
        b"06" => pair(abi::SYS_LINK,"/cut-source","/cut-hard"),
        b"07" => one(abi::SYS_CHMOD,"/cut-source",0o640),
        b"08" => sys::raw4(abi::SYS_CHOWN,"/cut-source".as_ptr() as u64,
            "/cut-source".len() as u64, 0, 0),
        b"09" => {
            let fd = sys::open("/cut-source", abi::O_RDWR);
            if fd < 0 { fd } else {
                let n = sys::raw4(abi::SYS_PWRITE,fd as u64,b"X".as_ptr() as u64,1,1);
                if n != 1 || sys::close(fd as u64)<0 { -1 } else { 0 }
            }
        }
        b"10" => one(abi::SYS_TRUNCATE,"/cut-source",5000),
        b"11" => pair(abi::SYS_RENAME,"/cut-dir","/cut-empty"),
        b"12" => one(abi::SYS_TRUNCATE,"/cut-source",1),
        b"13" => {
            let fd = sys::open("/cut-source", abi::O_WRONLY | abi::O_APPEND);
            if fd < 0 { fd } else {
                let n = sys::write_all(fd as u64,b"append");
                if n.is_err() || sys::close(fd as u64)<0 { -1 } else { 0 }
            }
        }
        _ => return 1,
    };
    if result != 0 { return 1; }
    println!("V12_CUT_COMPLETE");
    0
}

/// Ring3 host verifies shared-image guards, including a writer opened
/// before admission. Two overlays have disjoint uppers and one lower.
fn v12_root_overlay()->u8 {
    let stdio=[abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_KERNEL_LOG];
    let exe="/bin/socker-prueba";
    let host_fd=sys::open("/overlay-base/sub/data",abi::O_RDWR);
    if host_fd<0 {return 1;}
    let hold=sys::spawn_io_raiz(exe,&[exe,"v12-namespace-hold"],&[],stdio,"",
        "/overlay-a\n/overlay-base");
    if hold<0 {println!("V12_OVERLAY_HOLD_FAIL {hold}");return 1;}
    let pwrite=||sys::raw4(abi::SYS_PWRITE,host_fd as u64,b"X".as_ptr() as u64,1,0);
    if pwrite()!=-abi::EROFS || sys::open("/overlay-base/sub/data",abi::O_RDWR)!=-abi::EROFS {
        return 1;
    }
    let second=sys::spawn_io_raiz("socker-prueba",&[exe,"v12-overlay-guest"],&["PATH=bin"],stdio,"",
        "/overlay-b\n/overlay-base");
    if second<0 || !matches!(sys::waitpid(second,0),Ok(Some((_,abi::WAIT_EXIT,0)))) {
        println!("V12_OVERLAY_GUEST_FAIL {second}");return 1;
    }
    // The remaining namespace keeps the shared lower frozen.
    if pwrite()!=-abi::EROFS {return 1;}
    let release=sys::open("/overlay-a/release",abi::O_WRONLY|abi::O_CREAT|abi::O_EXCL);
    if release<0 || sys::close(release as u64)<0 {return 1;}
    if !matches!(sys::waitpid(hold,0),Ok(Some((_,abi::WAIT_EXIT,0)))) {return 1;}
    // Last release makes the prior host lease writable again.
    if pwrite()!=1 || sys::close(host_fd as u64)<0 {return 1;}
    let fd=sys::open("/overlay-b/moved/data",abi::O_RDONLY);
    let mut buf=[0;5];
    if fd<0 || sys::read(fd as u64,&mut buf)!=5 || &buf!=b"upper"
        || sys::close(fd as u64)<0 {return 1;}
    println!("V12_OVERLAY_HOST_OK");
    v12_socker()
}

/// The real `sosh` and `socker` on a v12 root, driven like an SSH session:
/// uid 0 without capabilities. Every step runs through `sosh -c`, which asks
/// for ContainerAdmin; the kernel grants it to the exact `/bin/socker` only.
fn v12_socker()->u8 {
    if sys::raw4(abi::SYS_CAP_DROP,abi::CAP_ALL,0,0,0)!=0 {println!("V12_SOCKER_FAIL cap-drop");return 1;}
    // Exit status and stdout of a program, read to the end of its pipe.
    let ejecutar=|argv:&[&str]|->(i64,alloc::string::String) {
        let Ok((lee,escribe))=sys::pipe() else {return (-1,"pipe".into());};
        let pid=sys::spawn_io_full(argv[0],argv,&["PATH=/bin"],
            [abi::FD_INHERIT_TTY,escribe,abi::FD_INHERIT_TTY,abi::FD_KERNEL_LOG]);
        let _=sys::close(escribe);
        let mut salida=alloc::vec::Vec::new();
        let mut buf=[0u8;512];
        while pid>=0 {
            let n=sys::read(lee,&mut buf);
            if n==-abi::EINTR {continue;}
            if n<=0 {break;}
            salida.extend_from_slice(&buf[..n as usize]);
        }
        let _=sys::close(lee);
        let codigo=if pid<0 {pid} else {match sys::waitpid(pid,0) {
            Ok(Some((_,abi::WAIT_EXIT,c)))=>c as i64,
            Ok(_)=>-1000,
            Err(e)=>e,
        }};
        (codigo,alloc::string::String::from_utf8_lossy(&salida).into_owned())
    };
    // `sosh -c` gives its programs the terminal, not its own pipe, so each
    // step writes to a file: also what a script on a v12 host would do.
    let sesion=|orden:&str|->(i64,alloc::string::String) {
        let linea=alloc::format!("{orden} > /tmp/salida");
        let (codigo,propia)=ejecutar(&["/bin/sosh","-c",&linea]);
        let fd=sys::open("/tmp/salida",abi::O_RDONLY);
        if fd<0 {return (codigo,alloc::format!("{propia}[no output file {fd}]"));}
        let mut salida=propia.into_bytes();
        let mut buf=[0u8;512];
        loop {
            let n=sys::read(fd as u64,&mut buf);
            if n==-abi::EINTR {continue;}
            if n<=0 {break;}
            salida.extend_from_slice(&buf[..n as usize]);
        }
        let _=sys::close(fd as u64);
        (codigo,alloc::string::String::from_utf8_lossy(&salida).into_owned())
    };
    let paso=|orden:&str,contiene:&str|->bool {
        let (codigo,salida)=sesion(orden);
        let bien=codigo==0 && salida.contains(contiene);
        println!("V12_SOCKER_{} [{orden}] code={codigo} output={salida:?}",if bien {"STEP"} else {"FAIL"});
        bien
    };
    let espera=|orden:&str,cumple:&dyn Fn(&str)->bool|->bool {
        let fin=sys::uptime_ms()+90_000;
        loop {
            let (codigo,salida)=sesion(orden);
            if codigo==0 && cumple(&salida) {println!("V12_SOCKER_STEP [{orden}] wait");return true;}
            if sys::uptime_ms()>=fin {
                println!("V12_SOCKER_FAIL [{orden}] timeout code={codigo} output={salida:?}");
                return false;
            }
            sys::sleep_ms(200);
        }
    };
    let activo=|s:&str|s.lines().any(|l|l.trim()=="dos");
    let listo=|s:&str|s.contains("V12_SOCKER_SERVICIO hola");
    let reanudado=|s:&str|s.contains("V12_SOCKER_SERVICIO otra");
    // No image: the container's own tree plus a named volume.
    if !paso("socker volumen crear datos","datos")
        || !paso("socker run --red compartida --name uno -v datos:/datos soso-minimal /bin/socker-prueba v12-socker-dentro","V12_SOCKER_DENTRO")
        // An image with COPY and RUN, then a detached container over it.
        || !paso("socker build -t imagen /contexto","imagen")
        || !paso("socker run -d --red compartida --name dos imagen /bin/socker-prueba v12-socker-servicio","")
        || !espera("socker logs dos",&listo)
        || !paso("socker ps -q","dos")
        || !paso("socker exec dos /bin/cat /hecho","construido")
        // Same image at once, while the first container writes to its log.
        || !paso("socker run --red compartida --name tres imagen /bin/cat /hola","hola") {return 1;}
    // The same binary without a grant can neither start nor stop anything.
    for argv in [&["/bin/socker","stop","dos"][..],
        &["/bin/socker","run","--red","compartida","--name","cuatro","imagen","/bin/cat","/hola"][..]] {
        let (codigo,salida)=ejecutar(argv);
        if codigo==0 {println!("V12_SOCKER_FAIL ungranted {argv:?} output={salida:?}");return 1;}
    }
    if !paso("socker ps -q","dos") || !paso("socker stop dos","dos")
        || !espera("socker ps -q",&|s|!activo(s))
        || !paso("socker start dos","") || !espera("socker logs dos",&reanudado)
        || !paso("socker rm -f dos","dos") || !paso("socker rm uno","uno")
        || !paso("socker rm tres","tres") || !paso("socker rm cuatro","cuatro") {return 1;}
    println!("V12_SOCKER_OK");
    0
}

/// Inside a container without an image: confined, with its volume.
fn v12_socker_dentro()->u8 {
    if sys::getpid()!=1 || sys::open("/outside",abi::O_RDONLY)>=0
        || sys::open("/var/volumenes/datos",abi::O_RDONLY)>=0 {return 1;}
    let fd=sys::open("/datos/hecho",abi::O_WRONLY|abi::O_CREAT|abi::O_EXCL);
    if fd<0 || sys::write_all(fd as u64,b"guardado").is_err() || sys::close(fd as u64)<0 {return 1;}
    println!("V12_SOCKER_DENTRO");
    0
}

/// A detached service: changes its own copy of an image file, logs it once
/// and then a line every second until somebody stops it.
fn v12_socker_servicio()->u8 {
    let mut buf=[0u8;4];
    let fd=sys::open("/hola",abi::O_RDONLY);
    if fd<0 || sys::read(fd as u64,&mut buf)!=4 || sys::close(fd as u64)<0 {return 1;}
    // A second start finds what the first one wrote in its own layer.
    let antes=match &buf {b"hola"=>"hola",b"otra"=>"otra",_=>return 1};
    let fd=sys::open("/hola",abi::O_WRONLY|abi::O_CREAT|abi::O_TRUNC);
    if fd<0 || sys::write_all(fd as u64,b"otra").is_err() || sys::close(fd as u64)<0 {return 1;}
    println!("V12_SOCKER_SERVICIO {antes}");
    for n in 0..600 {
        sys::sleep_ms(1000);
        println!("tic {n}");
    }
    0
}

fn v12_overlay_guest()->u8 {
    let one=|nr,p:&str,arg|sys::raw4(nr,p.as_ptr() as u64,p.len() as u64,arg,0);
    let pair=|nr,a:&str,b:&str|sys::raw4(nr,a.as_ptr() as u64,a.len() as u64,b.as_ptr() as u64,b.len() as u64);
    for p in ["/outside","/../outside","/overlay-base/sub/data","/.soso-v12-whiteouts"] {
        if sys::open(p,abi::O_RDONLY)>=0 {return 1;}
    }
    let mut buf=[0;5];
    let fd=sys::open("/link",abi::O_RDONLY);
    if fd<0 || sys::read(fd as u64,&mut buf)!=5 || &buf!=b"lower" || sys::close(fd as u64)<0 {return 1;}
    let fd=sys::open("/sub/data",abi::O_RDWR);
    if fd<0 || sys::raw4(abi::SYS_PWRITE,fd as u64,b"upper".as_ptr() as u64,5,0)!=5
        || sys::close(fd as u64)<0 {return 1;}
    if one(abi::SYS_UNLINK,"/sub/hidden",0)!=0 || sys::open("/sub/hidden",abi::O_RDONLY)>=0
        || one(abi::SYS_MKDIR,"/sub/newdir",0)!=0
        || one(abi::SYS_CHMOD,"/sub/data",0o600)!=0
        || pair(abi::SYS_LINK,"/sub/data","/sub/alias")!=0 {return 1;}
    if one(abi::SYS_CHDIR,"/sub",0)!=0 || pair(abi::SYS_RENAME,"/sub","/moved")!=0 {
        return 1;
    }
    // cwd must track the upper inode after the rename, not the old name.
    let fd=sys::open("data",abi::O_RDONLY);
    if fd<0 || sys::read(fd as u64,&mut buf)!=5 || &buf!=b"upper"
        || sys::close(fd as u64)<0 {return 1;}
    if sys::open("/sub/data",abi::O_RDONLY)>=0 || sys::open("/moved/hidden",abi::O_RDONLY)>=0 {return 1;}
    let exe="/bin/socker-prueba";
    let stdio=[abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_KERNEL_LOG];
    let pid=sys::spawn_io_raiz("socker-prueba",&[exe,"v12-namespace-path-leaf"],
        &["PATH=../bin"],stdio,"","");
    if pid<0 || !matches!(sys::waitpid(pid,0),Ok(Some((_,abi::WAIT_EXIT,0)))) {return 1;}
    println!("V12_OVERLAY_GUEST_OK");
    0
}

fn v12_root_namespace()->u8 {
    let stdio=[abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_KERNEL_LOG];
    let path="/bin/socker-prueba";
    if v12_namespace_overlap()!=0 {return 1;}
    // Existing fixture has three executable files, two six-byte files
    // (one external alias), and two symlinks whose targets occupy 7+10.
    let mut baseline=29u64;
    for name in ["/jail/bin/socker-prueba","/jail/bin/linux-rw","/jail/bin/linux-ro"] {
        let mut st=abi::Stat::default();
        if sys::stat(name,&mut st)<0 {return 1;}
        baseline=match baseline.checked_add(st.size) {Some(n)=>n,None=>return 1};
    }
    let root=alloc::format!("/jail\ndisco={}",baseline+4);
    let pid=sys::spawn_io_raiz(path,&[path,"v12-namespace-quota"],&[],stdio,"",&root);
    if pid<0 || !matches!(sys::waitpid(pid,0),Ok(Some((_,abi::WAIT_EXIT,0)))) {
        println!("V12_NAMESPACE_QUOTA_FAIL pid={pid}");
        return 1;
    }
    for (root,mode) in [("/jail","v12-namespace-rw"),("ro:/jail","v12-namespace-ro")] {
        let pid=sys::spawn_io_raiz(path,&[path,mode],&[],stdio,"",root);
        if pid<0 || !matches!(sys::waitpid(pid,0),Ok(Some((_,abi::WAIT_EXIT,0)))) {
            println!("V12_NAMESPACE_FAIL {mode} pid={pid}");
            return 1;
        }
    }
    // The executable exists inside the jail, not under its virtual /jail/bin.
    // A PATH pointing to the host's directory cannot escape the root.
    if sys::spawn_io_raiz("socker-prueba", &[path, "v12-namespace-ro"],
        &["PATH=/jail/bin"], stdio, "", "ro:/jail") >= 0 { return 1; }
    let pid = sys::spawn_io_raiz("socker-prueba", &[path, "v12-namespace-ro"],
        &["PATH=/missing:/bin"], stdio, "", "ro:/jail");
    if pid < 0 || !matches!(sys::waitpid(pid,0), Ok(Some((_,abi::WAIT_EXIT,0)))) {
        println!("V12_NAMESPACE_PATH_FAIL {pid}");
        return 1;
    }
    let pid = sys::spawn_io_raiz("socker-prueba", &[path, "v12-namespace-path-leaf"],
        &["PATH=bin"], stdio, "", "ro:/jail");
    if pid < 0 || !matches!(sys::waitpid(pid,0), Ok(Some((_,abi::WAIT_EXIT,0)))) { return 1; }
    if sys::spawn_io_raiz("socker-prueba", &[path, "v12-namespace-path-leaf"],
        &["PATH=../jail/bin"], stdio, "", "ro:/jail") >= 0 { return 1; }
    println!("V12_NAMESPACE_PATH_OK");
    for (root, path) in [("/jail", "/bin/linux-rw"), ("ro:/jail", "/bin/linux-ro")] {
        let pid = sys::spawn_io_raiz(path, &[path], &[], stdio, "", root);
        if pid < 0 || !matches!(sys::waitpid(pid,0), Ok(Some((_,abi::WAIT_EXIT,0)))) {
            println!("V12_NAMESPACE_LINUX_FAIL {path} pid={pid}");
            return 1;
        }
    }
    println!("V12_NAMESPACE_LINUX_OK");
    let fd=sys::open("/jail/child/result",abi::O_RDONLY);
    let mut buf=[0;6];
    if fd<0 || sys::read(fd as u64,&mut buf)!=6 || &buf!=b"inside" || sys::close(fd as u64)<0 {return 1;}
    let fd=sys::open("/outside",abi::O_RDONLY);
    if fd<0 || sys::read(fd as u64,&mut buf)!=6 || &buf!=b"secret" || sys::close(fd as u64)<0 {return 1;}
    println!("V12_NAMESPACE_HOST_OK");
    0
}

fn v12_namespace_overlap()->u8 {
    let stdio=[abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_KERNEL_LOG];
    let spawn=|root:&str,exe:&str,mode:&str|sys::spawn_io_raiz(exe,&[exe,mode],&[],stdio,"",root);
    let leaf="/socker-prueba";
    let main="/bin/socker-prueba";
    let rename=|a:&str,b:&str|sys::raw4(abi::SYS_RENAME,a.as_ptr() as u64,a.len() as u64,b.as_ptr() as u64,b.len() as u64);
    let remove=|a:&str|sys::raw4(abi::SYS_UNLINK,a.as_ptr() as u64,a.len() as u64,0,0);
    let release=|pid:i64,path:&str| {
        let fd=sys::open(path,abi::O_WRONLY | abi::O_CREAT | abi::O_EXCL);
        if fd<0 || sys::close(fd as u64)<0 {return false;}
        let ok=matches!(sys::waitpid(pid,0),Ok(Some((_,abi::WAIT_EXIT,0))));
        ok && remove(path)==0
    };
    let pid=spawn("/jail/bin",leaf,"v12-namespace-hold");
    if pid<0 {return 1;}
    if spawn("ro:/jail/bin",leaf,"v12-namespace-path-leaf")!=-abi::EBUSY
        || spawn("/jail-bin-alias",leaf,"v12-namespace-path-leaf")!=-abi::EBUSY
        || spawn("/jail",main,"v12-namespace-path-leaf")!=-abi::EBUSY
        || rename("/jail","/jail-renamed")!=-abi::EBUSY
        || rename("/jail/bin","/jail/bin-renamed")!=-abi::EBUSY
        || remove("/jail/bin")!=-abi::EBUSY {return 1;}
    // Disjoint roots remain usable while this root is live.
    let other=spawn("/other",leaf,"v12-namespace-path-leaf");
    if other<0 || !matches!(sys::waitpid(other,0),Ok(Some((_,abi::WAIT_EXIT,0)))) {return 1;}
    if !release(pid,"/jail/bin/release") {return 1;}
    // The opposite ancestry direction is rejected too.
    let pid=spawn("/jail",main,"v12-namespace-hold");
    if pid<0 || spawn("/jail/bin",leaf,"v12-namespace-path-leaf")!=-abi::EBUSY {return 1;}
    if !release(pid,"/jail/release") {return 1;}
    // Once the last process exits, neither its root nor its ancestors
    // are pinned; the same namespace can be admitted again.
    if rename("/jail","/jail-renamed")!=0 || rename("/jail-renamed","/jail")!=0 {return 1;}
    let pid=spawn("/jail/bin",leaf,"v12-namespace-path-leaf");
    if pid<0 || !matches!(sys::waitpid(pid,0),Ok(Some((_,abi::WAIT_EXIT,0)))) {return 1;}
    println!("V12_NAMESPACE_OVERLAP_OK");
    0
}

fn v12_namespace_quota()->u8 {
    let path="/quota-file";
    let fd=sys::open(path,abi::O_WRONLY | abi::O_APPEND | abi::O_CREAT | abi::O_EXCL);
    if fd<0 {return 1;}
    let write=|fd:i64,data:&[u8]|sys::raw4(abi::SYS_WRITE,fd as u64,data.as_ptr() as u64,data.len() as u64,0);
    if write(fd,b"abcd")!=4 || write(fd,b"x")!=-abi::ENOSPC || sys::close(fd as u64)<0 {return 1;}
    let fd=sys::open(path,abi::O_RDWR);
    if fd<0 {return 1;}
    let pwrite=|offset|sys::raw4(abi::SYS_PWRITE,fd as u64,b"X".as_ptr() as u64,1,offset);
    if pwrite(4)!=-abi::ENOSPC || pwrite(0)!=1
        || sys::raw4(abi::SYS_FTRUNCATE,fd as u64,5,0,0)!=-abi::ENOSPC {return 1;}
    // A descendant must inherit the same root quota, not reset its budget.
    let stdio=[abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_KERNEL_LOG];
    let exe="/bin/socker-prueba";
    let pid=sys::spawn_io_raiz(exe,&[exe,"v12-namespace-quota-child"],&[],stdio,"","");
    if pid<0 || !matches!(sys::waitpid(pid,0),Ok(Some((_,abi::WAIT_EXIT,0)))) {return 1;}
    if sys::raw4(abi::SYS_FTRUNCATE,fd as u64,3,0,0)!=0 || pwrite(3)!=1
        || sys::close(fd as u64)<0 {return 1;}
    let fd=sys::open(path,abi::O_RDONLY);
    let mut buf=[0;4];
    if fd<0 || sys::read(fd as u64,&mut buf)!=4 || &buf!=b"XbcX" || sys::close(fd as u64)<0 {return 1;}
    if sys::raw4(abi::SYS_UNLINK,path.as_ptr() as u64,path.len() as u64,0,0)!=0 {return 1;}
    println!("V12_NAMESPACE_QUOTA_OK");
    0
}

fn v12_namespace_guest(ro:bool)->u8 {
    let one=|nr,p:&str,arg|sys::raw4(nr,p.as_ptr() as u64,p.len() as u64,arg,0);
    let pair=|nr,a:&str,b:&str|sys::raw4(nr,a.as_ptr() as u64,a.len() as u64,b.as_ptr() as u64,b.len() as u64);
    for p in ["/outside","/../outside","/escape","/shared","/private"] {
        if sys::open(p,abi::O_RDONLY)>=0 {return 1;}
    }
    if sys::raw4(abi::SYS_DISK_WRITE,0,0,0,0)!=-abi::EPERM {return 1;}
    let mut buf=[0;6];
    let fd=sys::open("/absolute",abi::O_RDONLY);
    if fd<0 || sys::read(fd as u64,&mut buf)!=6 || &buf!=b"inside" || sys::close(fd as u64)<0 {return 1;}
    if ro {
        if sys::open("/inside",abi::O_RDWR)!=-abi::EROFS
            || one(abi::SYS_MKDIR,"/no",0)!=-abi::EROFS
            || one(abi::SYS_CHMOD,"/inside",0o777)!=-abi::EROFS
            || one(abi::SYS_UTIME,"/inside",123)!=-abi::EROFS
            || one(abi::SYS_TRUNCATE,"/inside",0)!=-abi::EROFS
            || one(abi::SYS_UNLINK,"/inside",0)!=-abi::EROFS
            || pair(abi::SYS_RENAME,"/inside","/no")!=-abi::EROFS
            || pair(abi::SYS_LINK,"/inside","/no")!=-abi::EROFS
            || pair(abi::SYS_SYMLINK,"/inside","/no")!=-abi::EROFS {return 1;}
        if one(abi::SYS_CHDIR,"/bin",0)!=0 {return 1;}
        let stdio=[abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_KERNEL_LOG];
        for env in ["PATH=", "PATH=.", "PATH=../bin"] {
            let pid=sys::spawn_io_raiz("socker-prueba",&["socker-prueba","v12-namespace-path-leaf"],&[env],stdio,"","");
            if pid<0 || !matches!(sys::waitpid(pid,0),Ok(Some((_,abi::WAIT_EXIT,0)))) {return 1;}
        }
        println!("V12_NAMESPACE_RO_OK");
        return 0;
    }
    if one(abi::SYS_MKDIR,"/child",0)!=0 || one(abi::SYS_CHDIR,"/child",0)!=0
        || pair(abi::SYS_LINK,"/shared","/child/forbidden")>=0 {return 1;}
    let fd=sys::open("result",abi::O_WRONLY|abi::O_APPEND|abi::O_CREAT|abi::O_EXCL);
    if fd<0 || sys::write_all(fd as u64,b"inside").is_err() || sys::close(fd as u64)<0 {return 1;}
    let fd=sys::open("/inside",abi::O_RDONLY);
    if fd<0 {return 1;}
    let path="../bin/socker-prueba";
    let pid=sys::spawn_io_raiz(path,&[path,"v12-namespace-stdio"],&[],
        [fd as u64,abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_KERNEL_LOG],".","");
    if pid<0 || !matches!(sys::waitpid(pid,0),Ok(Some((_,abi::WAIT_EXIT,0))))
        || sys::read(fd as u64,&mut buf)!=0 || sys::close(fd as u64)<0 {return 1;}
    let stdio=[abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_INHERIT_TTY,abi::FD_KERNEL_LOG];
    if pair(abi::SYS_RENAME,"/child","/moved")!=0 {return 1;}
    let pid=sys::spawn_io_raiz("socker-prueba",&["socker-prueba","v12-namespace-path-leaf"],&["PATH=../bin"],stdio,"","");
    if pid<0 || !matches!(sys::waitpid(pid,0),Ok(Some((_,abi::WAIT_EXIT,0))))
        || pair(abi::SYS_RENAME,"/moved","/child")!=0 {return 1;}
    println!("V12_NAMESPACE_RW_OK");
    0
}

// Host-side regression fixture: a stale boot record deliberately points at a
// live, unrelated container. Never let a recovery operation signal that PID.
fn compose_stale_state() -> u8 {
    let boot = sys::raw4(abi::SYS_BOOT_ID, 0, 0, 0, 0);
    if boot <= 0 || sys::raw4(abi::SYS_BOOT_ID, 0, 0, 0, 0) != boot { return 1; }
    let fd = sys::open("/var/contenedores/recovery-witness/estado/pid", abi::O_RDONLY);
    if fd < 0 { return 1; }
    let mut buf = [0u8; 128];
    let n = sys::read(fd as u64, &mut buf);
    let _ = sys::close(fd as u64);
    if n <= 0 { return 1; }
    let Some((b, p)) = core::str::from_utf8(&buf[..n as usize]).ok()
        .and_then(|s| s.strip_prefix("SOCKER-PID v1\n"))
        .and_then(|s| s.trim_end().split_once(' ')) else { return 1; };
    let (Ok(b), Ok(pid)) = (b.parse::<i64>(), p.parse::<i64>()) else { return 1; };
    if b != boot || pid <= 1 || sys::kill(pid, abi::SIGPROBE) < 0 { return 1; }
    let old = if boot == 1 { 2 } else { boot - 1 };
    let write = |path: &str, data: &str| {
        let fd = sys::open(path, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
        if fd < 0 { return false; }
        let ok = sys::write_all(fd as u64, data.as_bytes()).is_ok();
        let close = sys::close(fd as u64);
        ok && close == 0
    };
    for (name, intent) in [("always", "stopped"), ("running", "running"),
        ("stopped", "stopped"), ("failure", "running"), ("no", "running")] {
        let base = alloc::format!("/var/contenedores/recover15-{name}/estado");
        let stale = alloc::format!("SOCKER-PID v1\n{old} {pid}\n");
        if !write(&alloc::format!("{base}/pid"), &stale)
            || !write(&alloc::format!("{base}/vigilar"), &stale)
            || !write(&alloc::format!("{base}/deseo-reinicio"), &alloc::format!("SOCKER-INTENT v1\n{old}\n{intent}\n")) {
            return 1;
        }
    }
    println!("COMPOSE_STALE_STATE_OK");
    0
}
