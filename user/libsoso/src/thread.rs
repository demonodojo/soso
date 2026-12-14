//! Hilos de usuario mínimos sobre `thread_spawn` + futex.
//!
//! Cada hilo vive en un solo `mmap` anónimo, que `join` devuelve entero:
//!
//! ```text
//! base        base+GUARDA                       bloque
//! | sin acceso | pila (bajo demanda, crece ←)  | TCB · entrada · join |
//! ```

use crate::{Tcb, sys};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Pila utilizable por defecto de un hilo. Las páginas se asignan al tocarlas.
pub const DEFAULT_STACK: usize = 256 * 1024;

const PAGINA: u64 = 4096;

/// Página sin acceso al pie de la pila: desbordarla es una falta de página y no
/// una escritura en la memoria de al lado. Va aparte del tamaño pedido.
const GUARDA: u64 = PAGINA;

/// Desplazamiento de la ranura por hilo respecto a la base FS.
pub(crate) const RANURA: usize = 0x30;

/// Si la guarda de pila se pudo instalar en el último `spawn`.
static GUARDA_INSTALADA: AtomicBool = AtomicBool::new(false);

/// `true` si el último hilo creado tiene guarda de pila.
///
/// El kernel la admite desde [N-002](../../../docs/self-improvement/native/N-002.md).
/// Sólo es `false` antes del primer `spawn` o sobre un kernel anterior, que
/// rechaza `prot = 0`: ahí el hilo se crea igual, pero sin protección.
pub fn hay_guarda_de_pila() -> bool {
    GUARDA_INSTALADA.load(Ordering::Acquire)
}

/// Lo que va por encima de la pila, en su propia página.
#[repr(C)]
struct Bloque {
    tcb: Tcb,
    entrada: extern "C" fn(u64),
    arg: u64,
    /// El kernel escribe un 1 y despierta el futex cuando el hilo ya ha salido
    /// y no volverá a tocar su pila.
    fin: AtomicU32,
    base: u64,
    largo: u64,
}

const _: () = assert!(core::mem::size_of::<Bloque>() <= PAGINA as usize);

/// Primer código del hilo: instala su TCB antes que nada que lea `%fs`.
extern "C" fn arranque(bloque: u64) -> ! {
    let b = bloque as *const Bloque;
    // En un ELF enlazado el kernel ya dio a este hilo su bloque TLS y rechaza
    // cambiarlo; ese bloque también tiene la ranura, a cero.
    let _ = sys::set_tls(bloque);
    unsafe { ((*b).entrada)((*b).arg) };
    sys::exit(0)
}

/// Arranca `f(arg)` en un hilo nuevo. Devuelve el handle o errno negativo.
pub fn spawn(entry: extern "C" fn(u64) -> !, arg: u64) -> Result<JoinHandle, i64> {
    spawn_con_pila(entry, arg, DEFAULT_STACK)
}

/// Como [`spawn`], con `pila` bytes utilizables (se redondea a páginas).
pub fn spawn_con_pila(
    entry: extern "C" fn(u64) -> !,
    arg: u64,
    pila: usize,
) -> Result<JoinHandle, i64> {
    // SAFETY: misma ABI y mismos argumentos; una función que no vuelve cumple
    // de sobra el contrato de una que puede volver.
    let entry = unsafe {
        core::mem::transmute::<extern "C" fn(u64) -> !, extern "C" fn(u64)>(entry)
    };
    spawn_que_vuelve(entry, arg, pila)
}

