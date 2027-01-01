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

/// Una función que se queda a medias en su propia pila hasta que se la vuelve
/// a llamar. Sirve para conservar préstamos anidados que no se pueden guardar
/// en una estructura, como los de un volumen cifrado montado.
///
/// No se libera: lo que guarda puede ser secreto. Con punteros y no con `Box`
/// porque la corrutina sigue usando la memoria cuando la estructura se mueve.
#[cfg(feature = "v12-encrypted-root")]
pub(crate) struct Corrutina { pila: *mut [u8], cruce: *mut Cruce }

#[cfg(feature = "v12-encrypted-root")]
pub(crate) struct Cruce { dentro: usize, fuera: usize }

#[cfg(feature = "v12-encrypted-root")]
impl Corrutina {
    /// Al fondo de la pila: si cambia, la pila se ha quedado corta.
    const CENTINELA: [u8; 16] = *b"fin-de-la-pila!!";

    /// No ejecuta nada todavía. `entrada` recibe el cruce con el que cede y
    /// `dato`, que tiene que seguir en su sitio mientras viva la corrutina.
    pub(crate) fn nueva<T>(bytes: usize, entrada: extern "C" fn(*mut Cruce, *mut T) -> !, dato: *mut T) -> Self {
        let mut pila = alloc::vec![0u8; bytes].into_boxed_slice();
        pila[..16].copy_from_slice(&Self::CENTINELA);
        let pila = Box::into_raw(pila);
        let tope = (pila as *mut u8 as usize + pila.len()) & !15;
        let cruce = Box::into_raw(Box::new(Cruce { dentro: 0, fuera: 0 }));
        // Lo que `cambiar` saca al entrar: r15, r14, r13, r12, rbx, rbp, rip.
        let marco: [usize; 7] = [0, dato as usize, entrada as *const () as usize,
            cruce as usize, 0, 0, arranque as *const () as usize];
        let dentro = tope - size_of_val(&marco);
        unsafe {
            (dentro as *mut [usize; 7]).write(marco);
            (*cruce).dentro = dentro;
        }
        Self { pila, cruce }
    }

    /// Sigue la corrutina hasta que ceda.
    pub(crate) fn entrar(&mut self) {
        unsafe { cambiar(&raw mut (*self.cruce).fuera, (*self.cruce).dentro) };
        assert!(self.vista()[..16] == Self::CENTINELA, "corrutina: pila agotada");
    }

    /// Mientras está parada.
    fn vista(&self) -> &[u8] { unsafe { &*self.pila } }

    /// Cuánta pila ha llegado a tocarse.
    #[cfg(feature = "v12-test-encrypted-root")]
    pub(crate) fn usada(&self) -> usize {
        let pila = &self.vista()[16..];
        pila.len() - pila.iter().take_while(|&&b| b == 0).count()
    }
}

#[cfg(feature = "v12-encrypted-root")]
impl Cruce {
    /// Vuelve a quien llamó a `entrar`. Sólo desde dentro de la corrutina.
    pub(crate) unsafe fn ceder(cruce: *mut Cruce) {
        unsafe { cambiar(&raw mut (*cruce).dentro, (*cruce).fuera) };
    }
}

/// Guarda aquí y sigue allí, con los registros que el ABI manda conservar.
#[cfg(feature = "v12-encrypted-root")]
#[unsafe(naked)]
unsafe extern "C" fn cambiar(_guardar: *mut usize, _seguir: usize) {
    core::arch::naked_asm!(
        "push rbp", "push rbx", "push r12", "push r13", "push r14", "push r15",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rbx", "pop rbp",
        "ret",
    )
}

/// Primera entrada, con rsp%16==0: el `call` lo deja como exige el ABI.
#[cfg(feature = "v12-encrypted-root")]
#[unsafe(naked)]
unsafe extern "C" fn arranque() -> ! {
    core::arch::naked_asm!("mov rdi, r12", "mov rsi, r14", "call r13", "ud2")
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
