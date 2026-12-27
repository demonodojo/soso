//! FPU/SSE/AVX state: XSAVE for AVX CPUs; FXSAVE for SSE-only CPUs.
//! FXSAVE does NOT preserve upper YMM halves. A single boot-wide format
//! is selected before interrupts or scheduling; never mix formats across APs.
//! The normal userspace still requires AVX2/FMA, so the legacy mode is
//! currently reachable only in the isolated early boot probe.

use core::sync::atomic::{AtomicU8, Ordering};
pub(crate) use super::fpu_layout::Mode;
use super::fpu_layout::{self, XSAVE_MASK};

/// Read directly by the naked timer stubs. AtomicU8 has the size/alignment
/// of u8; value 0 is unconfigured and interrupts must still be disabled.
pub(crate) static FPU_MODE: AtomicU8 = AtomicU8::new(0);
const _: () = assert!(core::mem::size_of::<AtomicU8>() == 1);
const _: () = assert!(Mode::Fx as u8 == 1 && Mode::Xsave as u8 == 2);

pub(crate) fn configure(mode: Mode) {
    match FPU_MODE.compare_exchange(0, mode as u8, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {}
        Err(previous) => assert_eq!(previous, mode as u8, "SMP: incompatible FPU state format"),
    }
}

#[inline]
pub(crate) fn mode() -> Mode {
    match FPU_MODE.load(Ordering::Acquire) {
        1 => Mode::Fx,
        2 => Mode::Xsave,
        _ => panic!("FPU state format not configured"),
    }
}

/// Keep process, interrupt scratch and SigFrame storage exactly as before.
/// FXSAVE consumes the first 512 bytes only; XSAVE needs 832 for mask 7.
#[repr(C, align(64))]
#[derive(Clone)]
pub struct FpuArea(pub [u8; 1024]);

const _: () = assert!(core::mem::size_of::<FpuArea>() == 1024);
const _: () = assert!(core::mem::align_of::<FpuArea>() == 64);

impl FpuArea {
    pub const fn empty() -> Self {
        Self([0; 1024])
    }

    pub fn inicial() -> Self {
        Self(fpu_layout::initial(mode()))
    }
}

/// Validate untrusted sigreturn images before a hardware restore.
pub fn imagen_valida(area: &[u8; 1024]) -> bool {
    fpu_layout::valid(mode(), area)
}

/// # Safety
/// FPU mode configured on this CPU, aligned destination; no mode changes.
/// The caller must not run SIMD code before saving a live user context.
#[inline(always)]
pub unsafe fn save(area: &mut FpuArea) {
    unsafe {
        match mode() {
            Mode::Fx => core::arch::asm!(
                "fxsave64 [{area}]",
                area = in(reg) area.0.as_mut_ptr(), options(nostack),
            ),
            Mode::Xsave => core::arch::asm!(
                "xsave64 [{area}]",
                area = in(reg) area.0.as_mut_ptr(),
                in("rax") XSAVE_MASK, in("rdx") 0u64, options(nostack),
            ),
        }
    }
}

/// # Safety
/// FPU mode configured; area contains a valid state in that format.
/// No compiler-generated SIMD may run after restoring a user context
/// before returning to the user (same requirement as the existing scheduler).
#[inline(always)]
pub unsafe fn restore(area: &FpuArea) {
    unsafe {
        match mode() {
            Mode::Fx => core::arch::asm!(
                "fxrstor64 [{area}]",
                area = in(reg) area.0.as_ptr(),
                options(nostack, readonly),
            ),
            Mode::Xsave => core::arch::asm!(
                "xrstor64 [{area}]",
                area = in(reg) area.0.as_ptr(),
                in("rax") XSAVE_MASK, in("rdx") 0u64, options(nostack, readonly),
            ),
        }
    }
}

/// Only the BSP uses this scratch; APs have independent areas via GS.
pub static mut TIMER_FPU: FpuArea = FpuArea::empty();

/// Isolated probe: compare x87 control, MXCSR and two XMM registers after
/// saving/restoring. Use a single asm block so the compiler cannot silently
/// reuse an XMM register between the operations. This is not a timer/SMP
/// or userspace context-switch test.
#[cfg(feature = "legacy-fpu-probe")]
pub(crate) fn probe_fx() {
    assert_eq!(mode(), Mode::Fx);
    let initial = FpuArea::inicial();
    let mut original = FpuArea::empty();
    let mut saved = FpuArea::empty();
    let first = [0x35u8; 16];
    let last = [0xacu8; 16];
    let mut observed = [0u8; 32];
    let fcw = 0x077fu16;
    let mxcsr = 0x3f80u32;
    let mut observed_fcw = 0u16;
    let mut observed_mxcsr = 0u32;
    unsafe {
        core::arch::asm!(
            "fxsave64 [{original}]",
            "fxrstor64 [{initial}]",
            "movdqu xmm0, [{first}]",
            "movdqu xmm15, [{last}]",
            "fldcw [{fcw}]",
            "ldmxcsr [{mxcsr}]",
            "fxsave64 [{saved}]",
            "pxor xmm0, xmm0",
            "pxor xmm15, xmm15",
            "fxrstor64 [{initial}]",
            "fxrstor64 [{saved}]",
            "movdqu [{observed}], xmm0",
            "movdqu [{observed} + 16], xmm15",
            "fnstcw [{observed_fcw}]",
            "stmxcsr [{observed_mxcsr}]",
            "fxrstor64 [{original}]",
            original = in(reg) original.0.as_mut_ptr(),
            initial = in(reg) initial.0.as_ptr(),
            first = in(reg) first.as_ptr(),
            last = in(reg) last.as_ptr(),
            fcw = in(reg) &fcw,
            mxcsr = in(reg) &mxcsr,
            saved = in(reg) saved.0.as_mut_ptr(),
            observed = in(reg) observed.as_mut_ptr(),
            observed_fcw = in(reg) &mut observed_fcw,
            observed_mxcsr = in(reg) &mut observed_mxcsr,
            options(nostack),
        );
    }
    assert!(imagen_valida(&saved.0));
    assert_eq!(observed[..16], first);
    assert_eq!(observed[16..], last);
    assert_eq!(observed_fcw, fcw);
    assert_eq!(observed_mxcsr, mxcsr);
}
