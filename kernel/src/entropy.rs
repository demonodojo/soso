//! One kernel entropy boundary for getrandom, ASLR, boot identity and
//! /dev/{u,}random. No clock/counter fallback. RDRAND remains the normal
//! source; the feature-gated virtual backend is not a physical Dell solution.
use core::arch::x86_64::{__cpuid, _rdrand64_step};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error { Unavailable, Failed }

#[cfg(any(feature = "legacy-qemu-entropy", feature = "legacy-jitter-qemu-boot"))]
static VIRTUAL: spin::Mutex<Option<crate::entropy_drbg::Drbg>> = spin::Mutex::new(None);

/// QEMU fixture only: the collector stays alive so a safe-context executor can
/// run health tests and periodic reseeds outside IRQ.
#[cfg(feature = "legacy-jitter-qemu-boot")]
struct JitterState {
    collector: Option<crate::jitter_probe::BootCollector>,
    lifecycle: crate::entropy_lifecycle::Lifecycle,
}

#[cfg(feature = "legacy-jitter-qemu-boot")]
static JITTER: spin::Mutex<Option<JitterState>> = spin::Mutex::new(None);

fn cpu_has_rdrand() -> bool { __cpuid(1).ecx & (1 << 30) != 0 }

#[target_feature(enable = "rdrand")]
unsafe fn rdrand_word() -> Result<u64, Error> {
    for _ in 0..16 {
        let mut word = 0;
        if unsafe { _rdrand64_step(&mut word) } == 1 { return Ok(word); }
        core::hint::spin_loop();
    }
    Err(Error::Failed)
}

pub(crate) fn fill(dst: &mut [u8]) -> Result<(), Error> {
    if dst.is_empty() { return Ok(()); }
    let result = fill_inner(dst);
    // Callers must never treat a partially filled buffer as successful.
    if result.is_err() { dst.fill(0); }
    result
}

fn fill_inner(dst: &mut [u8]) -> Result<(), Error> {
    if cpu_has_rdrand() {
        for chunk in dst.chunks_mut(8) {
            let word = unsafe { rdrand_word()? };
            chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
        }
        return Ok(());
    }
    #[cfg(feature = "legacy-jitter-qemu-boot")]
    {
        // Also called from networking/IRQ paths. Never hold the lock with
        // local interrupts enabled; no DMA or allocation while generating.
        return x86_64::instructions::interrupts::without_interrupts(|| {
            let now = crate::arch::pit::uptime_ms();
            let mut slot = VIRTUAL.lock();
            let rng = slot.as_mut().ok_or(Error::Unavailable)?;
            // Refuse expired or failed state before producing any byte.
            let mut jitter = JITTER.lock();
            let state = jitter.as_mut().ok_or(Error::Unavailable)?;
            match state.lifecycle.access(now) {
                crate::entropy_lifecycle::Access::Granted => {}
                crate::entropy_lifecycle::Access::Expired => return Err(Error::Failed),
                crate::entropy_lifecycle::Access::Failed => return Err(Error::Unavailable),
            }
            for chunk in dst.chunks_mut(65_536) {
                rng.generate(chunk).map_err(|_| Error::Failed)?;
            }
            Ok(())
        });
    }
    #[cfg(all(feature = "legacy-qemu-entropy", not(feature = "legacy-jitter-qemu-boot")))]
    {
        // Also called from networking/IRQ paths. Never hold the lock with
        // local interrupts enabled; no DMA or allocation while generating.
        return x86_64::instructions::interrupts::without_interrupts(|| {
            let mut slot = VIRTUAL.lock();
            let rng = slot.as_mut().ok_or(Error::Unavailable)?;
            for chunk in dst.chunks_mut(65_536) {
                rng.generate(chunk).map_err(|_| Error::Failed)?;
            }
            Ok(())
        });
    }
    #[cfg(not(any(feature = "legacy-qemu-entropy", feature = "legacy-jitter-qemu-boot")))]
    Err(Error::Unavailable)
}

