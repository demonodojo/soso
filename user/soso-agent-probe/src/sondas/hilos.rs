//! Sonda 6 — hilos, `join`, TLS y temporizadores (pase 6 de T33).
//!
//! Un runtime de JavaScript no es monohilo por dentro: JavaScriptCore compila
//! en un hilo aparte, y Bun tiene su propio pool para E/S. Lo que hace falta
//! saber no es sólo si «hay hilos», sino si se comportan como espera quien los
//! usa: que `join` **espere de verdad**, que cada hilo tenga su propio
//! almacenamiento local, y que desbordar la pila de un hilo **falle** en vez de
//! pisar la memoria de al lado.
//!
//! Lo último es lo que más cuesta ver y lo que peor acaba: una recursión
//! profunda —rutinaria en un intérprete— que en vez de morir con una falta de
//! página corrompe el montón y revienta tres funciones más tarde.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use libsoso::{abi, println, sys, thread};

use crate::{errno, Caso};

fn anotar(casos: &mut Vec<Caso>, c: Caso) {
    // Una observación —`Caso::observacion`, sin `esperado`— **no es un
    // aprobado**: imprimirla como `ok` la disfraza de veredicto. Se distingue
    // aquí aunque esta sonda no tenga ninguna todavía, porque la trampa la
    // paga quien añada la primera.
    if c.paso && c.esperado.is_empty() {
        println!("probe: {} medido: {}", c.id, c.observado);
    } else if c.paso {
        println!("probe: {} ok ({})", c.id, c.observado);
    } else {
        println!(
            "probe: {} FALLO esperado={:?} observado={:?}",
            c.id, c.esperado, c.observado
        );
    }
    casos.push(c);
}

/// Cada hilo suma su argumento aquí: si `join` no esperase, el total estaría
/// incompleto al leerlo.
static SUMA: AtomicU64 = AtomicU64::new(0);
/// Lo pone el hilo **después** de dormir. Es lo que distingue «join esperó» de
/// «join volvió en cuanto el hilo arrancó».
static TARDE: AtomicU32 = AtomicU32::new(0);

// Un hilo termina con `sys::exit`, que es el idioma del pool de soso-llm: el
// kernel lo distingue de terminar el proceso y despierta al `join`.
extern "C" fn suma_y_sal(arg: u64) -> ! {
    SUMA.fetch_add(arg, Ordering::SeqCst);
    sys::exit(0)
}

extern "C" fn duerme_y_marca(_arg: u64) -> ! {
    sys::sleep_ms(400);
    TARDE.store(1, Ordering::SeqCst);
    sys::exit(0)
}

const HILOS_RANURA: u64 = 8;
static RANURA_MAL: AtomicU32 = AtomicU32::new(0);

/// Guarda un puntero distinto en su ranura y lo relee tras muchos cambios de
/// contexto (dormir cambia además de CPU cuando hay varias).
extern "C" fn ranura_propia(arg: u64) -> ! {
    if !thread::ranura().is_null() {
        RANURA_MAL.fetch_add(1, Ordering::SeqCst);
    }
    let mio = (0x1000 * arg) as *mut u8;
    thread::fijar_ranura(mio);
    for i in 0..50 {
        if i % 5 == 0 {
            sys::sleep_ms(1 + arg % 3);
        }
        // Bastante trabajo para que también lo desaloje el temporizador.
        for _ in 0..20_000 {
            if thread::ranura() != mio {
                RANURA_MAL.fetch_add(1, Ordering::SeqCst);
                sys::exit(0);
            }
        }
    }
    sys::exit(0)
}

fn canario() -> u64 {
    let c: u64;
    unsafe { core::arch::asm!("mov {}, fs:[0x28]", out(reg) c, options(nostack, readonly)) };
    c
}

/// `brk` que vio el hilo después de crecer.
static BRK_HILO: AtomicU64 = AtomicU64::new(0);
const CRECE: i64 = 64 * 1024;

extern "C" fn crece_el_brk(_arg: u64) -> ! {
    if sys::sbrk(CRECE) > 0 {
        BRK_HILO.store(sys::sbrk(0) as u64, Ordering::SeqCst);
    }
    sys::exit(0)
}

const TROZOS: usize = 50;
static REPARTO: [AtomicU64; 4 * TROZOS] = [const { AtomicU64::new(0) }; 4 * TROZOS];

extern "C" fn pide_trozos(hilo: u64) -> ! {
    for i in 0..TROZOS {
        let p = sys::sbrk(4096);
        if p > 0 {
            REPARTO[hilo as usize * TROZOS + i].store(p as u64, Ordering::SeqCst);
        }
    }
    sys::exit(0)
}

