//! Activación de SSE por hardware. El bootloader deja SSE deshabilitado
//! (CR0.EM=1), pero compilamos con +sse2 (la cripto de sunset lo exige),
//! así que hay que habilitarlo ANTES de ejecutar cualquier instrucción
//! SSE — es lo primero de `kernel_main`.

use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};

/// # Safety
/// Debe llamarse una sola vez, al principio del arranque, antes de que se
/// ejecute código compilado con SSE (registros XMM).
pub fn enable() {
    unsafe {
        Cr0::update(|cr0| {
            cr0.remove(Cr0Flags::EMULATE_COPROCESSOR | Cr0Flags::TASK_SWITCHED); // EM=TS=0
            cr0.insert(Cr0Flags::MONITOR_COPROCESSOR); // MP=1
        });
        Cr4::update(|cr4| {
            // OSFXSR: el SO gestiona el estado FPU/SSE con fxsave/fxrstor.
            cr4.insert(Cr4Flags::OSFXSR);
            // OSXMMEXCPT: excepciones SIMD por #XM en vez de #UD.
            cr4.insert(Cr4Flags::OSXMMEXCPT_ENABLE);
        });
        habilitar_estado_vectorial();
    }
}

/// Select a boot-wide state format after SSE is enabled. Normal images
/// continue to require the existing modern CPU profile.
unsafe fn habilitar_estado_vectorial() {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let f = __cpuid(1);
    let xsave = f.ecx & (1 << 26) != 0;
    let avx = f.ecx & (1 << 28) != 0;
    let fma = f.ecx & (1 << 12) != 0;
    let f16c = f.ecx & (1 << 29) != 0;
    let rdrand = f.ecx & (1 << 30) != 0;
    // CPUID leaf 7 no existe en Nehalem.
    let avx2 = __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx & (1 << 5) != 0;
    // The isolated probe stops before normal kernel initialization. It
    // exercises the FX backend even on a modern CPU; no AVX user code or
    // RDRAND consumer can run in that build.
    let probe = cfg!(feature = "legacy-fpu-probe");
    let legacy = cfg!(any(feature = "legacy-qemu-boot", feature = "legacy-hardware-probe", feature = "legacy-ehci-probe", feature = "legacy-ehci-storage-probe", feature = "legacy-ehci-qemu-boot", feature = "legacy-jitter-probe", feature = "legacy-jitter-qemu-boot"));
    if legacy && (f.ecx & (1 << 20) == 0 || f.edx & (1 << 24) == 0) {
        panic!("legacy: SSE4.2 and FXSAVE required");
    }
    if !probe && !legacy && !(xsave && avx && avx2 && fma && f16c && rdrand) {
        panic!(
            "sse: CPU incompatible con perfil actual: XSAVE={xsave} AVX={avx} AVX2={avx2} FMA={fma} F16C={f16c} RDRAND={rdrand}"
        );
    }
    let mode = if probe || legacy {
        super::fpu::Mode::Fx
    } else {
        super::fpu_layout::select(xsave, avx)
    };
    unsafe {
        match mode {
            super::fpu::Mode::Fx => {
                Cr4::update(|cr4| cr4.remove(Cr4Flags::OSXSAVE));
            }
            super::fpu::Mode::Xsave => {
                Cr4::update(|cr4| cr4.insert(Cr4Flags::OSXSAVE));
                // No unpreserved extended state (AVX-512, PKRU, etc.).
                // XCR0 must match the scheduler's XSAVE mask exactly.
                core::arch::asm!("xsetbv", in("ecx") 0u32,
                    in("eax") 7u32, in("edx") 0u32, options(nostack));
            }
        }
    }
    super::fpu::configure(mode);
}
