//! Standalone Jitter RNG feasibility probe. Never supplies kernel entropy.
use core::alloc::Layout;
use core::ffi::{c_int, c_void};
#[cfg(feature = "legacy-jitter-probe")]
use crate::println;

unsafe extern "C" {
    fn jent_entropy_init() -> c_int;
    fn jent_entropy_collector_alloc(osr: u32, flags: u32) -> *mut c_void;
    fn jent_entropy_collector_free(collector: *mut c_void);
    fn jent_read_entropy(collector: *mut c_void, dst: *mut u8, len: usize) -> isize;
    fn jent_selftest(collector: *mut c_void) -> c_int;
}

// Dedicated symbols avoid replacing any allocator used by the rest of Soso.
// The prefix holds the exact size needed by Rust's deallocator; both the
// allocation and returned pointer are aligned for C's max_align_t on x86-64.
#[unsafe(no_mangle)]
unsafe extern "C" fn soso_jent_malloc(size: usize) -> *mut u8 {
    let Some(total) = size.checked_add(16) else { return core::ptr::null_mut(); };
    let Ok(layout) = Layout::from_size_align(total, 16) else { return core::ptr::null_mut(); };
    let base = unsafe { alloc::alloc::alloc(layout) };
    if base.is_null() { return base; }
    unsafe { base.cast::<usize>().write(total); base.add(16) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn soso_jent_free(ptr: *mut u8) {
    if ptr.is_null() { return; }
    let base = unsafe { ptr.sub(16) };
    let total = unsafe { base.cast::<usize>().read() };
    if let Ok(layout) = Layout::from_size_align(total, 16) {
        unsafe { alloc::alloc::dealloc(base, layout); }
    }
}

/// A collector is confined to the boot CPU and is never used in an IRQ.
#[cfg(feature = "legacy-jitter-qemu-boot")]
pub(crate) struct BootCollector(*mut c_void);

// The collector is only moved behind the kernel mutex and used by one CPU at
// a time. The raw pointer is an opaque C allocation, not aliased elsewhere.
#[cfg(feature = "legacy-jitter-qemu-boot")]
unsafe impl Send for BootCollector {}

#[cfg(feature = "legacy-jitter-qemu-boot")]
impl BootCollector {
    pub(crate) fn new() -> Result<Self, ()> {
        if unsafe { jent_entropy_init() } != 0 { return Err(()); }
        let collector = unsafe { jent_entropy_collector_alloc(0, 0) };
        if collector.is_null() { Err(()) } else { Ok(Self(collector)) }
    }
    /// Conditioning known-answer self test bound to this collector.
    pub(crate) fn health(&mut self) -> bool {
        unsafe { jent_selftest(self.0) == 0 }
    }
    /// A zero-length read reports a pending health failure without output.
    pub(crate) fn health_state(&mut self) -> bool {
        unsafe { jent_read_entropy(self.0, core::ptr::null_mut(), 0) == 0 }
    }
    pub(crate) fn read(&mut self, seed: &mut [u8]) -> Result<(), ()> {
        if !self.health_state() { return Err(()); }
        let count = unsafe { jent_read_entropy(self.0, seed.as_mut_ptr(), seed.len()) };
        if count == seed.len() as isize { Ok(()) } else { Err(()) }
    }
}

#[cfg(feature = "legacy-jitter-qemu-boot")]
impl Drop for BootCollector {
    fn drop(&mut self) { unsafe { jent_entropy_collector_free(self.0); } }
}

#[cfg(feature = "legacy-jitter-probe")]
pub(crate) fn run() -> ! {
    println!("LEGACY_JITTER_PROBE: diagnostic only; no disks mounted");
    let status = unsafe { jent_entropy_init() };
    println!("LEGACY_JITTER_STARTUP={status}");
    let mut ok = false;
    if status == 0 {
        let collector = unsafe { jent_entropy_collector_alloc(0, 0) };
        if !collector.is_null() {
            let mut bytes = [0u8; 48];
            let n = unsafe { jent_read_entropy(collector, bytes.as_mut_ptr(), bytes.len()) };
            for byte in &mut bytes { unsafe { core::ptr::write_volatile(byte, 0); } }
            unsafe { jent_entropy_collector_free(collector); }
            println!("LEGACY_JITTER_READ={n}");
            ok = n == 48;
        } else {
            println!("LEGACY_JITTER_COLLECTOR=FAILED");
        }
    }
    println!("LEGACY_JITTER_PROBE_{}", if ok { "PASS" } else { "FAIL" });
    println!("No disk writes. Power off to finish.");
    if crate::qemu::bajo_hypervisor() {
        crate::qemu::exit(if ok { crate::qemu::ExitCode::Success } else { crate::qemu::ExitCode::Failed });
    }
    loop { x86_64::instructions::hlt(); }
}