/// Como [`spawn_con_pila`] para una función que vuelve: al volver, el hilo sale.
pub fn spawn_que_vuelve(
    entry: extern "C" fn(u64),
    arg: u64,
    pila: usize,
) -> Result<JoinHandle, i64> {
    let largo = (pila as u64)
        .max(PAGINA)
        .checked_next_multiple_of(PAGINA)
        .and_then(|p| p.checked_add(GUARDA + PAGINA))
        .ok_or(-crate::abi::ENOMEM)?;
    let base = sys::mmap(0, largo, u64::MAX, 0);
    if base < 0 {
        return Err(base);
    }
    let base = base as u64;
    // Antes de arrancar el hilo: después ya podría haberse desbordado.
    let rc = sys::mprotect(base, GUARDA, 0);
    GUARDA_INSTALADA.store(rc >= 0, Ordering::Release);

    let bloque = (base + largo - PAGINA) as *mut Bloque;
    // SAFETY: la última página del `mmap` recién hecho, escribible y sin dueño.
    unsafe {
        Tcb::iniciar(&raw mut (*bloque).tcb);
        (&raw mut (*bloque).entrada).write(entry);
        (&raw mut (*bloque).arg).write(arg);
        (&raw mut (*bloque).fin).write(AtomicU32::new(0));
        (&raw mut (*bloque).base).write(base);
        (&raw mut (*bloque).largo).write(largo);
    }
    let tid = sys::thread_spawn(
        arranque as *const () as u64,
        bloque as u64,
        bloque as u64,
        unsafe { &raw const (*bloque).fin } as u64,
    );
    if tid < 0 {
        let _ = sys::munmap(base, largo);
        return Err(tid);
    }
    Ok(JoinHandle { tid: tid as u64, bloque })
}

/// Puntero propio del hilo actual; nulo hasta que se fija. El hilo principal
/// también tiene el suyo.
pub fn ranura() -> *mut u8 {
    let p: *mut u8;
    // SAFETY: `tls_init` y `arranque` dejan `%fs` sobre un TCB válido.
    unsafe {
        core::arch::asm!("mov {}, fs:[{r}]", out(reg) p, r = const RANURA,
            options(nostack, readonly, preserves_flags));
    }
    p
}

/// Guarda `p` en la ranura del hilo actual. Nadie lo libera al salir el hilo.
pub fn fijar_ranura(p: *mut u8) {
    // SAFETY: ver `ranura`.
    unsafe {
        core::arch::asm!("mov fs:[{r}], {}", in(reg) p, r = const RANURA,
            options(nostack, preserves_flags));
    }
}

/// Barrera de generación: el líder incrementa `gen` y hace wake; los
/// workers esperan a que `gen` cambie.
pub struct Barrier {
    pub generation: AtomicU32,
    pub arrived: AtomicU32,
    pub n: u32,
}

impl Barrier {
    pub const fn new(n: u32) -> Self {
        Self {
            generation: AtomicU32::new(0),
            arrived: AtomicU32::new(0),
            n,
        }
    }

    pub fn wait(&self) {
        let g = self.generation.load(Ordering::Acquire);
        let a = self.arrived.fetch_add(1, Ordering::AcqRel) + 1;
        if a >= self.n {
            self.arrived.store(0, Ordering::Release);
            self.generation.fetch_add(1, Ordering::Release);
            let _ = sys::futex_wake(
                &self.generation as *const AtomicU32 as *const u32,
                u64::MAX,
            );
        } else {
            while self.generation.load(Ordering::Acquire) == g {
                let _ = sys::futex_wait(
                    &self.generation as *const AtomicU32 as *const u32,
                    g,
                );
            }
        }
    }
}

/// Handle para join de hilos (futex en el kernel al salir del hilo).
///
/// Soltarlo sin `join` deja el hilo suelto y **no** libera su pila: no hay
/// nadie que sepa cuándo ha dejado de usarla.
pub struct JoinHandle {
    pub tid: u64,
    bloque: *mut Bloque,
}

impl JoinHandle {
    /// Espera a que el hilo salga y devuelve su memoria al sistema.
    pub fn join(self) -> Result<(), i64> {
        unsafe {
            let fin = &raw const (*self.bloque).fin;
            while (*fin).load(Ordering::Acquire) == 0 {
                let _ = sys::futex_wait(fin as *const u32, 0);
            }
            let (base, largo) = ((*self.bloque).base, (*self.bloque).largo);
            match sys::munmap(base, largo) {
                rc if rc < 0 => Err(rc),
                _ => Ok(()),
            }
        }
    }

    /// Entrega el handle como puntero opaco, para pasarlo por una ABI C.
    pub fn into_raw(self) -> *mut u8 {
        self.bloque.cast()
    }

    /// Recupera el handle de [`into_raw`](Self::into_raw). Su `tid` es 0.
    ///
    /// # Safety
    /// `p` viene de `into_raw` y sólo se recupera una vez.
    pub unsafe fn from_raw(p: *mut u8) -> Self {
        Self { tid: 0, bloque: p.cast() }
    }
}