extern "C" fn nada(_arg: u64) -> ! {
    sys::exit(0)
}

fn libres() -> u64 {
    let mut m = abi::MemInfo::default();
    if sys::meminfo(&mut m) < 0 { 0 } else { m.free_frames }
}

static SOBREVIVIO: AtomicU32 = AtomicU32::new(0);

#[inline(never)]
fn recursion(n: u64) -> u64 {
    let mut marco = [n; 64];
    core::hint::black_box(&mut marco);
    if n == 0 {
        return marco[1];
    }
    recursion(n - 1).wrapping_add(marco[(n % 64) as usize])
}

extern "C" fn desborda(_arg: u64) -> ! {
    core::hint::black_box(recursion(1_000_000));
    SOBREVIVIO.store(1, Ordering::SeqCst);
    sys::exit(0)
}

/// Unos 5 MiB de marcos: no caben en la pila por defecto.
extern "C" fn hondo(_arg: u64) -> ! {
    core::hint::black_box(recursion(10_000));
    SOBREVIVIO.store(1, Ordering::SeqCst);
    sys::exit(0)
}

/// Subcomando auxiliar: un hilo desborda su pila con una región vecina justo
/// debajo. 0 si la vecina queda intacta y el hilo no llegó al final.
pub fn desbordar_pila() -> u8 {
    const LARGO: u64 = 16 * 4096;
    const PATRON: u8 = 0x5a;
    // `mmap` reparte hacia arriba: la pila del hilo queda encima de la vecina.
    let vecina = sys::mmap(0, LARGO, u64::MAX, 0);
    if vecina < 0 {
        return 2;
    }
    let vecina = vecina as *mut u8;
    unsafe { core::ptr::write_bytes(vecina, PATRON, LARGO as usize) };
    let h = match thread::spawn(desborda, 0) {
        Ok(h) => h,
        Err(_) => return 3,
    };
    let _ = h.join();
    let intacta = (0..LARGO as usize)
        .all(|i| unsafe { core::ptr::read_volatile(vecina.add(i)) } == PATRON);
    match (intacta, SOBREVIVIO.load(Ordering::SeqCst)) {
        (true, 0) => 0,
        (false, _) => 4,
        (true, _) => 5,
    }
}

fn lanzar(orden: &str) -> i64 {
    const YO: &str = "/bin/soso-agent-probe";
    sys::spawn_io_ex(
        YO,
        &[YO, orden],
        &[],
        abi::FD_SERIAL_TTY,
        abi::FD_SERIAL_TTY,
        abi::FD_SERIAL_TTY,
    )
}

fn esperar_hijo(pid: u64) -> Result<u8, String> {
    loop {
        match sys::wait() {
            Ok((p, c)) if p == pid => return Ok(c),
            Ok(_) => continue,
            Err(e) => return Err(format!("wait = {}", errno(e))),
        }
    }
}

/// Subcomando auxiliar: reserva una página, la deja **sin acceso** y la toca.
///
/// Si N-002 funciona, esto no vuelve: el proceso muere con una falta de página.
/// Que devuelva 0 significaría que la guarda no guarda nada.
pub fn tocar_guarda() -> u8 {
    let p = sys::mmap(0, 4096, u64::MAX, 0);
    if p < 0 {
        println!("tocar-guarda: mmap = {}", errno(p));
        return 2;
    }
    let rc = sys::mprotect(p as u64, 4096, 0);
    if rc < 0 {
        println!("tocar-guarda: mprotect = {}", errno(rc));
        return 3;
    }
    println!("tocar-guarda: escribiendo en la página sin acceso");
    unsafe {
        core::ptr::write_volatile(p as *mut u8, 0x42);
    }
    println!("tocar-guarda: sobreviví, la guarda no guarda");
    0
}

