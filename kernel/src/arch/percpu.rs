//! Datos por-CPU accesibles vía GS base (`IA32_GS_BASE`, MSR 0xC0000101):
//! cada core apunta su GS a su propia instancia de `PerCpu`, así que
//! `gs:OFFSET` siempre lee/escribe el campo de "este" core sin tener que
//! calcular antes qué CPU es (a diferencia de una tabla indexada por APIC
//! id). Necesario para que el scheduler y la entrada de syscall dejen de
//! asumir un único core: hoy referencian `KSTACK`/`USER_RSP_SCRATCH` por
//! símbolo fijo desde ensamblador desnudo, lo que con SMP haría que dos
//! cores pisaran la misma pila.
//!
//! Los offsets son fijos y los usa directamente ensamblador desnudo
//! (`task::ap_timer_isr`, `task::syscall::ap_syscall_entry`): si se
//! reordena esta struct hay que actualizar esos sitios a la vez.

use crate::arch::fpu::FpuArea;
use crate::arch::smp::MAX_CPUS;
use x86_64::registers::model_specific::Msr;

const IA32_GS_BASE: u32 = 0xC000_0101;

#[repr(C)]
struct PerCpu {
    kstack_top: u64,
    current_pid: u64,
    cpu_index: u64,
    fpu_scratch: u64,
    syscall_scratch: u64,
}

pub const OFF_KSTACK_TOP: usize = 0;
pub const OFF_CURRENT_PID: usize = 8;
pub const OFF_CPU_INDEX: usize = 16;
pub const OFF_FPU_SCRATCH: usize = 24;
pub const OFF_SYSCALL_SCRATCH: usize = 32;

static mut PERCPU: [PerCpu; MAX_CPUS] = [const {
    PerCpu {
        kstack_top: 0,
        current_pid: 0,
        cpu_index: 0,
        fpu_scratch: 0,
        syscall_scratch: 0,
    }
}; MAX_CPUS];

/// Área xsave por-CPU para las ISR de timer (BSP y AP la necesitan cada una
/// la suya): fuera de `PerCpu` porque `FpuArea` exige alineación de 64 B.
#[repr(align(64))]
struct FpuSlot(#[allow(dead_code)] FpuArea);
static mut FPU_SCRATCH: [FpuSlot; MAX_CPUS] = [const { FpuSlot(FpuArea::empty()) }; MAX_CPUS];

/// Inicializa y activa el bloque per-CPU de la CPU actual (`cpu`: 0 = BSP).
/// Llamar UNA vez por core, con `kstack_top` ya decidido para ese core.
pub fn init(cpu: usize, kstack_top: u64) {
    unsafe {
        let p = &raw mut PERCPU[cpu];
        (*p).kstack_top = kstack_top;
        (*p).current_pid = 0;
        (*p).cpu_index = cpu as u64;
        (*p).fpu_scratch = (&raw mut FPU_SCRATCH[cpu]) as u64;
        (*p).syscall_scratch = 0;
        Msr::new(IA32_GS_BASE).write(p as u64);
    }
}

#[inline]
pub fn current_pid() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!(
            "mov {v}, gs:[{off}]",
            v = out(reg) v,
            off = const OFF_CURRENT_PID,
            options(nostack, preserves_flags, readonly),
        );
    }
    v
}

#[inline]
pub fn set_current_pid(pid: u64) {
    unsafe {
        core::arch::asm!(
            "mov gs:[{off}], {pid}",
            pid = in(reg) pid,
            off = const OFF_CURRENT_PID,
            options(nostack, preserves_flags),
        );
    }
}

/// Puntero al `FpuArea` xsave de este core (para la ISR de timer de un AP,
/// que necesita leerlo/escribirlo con una dirección en tiempo de ejecución
/// en vez de un símbolo fijo).
#[inline]
pub fn fpu_scratch_ptr() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!(
            "mov {v}, gs:[{off}]",
            v = out(reg) v,
            off = const OFF_FPU_SCRATCH,
            options(nostack, preserves_flags, readonly),
        );
    }
    v
}

#[inline]
pub fn cpu_index() -> usize {
    let v: u64;
    unsafe {
        core::arch::asm!(
            "mov {v}, gs:[{off}]",
            v = out(reg) v,
            off = const OFF_CPU_INDEX,
            options(nostack, preserves_flags, readonly),
        );
    }
    v as usize
}

/// PID que ejecuta la CPU `cpu` (0 = ninguna). Lectura directa de la tabla
/// estática (no GS): sirve para saber si un pid sigue en ring 3 en otro
/// core antes de liberar su AddrSpace.
pub fn pid_of_cpu(cpu: usize) -> u64 {
    if cpu >= MAX_CPUS {
        return 0;
    }
    unsafe { (&raw const PERCPU[cpu]).read().current_pid }
}

/// ¿Algún core tiene este pid como `current_pid`?
pub fn pid_en_ejecucion(pid: u64) -> bool {
    if pid == 0 {
        return false;
    }
    (0..MAX_CPUS).any(|c| pid_of_cpu(c) == pid)
}