/// Disposable virtual fixture only. No fallback on startup or health failure.
/// A virtual-machine timing source does not establish physical entropy quality.
#[cfg(feature = "legacy-jitter-qemu-boot")]
pub(crate) fn init_jitter_qemu() {
    if !crate::qemu::bajo_hypervisor() || cpu_has_rdrand() { return; }
    let now = crate::arch::pit::uptime_ms();
    let candidate = if cfg!(feature = "legacy-jitter-qemu-fail") { None } else {
        crate::jitter_probe::BootCollector::new().ok().and_then(|mut source| {
            let mut drbg = crate::entropy_seed::from_source(|out| source.read(out))?;
            crate::println!("LEGACY_JITTER_QEMU_INITIALIZED");
            crate::entropy_seed::reseed_from_source(&mut drbg, |out| {
                if cfg!(feature = "legacy-jitter-qemu-fail-reseed") { Err(()) }
                else { source.read(out) }
            }).ok()?;
            Some((drbg, source))
        })
    };
    if let Some((drbg, source)) = candidate {
        let (window, max_age_ms) = if cfg!(feature = "legacy-jitter-qemu-lifecycle") {
            (4, 60_000)
        } else {
            (crate::entropy_lifecycle::DEFAULT_WINDOW, crate::entropy_lifecycle::DEFAULT_MAX_AGE_MS)
        };
        let lifecycle = crate::entropy_lifecycle::Lifecycle::new(now, window, max_age_ms);
        x86_64::instructions::interrupts::without_interrupts(|| {
            *VIRTUAL.lock() = Some(drbg);
            *JITTER.lock() = Some(JitterState { collector: Some(source), lifecycle });
        });
        crate::println!("LEGACY_JITTER_QEMU_SEEDED");
        #[cfg(feature = "legacy-jitter-qemu-lifecycle")]
        lifecycle_check();
    } else {
        crate::println!("LEGACY_JITTER_QEMU_REJECTED");
    }
}

/// Safe-context executor for the QEMU fixture. Must run outside IRQ with no
/// kernel locks held; the slow jitter measurement happens with no lock taken.
/// The scheduler calls it only in the idle path, so runnable tasks are never
/// blocked. State is refused as soon as its window or age expires.
#[cfg(feature = "legacy-jitter-qemu-boot")]
pub(crate) fn mantener() {
    use core::sync::atomic::{AtomicBool, Ordering};
    static BUSY: AtomicBool = AtomicBool::new(false);
    if crate::arch::percpu::cpu_index() != 0 || crate::arch::irq::en_irq_dura() { return; }
    let now = crate::arch::pit::uptime_ms();
    let due = {
        let jitter = JITTER.lock();
        jitter.as_ref().is_some_and(|s| s.lifecycle.reseed_due(now))
    };
    if !due || BUSY.swap(true, Ordering::Acquire) { return; }
    let collector = {
        let mut jitter = JITTER.lock();
        jitter.as_mut().and_then(|s| s.collector.take())
    };
    let Some(mut collector) = collector else {
        BUSY.store(false, Ordering::Release);
        return;
    };
    let mut seed = [0u8; crate::entropy_drbg::SEED_LEN];
    let read_ok = !cfg!(feature = "legacy-jitter-qemu-periodic-fail")
        && collector.health() && collector.read(&mut seed).is_ok();
    let installed = if read_ok {
        x86_64::instructions::interrupts::without_interrupts(|| {
            let installed = VIRTUAL.lock().as_mut().is_some_and(|drbg| drbg.reseed(&seed).is_ok());
            if !installed { *VIRTUAL.lock() = None; }
            let mut jitter = JITTER.lock();
            if let Some(state) = jitter.as_mut() {
                if installed { state.lifecycle.reseeded(now); } else { state.lifecycle.fail(); }
                state.collector = Some(collector);
            }
            installed
        })
    } else {
        x86_64::instructions::interrupts::without_interrupts(|| {
            *VIRTUAL.lock() = None;
            let mut jitter = JITTER.lock();
            if let Some(state) = jitter.as_mut() {
                state.lifecycle.fail();
                state.collector = Some(collector);
            }
        });
        false
    };
    for byte in &mut seed { unsafe { core::ptr::write_volatile(byte, 0); } }
    if installed {
        crate::println!("LEGACY_JITTER_QEMU_RESEEDED");
    } else {
        crate::println!("LEGACY_JITTER_QEMU_EXPIRED");
    }
    BUSY.store(false, Ordering::Release);
}