pub fn ejecutar() -> Vec<Caso> {
    let mut casos: Vec<Caso> = Vec::new();

    // 1. Varios hilos que trabajan y se recogen. La suma comprueba que
    //    **todos** corrieron, no que arrancó alguno.
    SUMA.store(0, Ordering::SeqCst);
    let mut handles = Vec::new();
    let mut fallo_spawn = None;
    for i in 1..=4u64 {
        match thread::spawn(suma_y_sal, i) {
            Ok(h) => handles.push(h),
            Err(e) => {
                fallo_spawn = Some(format!("spawn {i} = {}", errno(e)));
                break;
            }
        }
    }
    let n = handles.len();
    for h in handles {
        let _ = h.join();
    }
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/cuatro-corren-y-se-recogen",
            "10",
            fallo_spawn.unwrap_or_else(|| format!("{}", SUMA.load(Ordering::SeqCst))),
        ),
    );
    anotar(
        &mut casos,
        Caso::nuevo("hilos/spawn-devuelve-handle", "4", format!("{n}")),
    );

    // 2. `join` tiene que **esperar**. El hilo duerme 400 ms y sólo después
    //    marca; si `join` volviera antes, la marca estaría sin poner.
    TARDE.store(0, Ordering::SeqCst);
    let observado = match thread::spawn(duerme_y_marca, 0) {
        Err(e) => format!("spawn = {}", errno(e)),
        Ok(h) => {
            let _ = h.join();
            format!("{}", TARDE.load(Ordering::SeqCst))
        }
    };
    anotar(
        &mut casos,
        Caso::nuevo("hilos/join-espera-de-verdad", "1", observado),
    );

    // 3. **La guarda de pila.** `thread::spawn` la instala con
    //    `mprotect(base, 4096, 0)`, que el kernel admite desde N-002. Se mide
    //    pidiéndolo, no leyendo el kernel.
    let pagina = sys::mmap(0, 4096, u64::MAX, 0);
    let (sin_permisos, solo_escritura) = if pagina < 0 {
        (format!("mmap = {}", errno(pagina)), String::new())
    } else {
        let a = sys::mprotect(pagina as u64, 4096, 0);
        let b = sys::mprotect(pagina as u64, 4096, abi::PROT_WRITE);
        sys::munmap(pagina as u64, 4096);
        (errno(a), errno(b))
    };
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/guarda-de-pila-se-puede-instalar",
            "prot=0 → 0",
            format!("prot=0 → {sin_permisos}"),
        ),
    );
    // Y que `libsoso` **diga la verdad**: tras T66, `hay_guarda_de_pila()`
    // informa de si se pudo instalar, y tras N-002 ya se puede. Lo que se
    // comprueba es que **coincida** con lo que contesta `mprotect` — si
    // divergieran, la biblioteca estaría prometiendo otra vez lo que el kernel
    // no da, que es el defecto que T66 arregló.
    let dice = thread::hay_guarda_de_pila();
    let puede = sin_permisos == "0";
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/libsoso-dice-la-verdad",
            format!("mprotect y libsoso coinciden: {puede}"),
            format!("mprotect y libsoso coinciden: {}", dice == puede && dice == puede),
        ),
    );

    // Escribir sin poder leer **se rechaza a propósito**, y por eso lo
    // esperado es el error: x86 no tiene bit de «sólo escritura», así que
    // aceptarlo sería prometer lo que la tabla de páginas no puede cumplir.
    // Dejarlo como negativo permanente habría sido peor: un fallo que nadie
    // mira deja de ser un fallo.
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/escribir-sin-leer-se-rechaza",
            "argumento inválido (-22)",
            solo_escritura,
        ),
    );

    // **Lo que hace útil a una guarda**: tocarla tiene que matar al proceso.
    // Se mide en un hijo, porque el que la toca no vuelve a contarlo.
    let pid = lanzar("tocar-guarda");
    let observado = if pid < 0 {
        format!("spawn = {}", errno(pid))
    } else {
        match esperar_hijo(pid as u64) {
            Ok(0) => String::from("el hijo sobrevivió y salió con 0"),
            Ok(c) => format!("el hijo murió (código {c})"),
            Err(e) => e,
        }
    };
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/tocar-la-guarda-mata-al-proceso",
            "el hijo murió",
            if observado.starts_with("el hijo murió") {
                String::from("el hijo murió")
            } else {
                observado
            },
        ),
    );

    // Y la guarda de un hilo de verdad: recursión sin fondo con memoria ajena
    // justo debajo de la pila.
    let pid = lanzar("desbordar-pila");
    let observado = if pid < 0 {
        format!("spawn = {}", errno(pid))
    } else {
        match esperar_hijo(pid as u64) {
            Ok(0) => String::from("el hilo muere y la vecina queda intacta"),
            Ok(4) => String::from("la recursión pisó la región vecina"),
            Ok(c) => format!("código {c}"),
            Err(e) => e,
        }
    };
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/desbordar-la-pila-no-pisa-nada",
            "el hilo muere y la vecina queda intacta",
            observado,
        ),
    );

    // Estado por hilo (issue #94): cada uno lee su ranura, y el principal
    // conserva la suya y su canario.
    let marca = 0xabc0 as *mut u8;
    thread::fijar_ranura(marca);
    let canario_antes = canario();
    RANURA_MAL.store(0, Ordering::SeqCst);
    let mut handles = Vec::new();
    for i in 1..=HILOS_RANURA {
        if let Ok(h) = thread::spawn(ranura_propia, i) {
            handles.push(h);
        }
    }
    let lanzados = handles.len();
    for h in handles {
        let _ = h.join();
    }
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/cada-hilo-lee-su-ranura",
            "8 hilos, 0 lecturas ajenas",
            format!("{lanzados} hilos, {} lecturas ajenas", RANURA_MAL.load(Ordering::SeqCst)),
        ),
    );
    let principal = thread::ranura() == marca && canario() == canario_antes && canario_antes != 0;
    thread::fijar_ranura(core::ptr::null_mut());
    anotar(
        &mut casos,
        Caso::nuevo("hilos/el-principal-conserva-su-tcb", "true", format!("{principal}")),
    );

    // El `brk` es del proceso (issue #95): lo que crece un hilo lo ven los
    // demás, y dos hilos a la vez no reciben el mismo trozo. Sin reservas de
    // montón por medio, para devolver el `brk` a su sitio al acabar.
    BRK_HILO.store(0, Ordering::SeqCst);
    let antes = sys::sbrk(0);
    let rc = thread::spawn(crece_el_brk, 0).and_then(|h| h.join());
    let despues = sys::sbrk(0);
    let visto = BRK_HILO.load(Ordering::SeqCst);
    let deshecho = sys::sbrk(antes - despues);
    let bien = rc.is_ok() && despues == antes + CRECE && visto == despues as u64 && deshecho > 0;
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/el-brk-es-del-proceso",
            "el principal ve lo que creció el hilo",
            if bien {
                String::from("el principal ve lo que creció el hilo")
            } else {
                format!("antes={antes:#x} hilo={visto:#x} principal={despues:#x}")
            },
        ),
    );

    let antes = sys::sbrk(0);
    let hs: [_; 4] = core::array::from_fn(|i| thread::spawn(pide_trozos, i as u64));
    for h in hs {
        let _ = h.and_then(|h| h.join());
    }
    let despues = sys::sbrk(0);
    let _ = sys::sbrk(antes - despues);
    let mut trozos: Vec<u64> = REPARTO.iter().map(|a| a.load(Ordering::SeqCst)).collect();
    trozos.sort_unstable();
    trozos.dedup();
    trozos.retain(|&p| p != 0);
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/sbrk-a-la-vez-no-repite",
            format!("{} trozos distintos", 4 * TROZOS),
            format!("{} trozos distintos", trozos.len()),
        ),
    );

    // Un servidor con un hilo por petición: crear y unir no puede dejar nada.
    // Se tolera ruido del resto del sistema; una pila perdida por hilo serían
    // al menos 2 páginas × 10 000.
    const VUELTAS: u64 = 10_000;
    let _ = thread::spawn(nada, 0).and_then(|h| h.join());
    let (antes, t0) = (libres(), sys::uptime_ms());
    let mut fallo = None;
    for i in 0..VUELTAS {
        if let Err(e) = thread::spawn(nada, i).and_then(|h| h.join()) {
            fallo = Some(format!("hilo {i} = {}", errno(e)));
            break;
        }
    }
    let perdidas = antes.saturating_sub(libres());
    let tardo = sys::uptime_ms() - t0;
    anotar(
        &mut casos,
        Caso::nuevo(
            "hilos/diez-mil-en-serie-no-pierden-memoria",
            "menos de 1000 páginas",
            fallo.unwrap_or_else(|| {
                if perdidas < 1000 {
                    String::from("menos de 1000 páginas")
                } else {
                    format!("{perdidas} páginas")
                }
            }),
        ),
    );
    anotar(
        &mut casos,
        Caso::observacion(
            "hilos/coste-de-diez-mil",
            format!("{tardo} ms, {perdidas} páginas menos"),
        ),
    );

    // Pila a medida: una recursión que con la de por defecto se desborda.
    SOBREVIVIO.store(0, Ordering::SeqCst);
    let observado = match thread::spawn_con_pila(hondo, 0, 64 * 1024 * 1024) {
        Err(e) => format!("spawn = {}", errno(e)),
        Ok(h) => match h.join() {
            Ok(()) => format!("{}", SOBREVIVIO.load(Ordering::SeqCst)),
            Err(e) => format!("join = {}", errno(e)),
        },
    };
    anotar(&mut casos, Caso::nuevo("hilos/pila-a-medida", "1", observado));

    // Una pila que no cabe devuelve el errno, no un hilo roto.
    let observado = match thread::spawn_con_pila(nada, 0, 1 << 46) {
        Ok(_) => String::from("se creó"),
        Err(e) => errno(e),
    };
    anotar(
        &mut casos,
        Caso::nuevo("hilos/pila-imposible-da-errno", errno(-abi::ENOMEM), observado),
    );

    // 4. Temporizadores y reloj. Lo que un runtime necesita de un reloj es que
    //    **no retroceda** y que dormir duerma al menos lo pedido: un
    //    `setTimeout` que vuelve antes de tiempo es peor que uno que tarda.
    let t0 = sys::uptime_ms();
    sys::sleep_ms(250);
    let t1 = sys::uptime_ms();
    let transcurrido = t1 - t0;
    anotar(
        &mut casos,
        Caso::nuevo(
            "temporizadores/dormir-no-vuelve-antes",
            "al menos 250 ms",
            if transcurrido >= 250 {
                String::from("al menos 250 ms")
            } else {
                format!("{transcurrido} ms")
            },
        ),
    );

    // Monotonía: mil lecturas seguidas y ninguna menor que la anterior.
    let mut anterior = sys::uptime_ms();
    let mut retrocesos = 0;
    for _ in 0..1000 {
        let ahora = sys::uptime_ms();
        if ahora < anterior {
            retrocesos += 1;
        }
        anterior = ahora;
    }
    anotar(
        &mut casos,
        Caso::nuevo(
            "temporizadores/el-reloj-no-retrocede",
            "0 retrocesos",
            format!("{retrocesos} retrocesos"),
        ),
    );

    // Y el reloj de pared, que es otro: `clock_gettime`. Un agente lo necesita
    // para fechar lo que hace; que exista no garantiza que avance.
    let mut a = abi::Timespec::default();
    let mut b = abi::Timespec::default();
    let rc1 = sys::clock_gettime(abi::CLOCK_REALTIME, &mut a);
    sys::sleep_ms(1100);
    let rc2 = sys::clock_gettime(abi::CLOCK_REALTIME, &mut b);
    let observado = if rc1 < 0 || rc2 < 0 {
        format!("clock_gettime = {} / {}", errno(rc1), errno(rc2))
    } else if b.tv_sec > a.tv_sec {
        String::from("avanzó")
    } else {
        format!("no avanzó ({} → {})", a.tv_sec, b.tv_sec)
    };
    anotar(
        &mut casos,
        Caso::nuevo("temporizadores/el-reloj-de-pared-avanza", "avanzó", observado),
    );

    // --- futex con plazo (T73) ---------------------------------------------
    //
    // Hasta T73, `futex_wait` sólo sabía esperar para siempre: el cuarto
    // argumento se ignoraba en `FUTEX_WAIT`. Eso dejaba a cualquier espera con
    // plazo —`Condvar::wait_timeout` de la libstd, el plazo de un pool—
    // durmiendo sin vuelta, que es el defecto de T55 un nivel más abajo.
    //
    // Se mide lo que importa: que **expira** y que expirar **se distingue** de
    // que te despierten. Lo segundo necesita su propio caso: sin él, «devuelve
    // ETIMEDOUT» también lo cumpliría una implementación que devolviera
    // ETIMEDOUT siempre.
    static PLAZO: AtomicU32 = AtomicU32::new(7);

    let antes = sys::uptime_ms();
    let rc = sys::futex_wait_timeout(PLAZO.as_ptr() as *const u32, 7, 300);
    let tardo = sys::uptime_ms().saturating_sub(antes);
    // Se compara el **código**, no el texto: `errno_str(ETIMEDOUT)` es
    // «timeout», y una expectativa escrita a mano con otro nombre falla sin
    // que falle nada del sistema. Ya pasó tres veces en la sonda `vigilancia`.
    anotar(
        &mut casos,
        Caso::nuevo(
            "futex/la-espera-con-plazo-expira",
            format!("{}", -abi::ETIMEDOUT),
            format!("{rc}"),
        ),
    );

    // Control: con el valor ya distinto, `futex_wait` no espera y vuelve con
    // 0. Si este caso diera también ETIMEDOUT, el de arriba no probaría nada.
    let rc = sys::futex_wait_timeout(PLAZO.as_ptr() as *const u32, 999, 300);
    anotar(
        &mut casos,
        Caso::nuevo("futex/expirar-se-distingue-de-despertar", "0", errno(rc)),
    );

    // Medición, no veredicto: el PIT pierde tiempo durante el sondeo de disco,
    // así que cuánto tardó exactamente no es algo que esta sonda deba juzgar.
    // Se informa para que se vea si algún día se dispara.
    anotar(
        &mut casos,
        Caso::observacion("futex/cuanto-tardo-el-plazo-de-300ms", format!("{tardo} ms")),
    );

    casos
}