// Diagnostic lock telemetry. Enabled only in builds with SOSO_LOCK_DIAG=1;
// no GS dereference before per-CPU initialization, no logging or allocation
// in the lock paths. The QEMU monitor can inspect this memory even if all
// CPUs are spinning and the guest's serial console cannot make progress.
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU64, Ordering};

const DIAG_SLOTS: usize = MAX_CPUS + 1; // final slot = GS not initialized
pub const LOCK_PROCS: usize = 0;
pub const LOCK_FS: usize = 1;
pub const LOCK_CONSOLE: usize = 2;
pub const LOCK_TALC: usize = 3;
pub const LOCK_HEAP_NOTES: usize = 4;
const LOCK_COUNT: usize = 5;

#[repr(C)]
struct LockStats {
    owner: AtomicU64, // 0 = free/transition, otherwise slot + 1
    acquired: AtomicU64,
    contended: AtomicU64,
    try_misses: AtomicU64,
    waiting: [AtomicU64; DIAG_SLOTS],
}

impl LockStats {
    const fn new() -> Self {
        Self {
            owner: AtomicU64::new(0),
            acquired: AtomicU64::new(0),
            contended: AtomicU64::new(0),
            try_misses: AtomicU64::new(0),
            waiting: [const { AtomicU64::new(0) }; DIAG_SLOTS],
        }
    }

    fn acquired(&self, slot: usize) {
        self.owner.store(slot as u64 + 1, Ordering::Release);
        self.acquired.fetch_add(1, Ordering::Relaxed);
    }
}

static LOCK_STATS: [LockStats; LOCK_COUNT] = [const { LockStats::new() }; LOCK_COUNT];
const LOCK_WORDS: usize = 4 + DIAG_SLOTS;
const _: () = assert!(core::mem::size_of::<LockStats>() == LOCK_WORDS * 8);

#[inline(always)]
pub(crate) fn lock_diag_enabled() -> bool {
    option_env!("SOSO_LOCK_DIAG") == Some("1")
}

// Read the base itself, not memory through GS: this is valid even in the
// bootloader's initial context or before an AP has installed its PerCpu.
pub(crate) fn diagnostic_cpu_slot() -> usize {
    let gs = unsafe { Msr::new(IA32_GS_BASE).read() } as usize;
    let base = (&raw const PERCPU) as usize;
    let stride = core::mem::size_of::<PerCpu>();
    match gs.checked_sub(base) {
        Some(off) if off % stride == 0 && off / stride < MAX_CPUS => off / stride,
        _ => MAX_CPUS,
    }
}

/// Emit a single anchor outside any tracked critical section. Its address is
/// the actual relocated guest virtual address, not the ELF link address.
pub fn log_lock_diag_anchor() {
    if lock_diag_enabled() {
        crate::println!(
            "SOSO_LOCK_DIAG addr={:#x} words={} slots={} locks={}",
            LOCK_STATS.as_ptr() as usize, LOCK_WORDS, DIAG_SLOTS, LOCK_COUNT
        );
    }
}

/// Keep the ordinary spin mutex and its acquisition semantics; add only
/// atomic telemetry when explicitly enabled. No lock-order change.
pub struct TrackedMutex<T> {
    inner: spin::Mutex<T>,
    index: usize,
}

pub struct TrackedGuard<'a, T> {
    inner: spin::MutexGuard<'a, T>,
    stats: Option<&'static LockStats>,
}

impl<T> TrackedMutex<T> {
    pub const fn new(value: T, index: usize) -> Self {
        Self { inner: spin::Mutex::new(value), index }
    }

    #[inline]
    pub fn lock(&self) -> TrackedGuard<'_, T> {
        if !lock_diag_enabled() {
            return TrackedGuard { inner: self.inner.lock(), stats: None };
        }
        let stats = &LOCK_STATS[self.index];
        let slot = diagnostic_cpu_slot();
        let guard = if let Some(guard) = self.inner.try_lock() {
            guard
        } else {
            stats.contended.fetch_add(1, Ordering::Relaxed);
            stats.waiting[slot].fetch_add(1, Ordering::Relaxed);
            let guard = self.inner.lock();
            stats.waiting[slot].fetch_sub(1, Ordering::Relaxed);
            guard
        };
        stats.acquired(slot);
        TrackedGuard { inner: guard, stats: Some(stats) }
    }

    #[inline]
    pub fn try_lock(&self) -> Option<TrackedGuard<'_, T>> {
        let guard = self.inner.try_lock();
        if !lock_diag_enabled() {
            return guard.map(|inner| TrackedGuard { inner, stats: None });
        }
        let stats = &LOCK_STATS[self.index];
        match guard {
            Some(inner) => {
                stats.acquired(diagnostic_cpu_slot());
                Some(TrackedGuard { inner, stats: Some(stats) })
            }
            None => {
                stats.try_misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    #[inline]
    pub fn is_locked(&self) -> bool {
        self.inner.is_locked()
    }
}

impl<T> Deref for TrackedGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T { &self.inner }
}

impl<T> DerefMut for TrackedGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T { &mut self.inner }
}

impl<T> Drop for TrackedGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(stats) = self.stats {
            // Clear before releasing the inner guard, never afterwards:
            // a new owner must not have its record erased by the old one.
            stats.owner.store(0, Ordering::Release);
        }
    }
}
