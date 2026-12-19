//! Development-only measurement of the actual ELF supplied by bootloader.
//! This trusts the bootloader ABI and its memory map, not an arbitrary
//! file on the ESP. It is not a signature, TPM measurement or Secure Boot.
use bootloader_api::{BootInfo, info::{MemoryRegionKind, Optional}};
use soso_update_core::{Hash256, txn::journal::Contenido};
use spin::Once;

static MEASURED: Once<(u64, Hash256)> = Once::new();

/// Called once at entry, before allocation, device DMA and task startup.
/// The original ELF must be entirely within one bootloader-reserved
/// region; reject unknown geometry rather than guessing an address.
pub(crate) fn capture(info: &BootInfo) {
    let size = info.kernel_len;
    let phys = info.kernel_addr;
    if size < 64 || size > soso_update_core::UPD_KERNEL_SLOT_SIZE as u64 || phys == 0 { return; }
    let Some(end) = phys.checked_add(size) else { return; };
    if !info.memory_regions.iter().any(|r| r.kind == MemoryRegionKind::Bootloader
        && r.start <= phys && r.end >= end) { return; }
    let Optional::Some(offset) = info.physical_memory_offset else { return; };
    let Some(start) = offset.checked_add(phys) else { return; };
    let Some(last) = start.checked_add(size-1) else { return; };
    if x86_64::VirtAddr::try_new(start).is_err() || x86_64::VirtAddr::try_new(last).is_err()
        || ((start >> 47) != (last >> 47)) || start == 0 { return; }
    // SAFETY: the bootloader supplies the original, initialized ELF
    // extent and maps physical memory. The checked reserved extent is
    // borrowed read-only before our allocator and DMA are initialized.
    // No reference or pointer to this memory escapes capture.
    let bytes = unsafe { core::slice::from_raw_parts(start as *const u8, size as usize) };
    if !bytes.starts_with(b"\x7fELF") || bytes[4] != 2 || bytes[5] != 1 { return; }
    let digest = soso_update_core::sha256(bytes);
    MEASURED.call_once(|| (size,digest));
}

pub(crate) fn measured() -> Option<Contenido> {
    let &(size,digest) = MEASURED.get()?;
    Some(Contenido { size, hash: soso_update_core::hex_of(digest) })
}
