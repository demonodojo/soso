//! Cerrojos consultivos de fichero (`SYS_FLOCK`, N-004).
//!
//! Reglas de `flock` (no de `fcntl`): el cerrojo es del **fichero entero**, es
//! **consultivo** —no impide leer ni escribir a quien no lo pide— y su dueño es
//! el **proceso**, no el hilo: el dueño es la tabla de descriptores, que
//! comparten todos los hilos de un proceso ([`super::TablaFds::id`]). Con el pid
//! del hilo, un `File::lock` tomado por un hilo y soltado por otro no se
//! soltaba nunca.
//!
//! Vive aparte de `fcache` porque un cerrojo es sobre el **inodo**, no sobre su
//! contenido en caché: así vale también para un fichero grande (`LazyFile`) o
//! abierto para añadir (`StreamWrite`), que no pasan por la caché.
//!
//! Se suelta con `LOCK_UN`, al cerrar el proceso su último descriptor sobre
//! ese inodo, y al morir el proceso (el último hilo que usa la tabla).
//!
//! Candados: `CERROJOS` se toma siempre con las interrupciones cerradas. El
//! planificador lo pide desde la IRQ del temporizador con `PROCS` cogido; si lo
//! tuviera una syscall de ese mismo core con las interrupciones abiertas, se
//! esperaría a sí mismo. El orden es `PROCS` → `CERROJOS`, nunca al revés.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

struct Cerrojo {
    /// Dueños (ids de tabla de descriptores). Nunca vacío: la entrada se quita.
    titulares: Vec<u64>,
    /// Si es exclusivo; entonces `titulares` tiene uno solo.
    exclusivo: bool,
}

static CERROJOS: Mutex<BTreeMap<u64, Cerrojo>> = Mutex::new(BTreeMap::new());

fn tomar_en(c: &mut BTreeMap<u64, Cerrojo>, ino: u64, dueno: u64, exclusivo: bool) -> bool {
    let Some(e) = c.get_mut(&ino) else {
        c.insert(ino, Cerrojo { titulares: alloc::vec![dueno], exclusivo });
        return true;
    };
    let ajenos = e.titulares.iter().any(|t| *t != dueno);
    if ajenos && (exclusivo || e.exclusivo) {
        return false;
    }
    if !e.titulares.contains(&dueno) {
        e.titulares.push(dueno);
    }
    // Tomarlo otra vez el mismo dueño cambia el modo (de compartido a
    // exclusivo y al revés) en vez de fallar.
    e.exclusivo = exclusivo;
    true
}

/// Intenta tomar el cerrojo. `false` si lo impide otro dueño.
pub fn tomar(ino: u64, dueno: u64, exclusivo: bool) -> bool {
    without_interrupts(|| tomar_en(&mut CERROJOS.lock(), ino, dueno, exclusivo))
}

/// Suelta el cerrojo de `dueno` sobre `ino`. `true` si tenía uno.
pub fn soltar(ino: u64, dueno: u64) -> bool {
    let soltado = without_interrupts(|| {
        let mut c = CERROJOS.lock();
        let Some(e) = c.get_mut(&ino) else {
            return false;
        };
        let antes = e.titulares.len();
        e.titulares.retain(|t| *t != dueno);
        let soltado = e.titulares.len() != antes;
        if e.titulares.is_empty() {
            c.remove(&ino);
        }
        soltado
    });
    if soltado {
        avisar();
    }
    soltado
}

/// Suelta todos los cerrojos de `dueno`: el proceso se acaba.
pub fn soltar_todos(dueno: u64) {
    let alguno = without_interrupts(|| {
        let mut c = CERROJOS.lock();
        let antes = c.len();
        let mut alguno = false;
        c.retain(|_, e| {
            let n = e.titulares.len();
            e.titulares.retain(|t| *t != dueno);
            alguno |= e.titulares.len() != n;
            !e.titulares.is_empty()
        });
        alguno || c.len() != antes
    });
    if alguno {
        avisar();
    }
}

/// Quien espera un cerrojo (`State::WaitingFlock`) lo reintenta en cada vuelta
/// del planificador. Al soltar uno se despierta a los cores dormidos para que
/// esa vuelta llegue ya y no en el siguiente tic.
fn avisar() {
    crate::arch::apic::kick_idle_cpus();
}
