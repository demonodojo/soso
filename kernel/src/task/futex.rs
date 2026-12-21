//! Futex-lite: wait/wake sobre una dirección de usuario (word de 32 bits).
//!
//! Clave = (pml4 físico, dirección virtual): los hilos del mismo proceso
//! comparten PML4 y ven la misma dirección.
//!
//! El estado de cada tarea bajo PROCS es la única fuente de verdad.
//! No hay colas auxiliares que puedan acumular esperas vencidas.
//! La comprobación de la palabra y el bloqueo comparten el lock con wake.

use super::{Context, State, PROCS};

/// Si `*uaddr == expected`, bloquea al proceso actual en `WaitingFutex`.
/// No vuelve. Si el valor ya cambió, restaura `Runnable` con rax=0 y
/// replanifica (equivalente a "wait no-op").
///
/// `timeout_ms` es **relativo** y `0` = sin plazo, como en `read_timeout`,
/// `ping`, `tcp_connect` y `tcp_accept`: el instante límite lo calcula el
/// kernel. Al vencer, el planificador despierta al proceso con `-ETIMEDOUT`,
/// que es lo que permite a quien llama distinguir «expiró» de «me
/// despertaron» (T73).
pub fn wait_or_resume(
    pml4: u64,
    uaddr: u64,
    expected: u32,
    timeout_ms: u64,
    ctx: Context,
) -> ! {
    x86_64::instructions::interrupts::disable();
    let pid = super::current_pid();
    {
        let mut procs = PROCS.lock();
        let idx = procs.iter().position(|p| p.pid == pid).expect("futex sin proceso");
        if procs[idx].kill_pending {
            let code = procs[idx].kill_code;
            drop(procs);
            super::exit_current(code);
        }
        // `PROCS` ya está cogido: `read_u32_user` lo pediría otra vez (por
        // `with_current`) y esta CPU se quedaría girando consigo misma con las
        // interrupciones apagadas. Se lee con el espacio que ya tenemos.
        let actual = procs
            .iter()
            .find(|p| p.pid == pid)
            .and_then(|p| p.space.as_ref())
            .and_then(|space| {
                let mut b = [0u8; 4];
                super::uaccess::copy_from_space(space, uaddr, &mut b).ok()?;
                Some(u32::from_le_bytes(b))
            })
            .unwrap_or(expected.wrapping_add(1));
        // No more user memory accesses. Publish the handoff under the
        // process-table lock for both the changed-word and waiting paths.
        super::addrspace::activate_kernel();
        if actual != expected {
            procs[idx].ctx = ctx;
            procs[idx].ctx.rax = 0;
            procs[idx].state = State::Runnable;
            crate::arch::percpu::set_current_pid(0);
            drop(procs);
            super::schedule();
        }
        // El plazo se ancla **aquí**, no en `sys_futex`: entre una cosa y otra
        // hay un lock que puede tardar, y anclarlo antes lo acortaría en
        // silencio.
        let deadline_ms = if timeout_ms == 0 {
            0
        } else {
            crate::arch::pit::uptime_ms().saturating_add(timeout_ms)
        };
        procs[idx].ctx = ctx;
        procs[idx].state = State::WaitingFutex { pml4, uaddr, deadline_ms };
        crate::arch::percpu::set_current_pid(0);
    }
    super::schedule();
}

/// Despierta hasta `n` procesos esperando en `(pml4, uaddr)`.
/// Devuelve cuántos despertó.
pub fn wake(pml4: u64, uaddr: u64, n: u64) -> u64 {
    if n == 0 { return 0; }
    let mut woken = 0u64;
    let mut procs = PROCS.lock();
    for p in procs.iter_mut() {
        if woken == n { break; }
        if matches!(p.state, State::WaitingFutex { pml4: pp, uaddr: ua, .. }
            if pp == pml4 && ua == uaddr)
        {
            p.state = State::Runnable;
            p.ctx.rax = 0;
            woken += 1;
        }
    }
    drop(procs);
    if woken > 0 {
        crate::arch::apic::kick_idle_cpus();
    }
    woken
}
