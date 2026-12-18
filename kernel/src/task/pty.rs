//! Pseudo-terminales de userspace (molde de las colas SSH).

use alloc::collections::VecDeque;
use spin::Mutex;

use super::Console;
use crate::task;

pub const PTY_MAX: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MasterState {
    Free,
    Open(u32),
    Closing,
}

struct Colas {
    rx: Mutex<VecDeque<u8>>,
    tx: Mutex<VecDeque<u8>>,
    master_open: Mutex<MasterState>,
    size: Mutex<(u32, u32)>, // columnas, filas
}

static COLAS: [Colas; PTY_MAX] = [
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
        master_open: Mutex::new(MasterState::Free),
        size: Mutex::new((80, 24)),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
        master_open: Mutex::new(MasterState::Free),
        size: Mutex::new((80, 24)),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
        master_open: Mutex::new(MasterState::Free),
        size: Mutex::new((80, 24)),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
        master_open: Mutex::new(MasterState::Free),
        size: Mutex::new((80, 24)),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
        master_open: Mutex::new(MasterState::Free),
        size: Mutex::new((80, 24)),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
        master_open: Mutex::new(MasterState::Free),
        size: Mutex::new((80, 24)),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
        master_open: Mutex::new(MasterState::Free),
        size: Mutex::new((80, 24)),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
        master_open: Mutex::new(MasterState::Free),
        size: Mutex::new((80, 24)),
    },
];

static FG_PTY: [core::sync::atomic::AtomicU64; PTY_MAX] =
    [const { core::sync::atomic::AtomicU64::new(0) }; PTY_MAX];

fn colas(slot: usize) -> Option<&'static Colas> {
    COLAS.get(slot)
}

pub fn fg_pgid(slot: u8) -> u64 {
    FG_PTY
        .get(slot as usize)
        .map(|a| a.load(core::sync::atomic::Ordering::Relaxed))
        .unwrap_or(0)
}

pub fn set_fg_pgid(slot: u8, pgid: u64) {
    if let Some(a) = FG_PTY.get(slot as usize) {
        a.store(pgid, core::sync::atomic::Ordering::Relaxed);
    }
}

pub fn set_size(slot: u8, cols: u32, rows: u32) -> Result<(), i64> {
    if cols == 0 || rows == 0 || cols > 1000 || rows > 1000 {
        return Err(-soso_abi::EINVAL);
    }
    let c = colas(slot as usize).ok_or(-soso_abi::EINVAL)?;
    let antes = core::mem::replace(&mut *c.size.lock(), (cols, rows));
    if antes != (cols, rows) {
        task::signal_console(Console::Pty(slot), soso_abi::SIGWINCH as u8);
    }
    Ok(())
}

pub fn size(slot: u8) -> (u32, u32) {
    colas(slot as usize)
        .map(|c| *c.size.lock())
        .unwrap_or((80, 24))
}

pub fn rx_has_data(slot: u8) -> bool {
    colas(slot as usize).is_some_and(|c| !c.rx.lock().is_empty())
}

pub fn rx_pop(slot: u8) -> Option<u8> {
    colas(slot as usize)?.rx.lock().pop_front()
}

pub fn tx_push(slot: u8, data: &[u8]) {
    let Some(c) = colas(slot as usize) else {
        return;
    };
    let mut tx = c.tx.lock();
    let mut prev = tx.back().copied();
    for &b in data {
        if b == b'\n' && prev != Some(b'\r') {
            tx.push_back(b'\r');
        }
        tx.push_back(b);
        prev = Some(b);
    }
}

pub fn alloc_slot() -> Result<u8, i64> {
    // PROCS -> slot state. A killed slave may still be Running on
    // another CPU. Do not reuse its console until it has stopped.
    let procs = super::PROCS.lock();
    for slot in 0..PTY_MAX {
        let Some(c) = colas(slot) else { continue; };
        let mut open = c.master_open.lock();
        if *open != MasterState::Free || procs.iter().any(|p|
            p.console == Console::Pty(slot as u8) &&
            (!matches!(p.state, super::State::Zombie(_))
                || crate::arch::percpu::pid_en_ejecucion(p.pid))) {
            continue;
        }
        c.rx.lock().clear();
        c.tx.lock().clear();
        *c.size.lock() = (80, 24);
        set_fg_pgid(slot as u8, 0);
        *open = MasterState::Open(1);
        return Ok(slot as u8);
    }
    Err(-soso_abi::EMFILE)
}

/// Called under PROCS at slave publication. Closing never holds the
/// slot state while acquiring PROCS.
pub(super) fn accepting_slave(slot: u8) -> bool {
    colas(slot as usize).is_some_and(|c| matches!(*c.master_open.lock(), MasterState::Open(_)))
}

/// A copied master descriptor or an in-flight I/O holds one reference.
pub(super) fn retain_master(slot: u8) {
    if let Some(c) = colas(slot as usize) {
        let mut state = c.master_open.lock();
        if let MasterState::Open(n) = *state {
            // Saturation is fail-closed (a leaked reference, not early close).
            *state = MasterState::Open(n.saturating_add(1));
        }
    }
}

