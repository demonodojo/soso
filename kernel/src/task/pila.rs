//! Pila propia para lo que no cabe en la del kernel.
//!
//! ML-DSA-65 sin optimizar pide 264 KiB para derivar una clave y más de 320
//! para verificar una firma; la pila de kernel de cada CPU tiene 256 y nada la
//! guarda por debajo. El exceso cae sin avisar en `IST_STACKS` o, en una
//! secundaria, en la cima de la pila de la CPU anterior: pánico allí con un
//! `rip` basura y firma buena dada por falsa aquí.

/// Ejecuta `f` sobre una pila de montón de 1 MiB.
pub(crate) fn con_pila_propia<F: FnOnce() -> R, R>(f: F) -> R {
    const PILA: usize = soso_firma::STACK;
    extern "C" fn trampolin<F: FnOnce() -> R, R>(dato: *mut (Option<F>, Option<R>)) {
        let (f, r) = unsafe { &mut *dato };
        *r = Some((f.take().expect("pila propia: cierre ya consumido"))());
    }
    let pila = alloc::vec![0u8; PILA].into_boxed_slice();
    // Alineada a 16: el `call` deja rsp%16==8 en la entrada, como exige el ABI.
    let tope = (pila.as_ptr() as usize + PILA) & !15;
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
    drop(pila);
    dato.1.expect("pila propia: el cierre no terminó")
}