/// QEMU-only deterministic check of expiry and the safe-context reseed.
#[cfg(feature = "legacy-jitter-qemu-lifecycle")]
fn lifecycle_check() {
    let mut probe = [0u8; 8];
    for _ in 0..4 {
        if fill(&mut probe).is_err() {
            crate::println!("LEGACY_JITTER_LIFECYCLE_EARLY_FAIL");
            crate::qemu::exit(crate::qemu::ExitCode::Failed);
        }
    }
    if fill(&mut probe).is_ok() {
        crate::println!("LEGACY_JITTER_LIFECYCLE_SERVED_STALE");
        crate::qemu::exit(crate::qemu::ExitCode::Failed);
    }
    crate::println!("LEGACY_JITTER_LIFECYCLE_EXPIRED_BEFORE_RESEED");
    mantener();
    if fill(&mut probe).is_err() {
        if cfg!(feature = "legacy-jitter-qemu-periodic-fail") {
            crate::println!("LEGACY_JITTER_LIFECYCLE_REJECTED");
            crate::qemu::exit(crate::qemu::ExitCode::Success);
        }
        crate::println!("LEGACY_JITTER_LIFECYCLE_FAILED");
        crate::qemu::exit(crate::qemu::ExitCode::Failed);
    }
    if cfg!(feature = "legacy-jitter-qemu-periodic-fail") {
        crate::println!("LEGACY_JITTER_LIFECYCLE_UNEXPECTED_PASS");
        crate::qemu::exit(crate::qemu::ExitCode::Failed);
    }
    crate::println!("LEGACY_JITTER_LIFECYCLE_OK");
    crate::qemu::exit(crate::qemu::ExitCode::Success);
}

pub(crate) fn word() -> Result<u64, Error> {
    let mut bytes = [0; 8];
    fill(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn getrandom_backend(dst: &mut [u8]) -> Result<(), getrandom::Error> {
    fill(dst).map_err(|_| getrandom::Error::UNSUPPORTED)
}
getrandom::register_custom_getrandom!(getrandom_backend);

/// QEMU-only, one boot-time read of a trusted hypervisor RNG. No device
/// requests from IRQ/syscall paths. Upstream's synchronous queue has no
/// deadline; the experimental boot runner must enforce a host timeout.
#[cfg(feature = "legacy-qemu-entropy")]
pub(crate) fn init_virtual() {
    use crate::drivers::virtio_hal::HalImpl;
    use virtio_drivers::device::rng::VirtIORng;
    use virtio_drivers::transport::DeviceType;
    use virtio_drivers::transport::pci::bus::{Cam, Command, MmioCam, PciRoot};
    use virtio_drivers::transport::pci::{PciTransport, virtio_device_type};

    if cpu_has_rdrand() {
        crate::klogln!("entropy: CPUID RDRAND available");
        return;
    }
    if !crate::qemu::bajo_hypervisor() { return; }
    if VIRTUAL.lock().is_some() { return; }
    let Some((base, size)) = crate::drivers::pci::ecam_mmio() else {
        crate::klogln!("entropy: ECAM unavailable for virtual RNG");
        return;
    };
    crate::mm::ensure_mmio_mapped(base, size);
    let ptr = crate::mm::phys_to_virt(base).as_mut_ptr();
    let mut root = PciRoot::new(unsafe { MmioCam::new(ptr, Cam::Ecam) });
    let ecam = crate::drivers::pci::ecam();
    let mut devices = alloc::vec::Vec::new();
    for bus in ecam.bus_start..=ecam.bus_end { devices.extend(root.enumerate_bus(bus)); }
    for (df, info) in devices {
        if virtio_device_type(&info) != Some(DeviceType::EntropySource) { continue; }
        root.set_command(df, Command::MEMORY_SPACE | Command::BUS_MASTER);
        let Ok(transport) = PciTransport::new::<HalImpl, _>(&mut root, df) else { continue; };
        let Ok(mut rng) = VirtIORng::<HalImpl, _>::new(transport) else { continue; };
        rng.disable_interrupts();
        let mut seed = [0u8; crate::entropy_drbg::SEED_LEN];
        let mut offset = 0;
        while offset < seed.len() {
            match rng.request_entropy(&mut seed[offset..]) {
                Ok(n) if n > 0 && n <= seed.len() - offset => offset += n,
                _ => break,
            }
        }
        let candidate = if offset == seed.len() { crate::entropy_drbg::Drbg::new(&seed) } else { None };
        // Do not log seed bytes; wipe this temporary copy.
        for b in &mut seed { unsafe { core::ptr::write_volatile(b, 0); } }
        if let Some(drbg) = candidate {
            x86_64::instructions::interrupts::without_interrupts(|| {
                *VIRTUAL.lock() = Some(drbg);
            });
            crate::klogln!("entropy: trusted virtual RNG initialized (experimental)");
            return;
        }
    }
    crate::klogln!("entropy: no trusted virtual RNG; random requests fail closed");
}