fn release_master(slot: u8) -> bool {
    let Some(c) = colas(slot as usize) else { return false; };
    let mut state = c.master_open.lock();
    match *state {
        MasterState::Open(1) => { *state = MasterState::Closing; true }
        MasterState::Open(n) if n > 1 && n < u32::MAX => {
            *state = MasterState::Open(n - 1); false
        }
        _ => false,
    }
}

/// Keep an I/O's slot alive after dropping PROCS. Drop only queues a
/// final close; it never obtains PROCS or waits on a console.
pub(super) struct MasterPin(u8);
impl MasterPin {
    pub(super) fn new(slot: u8) -> Self {
        retain_master(slot);
        Self(slot)
    }
    pub(super) fn slot(&self) -> u8 { self.0 }
}
impl Drop for MasterPin {
    fn drop(&mut self) { cerrar_master_diferido(self.0); }
}

/// Maestros cuyo cierre se aplazó: un bit por ranura.
///
/// `close_master` pide `PROCS` (mata a quien cuelga de esa consola), y
/// `close_all_fds` se llama con `PROCS` ya cogido (salida, `kill`, planificador).
/// Cerrarlo ahí era un autobloqueo con las interrupciones apagadas: al salir
/// `soso-wm` con terminales abiertas la máquina entera se congelaba.
static CIERRES_PENDIENTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Anota el cierre de un maestro para hacerlo sin candados (`drenar_cierres`).
pub fn cerrar_master_diferido(slot: u8) {
    if release_master(slot) {
        CIERRES_PENDIENTES.fetch_or(1 << slot, core::sync::atomic::Ordering::AcqRel);
    }
}

/// Aplica los cierres aplazados. Hay que llamarla **sin** `PROCS` cogido.
pub fn drenar_cierres() {
    if CIERRES_PENDIENTES.load(core::sync::atomic::Ordering::Relaxed) == 0 {
        return;
    }
    let mask = CIERRES_PENDIENTES.swap(0, core::sync::atomic::Ordering::AcqRel);
    for slot in 0..PTY_MAX as u8 {
        if mask & (1 << slot) != 0 {
            finish_close(slot);
        }
    }
}

pub fn close_master(slot: u8) {
    if release_master(slot) { finish_close(slot); }
}

fn finish_close(slot: u8) {
    let Some(c) = colas(slot as usize) else { return; };
    // Closing stays reserved during kill_console; no slot lock crosses
    // into PROCS. Allocation also checks for old slaves still running.
    task::kill_console(Console::Pty(slot));
    c.rx.lock().clear();
    c.tx.lock().clear();
    set_fg_pgid(slot, 0);
    *c.master_open.lock() = MasterState::Free;
}

/// Only used by the disposable desktop probe, which is the sole PTY
/// consumer before the SSH acceptance session. Pending closes do not
/// count as released.
#[cfg(feature="v12-test-desktop-apps")]
pub(super) fn probe_all_masters_released() -> bool {
    CIERRES_PENDIENTES.load(core::sync::atomic::Ordering::Acquire) == 0
        && COLAS.iter().all(|c| *c.master_open.lock() == MasterState::Free)
}

/// ¿Tiene el maestro algo que leer? Con el candado ocupado, «sí»: despertar de
/// más sólo cuesta una lectura vacía.
pub fn master_legible(slot: u8) -> bool {
    let Some(c) = colas(slot as usize) else {
        return true;
    };
    c.tx.try_lock().map_or(true, |tx| !tx.is_empty())
}

pub fn master_try_read(slot: u8, dst: &mut [u8]) -> usize {
    let Some(c) = colas(slot as usize) else {
        return 0;
    };
    let mut tx = c.tx.lock();
    let n = dst.len().min(tx.len());
    for i in 0..n {
        if let Some(b) = tx.pop_front() {
            dst[i] = b;
        }
    }
    n
}

pub fn master_write(slot: u8, data: &[u8]) {
    let Some(c) = colas(slot as usize) else {
        return;
    };
    let console = Console::Pty(slot);
    for &b in data {
        if let Some(sig) = task::senal_de_tecla(b) {
            task::signal_console(console, sig as u8);
            continue;
        }
        c.rx.lock().push_back(b);
    }
    wake_tty_waiters(console);
}

/// Avisa al planificador de que hay entrada. **No** se pasa al lector a `Runnable`
/// aquí: el lector de tty bloqueado necesita que alguien le copie los bytes y le
/// ponga `rax`, y eso lo hace el bucle de `WaitingTty` del planificador. Despertarlo
/// a mano lo reanudaba con `rax` sin tocar y nada copiado: `sosh` en un PTY leía EOF
/// con la primera tecla y salía.
fn wake_tty_waiters(_console: Console) {
    task::kick_if_tty_waiting();
}
