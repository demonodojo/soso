//! Pila propia para lo que no cabe en la del kernel.
//!
//! Sin optimizar, que es como el kernel compila sus dependencias, ML-DSA-65
//! pide hasta 640 KiB para derivar una clave, 256 para firmar y 384 para
//! verificar (medido, 2026-12-25). La pila de kernel de cada CPU tiene 256 y
//! nada la guarda por debajo. El exceso cae sin avisar en `IST_STACKS` o, en
//! una secundaria, en la cima de la pila de la CPU anterior: pánico allí con un
//! `rip` basura y firma buena dada por falsa aquí.

use alloc::boxed::Box;

const PILA: usize = soso_firma::STACK;

/// Una pila que se conserva entre usos. No queda cogida mientras se usa: si
/// alguien más la pide a la vez, tendrá una nueva.
pub(crate) struct Guardada(spin::Mutex<Option<Box<[u8]>>>);

impl Guardada {
    pub(crate) const fn new() -> Self { Self(spin::Mutex::new(None)) }

    /// Como `con_pila_propia`, sin reservarla cada vez.
    pub(crate) fn con<F: FnOnce() -> R, R>(&self, f: F) -> R {
        let guardada = self.0.lock().take();
        let mut pila = guardada.unwrap_or_else(nueva);
        let r = ejecutar(&mut pila, f);
        *self.0.lock() = Some(pila);
        r
    }
}

fn nueva() -> Box<[u8]> { alloc::vec![0u8; PILA].into_boxed_slice() }

/// Ejecuta `f` sobre una pila de montón de 1 MiB.
pub(crate) fn con_pila_propia<F: FnOnce() -> R, R>(f: F) -> R { ejecutar(&mut nueva(), f) }

/// Como `con_pila_propia`, con el tamaño pedido. Devuelve también cuánta pila
/// llegó a tocarse y la borra antes de soltarla.
#[cfg(feature = "v12-encrypted-root")]
pub(crate) fn con_pila_medida<F: FnOnce() -> R, R>(bytes: usize, f: F) -> (R, usize) {
    let mut pila = alloc::vec![0u8; bytes].into_boxed_slice();
    let r = ejecutar(&mut pila, f);
    let libre = pila.iter().take_while(|&&b| b == 0).count();
    pila.fill(0);
    core::hint::black_box(&pila);
    (r, bytes - libre)
}

fn ejecutar<F: FnOnce() -> R, R>(pila: &mut [u8], f: F) -> R {
    extern "C" fn trampolin<F: FnOnce() -> R, R>(dato: *mut (Option<F>, Option<R>)) {
        let (f, r) = unsafe { &mut *dato };
        *r = Some((f.take().expect("pila propia: cierre ya consumido"))());
    }
    // Alineada a 16: el `call` deja rsp%16==8 en la entrada, como exige el ABI.
    let tope = (pila.as_mut_ptr() as usize + pila.len()) & !15;
    let mut dato: (Option<F>, Option<R>) = (Some(f), None);
    unsafe {
        core::arch::asm!(
            "mov r12, rsp",
            "mov rsp, {tope}",
            "call {entrada}",
            "mov rsp, r12",
            tope = in(reg) tope,
            entrada = in(reg) trampolin::<F, R> as *const () as usize,
            in("rdi") &raw mut dato,
            out("r12") _,
            clobber_abi("C"),
        );
    }
    dato.1.expect("pila propia: el cierre no terminó")
}
