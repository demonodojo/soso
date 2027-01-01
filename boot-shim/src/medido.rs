//! Measured boot (feature `measured-boot`, off in every release).
//!
//! The firmware measures the EFI programs it loads, this shim and the
//! bootloader, but the bootloader reads `kernel-x86_64` as a plain file that
//! nobody measures. Here the shim reads the kernel and its configuration once,
//! extends the TPM with them and hands the bootloader those same bytes through
//! a file system in memory. The ESP is not read again, so what was measured is
//! what runs, even if the disk answers differently the second time.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr;

use soso_update_core::boot_measure;
use uefi::boot;
use uefi::prelude::*;
use uefi::proto::device_path::build::{self, DevicePathBuilder};
use uefi::proto::device_path::DevicePath;
use uefi::proto::media::file::{File, FileAttribute, FileInfo, FileMode};
use uefi::proto::tcg::v2::{HashLogExtendEventFlags, PcrEventInputs, Tcg};
use uefi::proto::tcg::{EventType, HashAlgorithm, PcrIndex};
use uefi::{cstr16, guid, CStr16, Guid};
use uefi_raw::protocol::device_path::DevicePathProtocol;
use uefi_raw::protocol::file_system as raw;

/// Identifies our volume; it is not a disk.
const VOLUME: Guid = guid!("6b0f3c52-8f0e-4f5b-9a53-50534f534f31");
const KERNEL: &CStr16 = cstr16!("kernel-x86_64");
const CONFIG: &CStr16 = cstr16!("boot.json");
const MAX_FILE: usize = 256 * 1024 * 1024;

/// Measure, publish the volume and return the bootloader's path inside it.
/// An error must stop the boot: a kernel started without being measured could
/// extend the register itself with the value of a trusted one.
pub(crate) fn loader_path(buf: &mut Vec<u8>) -> Result<&DevicePath, Status> {
    match publish(buf) {
        Ok(path) => Ok(path),
        Err(e) => {
            uefi::println!("V12_SHIM_MEASURE_REJECTED: {e}");
            Err(Status::SECURITY_VIOLATION)
        }
    }
}

fn publish(buf: &mut Vec<u8>) -> Result<&DevicePath, String> {
    let kernel = read(KERNEL)?.ok_or("no kernel-x86_64")?;
    let config = read(CONFIG)?;
    measure(&kernel, config.as_deref())?;
    let mut files = Vec::new();
    files.push(("kernel-x86_64", kernel));
    if let Some(config) = config {
        files.push(("boot.json", config));
    }
    install(files).map_err(|e| format!("memory volume: {e:?}"))?;
    volume_path(buf)?
        .push(&build::media::FilePath { path_name: crate::REAL_LOADER_ABS })
        .and_then(|b| b.finalize())
        .map_err(|e| format!("loader path: {e:?}"))
}

/// `None` only if the file does not exist. Anything else unread is an error:
/// the bootloader would quietly go on without it.
fn read(name: &CStr16) -> Result<Option<Vec<u8>>, String> {
    let fail = |what: &str, e: uefi::Error| format!("{name}: {what}: {:?}", e.status());
    let mut fs = boot::get_image_file_system(boot::image_handle())
        .map_err(|e| fail("ESP", e))?;
    let mut root = fs.open_volume().map_err(|e| fail("volume", e))?;
    let handle = match root.open(name, FileMode::Read, FileAttribute::empty()) {
        Ok(h) => h,
        Err(e) if e.status() == Status::NOT_FOUND => return Ok(None),
        Err(e) => return Err(fail("open", e)),
    };
    let mut file = handle.into_regular_file().ok_or_else(|| format!("{name}: not a file"))?;
    let size = file.get_boxed_info::<FileInfo>().map_err(|e| fail("size", e))?.file_size();
    // The bootloader cannot take an empty file.
    let size = usize::try_from(size).ok().filter(|n| (1..=MAX_FILE).contains(n))
        .ok_or_else(|| format!("{name}: size {size}"))?;
    let mut data = Vec::new();
    data.try_reserve_exact(size).map_err(|_| format!("{name}: no memory"))?;
    data.resize(size, 0);
    let mut at = 0;
    while at < size {
        let end = size.min(at + 1024 * 1024);
        let n = file.read(&mut data[at..end]).map_err(|e| fail("read", e))?;
        if n == 0 {
            return Err(format!("{name}: {at} of {size} bytes"));
        }
        at += n;
    }
    Ok(Some(data))
}

/// Without a usable TPM there is nothing to protect: the firmware has not
/// measured this shim either, so no sealed secret can open.
fn measure(kernel: &[u8], config: Option<&[u8]>) -> Result<(), String> {
    let Ok(handle) = boot::get_handle_for_protocol::<Tcg>() else {
        uefi::println!("V12_SHIM_UNMEASURED: no TPM protocol");
        return Ok(());
    };
    let mut tcg = boot::open_protocol_exclusive::<Tcg>(handle)
        .map_err(|e| format!("TPM protocol: {:?}", e.status()))?;
    let capability = tcg.get_capability().map_err(|e| format!("TPM: {:?}", e.status()))?;
    if !capability.tpm_present() {
        uefi::println!("V12_SHIM_UNMEASURED: no TPM");
        return Ok(());
    }
    let banks = tcg.get_active_pcr_banks().map_err(|e| format!("PCR banks: {:?}", e.status()))?;
    if !banks.contains(HashAlgorithm::SHA256) {
        uefi::println!("V12_SHIM_UNMEASURED: no SHA-256 bank");
        return Ok(());
    }
    let descriptor = boot_measure::describe(kernel, config);
    let event = PcrEventInputs::new_in_box(PcrIndex(boot_measure::PCR), EventType::IPL, &descriptor)
        .map_err(|e| format!("event: {:?}", e.status()))?;
    match tcg.hash_log_extend_event(HashLogExtendEventFlags::empty(), &descriptor, &event) {
        Ok(()) => {}
        // Extended, but the firmware's own log had no room to note it.
        Err(e) if e.status() == Status::VOLUME_FULL => {}
        Err(e) => return Err(format!("extend: {:?}", e.status())),
    }
    uefi::println!("V12_SHIM_MEASURED");
    Ok(())
}

fn volume_path(buf: &mut Vec<u8>) -> Result<DevicePathBuilder<'_>, String> {
    DevicePathBuilder::with_vec(buf)
        .push(&build::hardware::Vendor { vendor_guid: VOLUME, vendor_defined_data: &[] })
        .map_err(|e| format!("volume path: {e:?}"))
}

/// First field: the protocol whose address the firmware hands back to us.
#[repr(C)]
struct Volume {
    protocol: raw::SimpleFileSystemProtocol,
    files: Vec<(&'static str, Vec<u8>)>,
}
#[repr(C)]
struct Open {
    protocol: raw::FileProtocolV1,
    volume: *const Volume,
    /// `None` is the root directory.
    file: Option<usize>,
    at: usize,
}
impl Open {
    fn create(volume: *const Volume, file: Option<usize>) -> *mut raw::FileProtocolV1 {
        Box::into_raw(Box::new(Open {
            protocol: raw::FileProtocolV1 {
                revision: raw::FileProtocolRevision::REVISION_1,
                open, close, delete, read: read_file, write, get_position, set_position,
                get_info, set_info, flush,
            },
            volume, file, at: 0,
        })).cast()
    }
    /// Name and contents; the root has neither.
    fn contents(&self) -> Option<(&'static str, &'static [u8])> {
        // SAFETY: volumes are leaked and never change after being published.
        let volume: &'static Volume = unsafe { &*self.volume };
        self.file.map(|i| (volume.files[i].0, &volume.files[i].1[..]))
    }
}

/// Leaves everything allocated: it must outlive the bootloader's use of it.
fn install(files: Vec<(&'static str, Vec<u8>)>) -> uefi::Result {
    let mut buf = Vec::new();
    let path: &'static [u8] = match volume_path(&mut buf).map(|b| b.finalize()) {
        Ok(Ok(path)) => Box::leak(path.as_bytes().to_vec().into_boxed_slice()),
        _ => return Err(Status::OUT_OF_RESOURCES.into()),
    };
    let volume = Box::into_raw(Box::new(Volume {
        protocol: raw::SimpleFileSystemProtocol { revision: 0x0001_0000, open_volume },
        files,
    }));
    // SAFETY: both interfaces are leaked, and their layouts are the ones
    // the specification gives to each GUID.
    unsafe {
        let handle = boot::install_protocol_interface(
            None, &DevicePathProtocol::GUID, path.as_ptr().cast::<c_void>())?;
        boot::install_protocol_interface(Some(handle),
            &raw::SimpleFileSystemProtocol::GUID, volume.cast::<c_void>().cast_const())?;
    }
    Ok(())
}

// SAFETY of the functions below: the firmware's callers pass the pointers we
// gave them and buffers of the size they declare, as the specification asks.
unsafe extern "efiapi" fn open_volume(
    this: *mut raw::SimpleFileSystemProtocol, root: *mut *mut raw::FileProtocolV1,
) -> Status {
    if root.is_null() {
        return Status::INVALID_PARAMETER;
    }
    unsafe { *root = Open::create(this.cast::<Volume>().cast_const(), None) };
    Status::SUCCESS
}

unsafe extern "efiapi" fn open(
    this: *mut raw::FileProtocolV1, new: *mut *mut raw::FileProtocolV1, name: *const u16,
    mode: raw::FileMode, _: raw::FileAttribute,
) -> Status {
    if new.is_null() || name.is_null() {
        return Status::INVALID_PARAMETER;
    }
    if mode != raw::FileMode::READ {
        return Status::WRITE_PROTECTED;
    }
    let volume = unsafe { (*this.cast::<Open>()).volume };
    for (i, (known, _)) in unsafe { &(*volume).files }.iter().enumerate() {
        if unsafe { same_name(name, known) } {
            uefi::println!("V12_SHIM_SERVED {known}");
            unsafe { *new = Open::create(volume, Some(i)) };
            return Status::SUCCESS;
        }
    }
    Status::NOT_FOUND
}

/// FAT names ignore case, and the path may come from the root.
unsafe fn same_name(mut name: *const u16, known: &str) -> bool {
    unsafe {
        if *name == u16::from(b'\\') {
            name = name.add(1);
        }
        for c in known.bytes() {
            let Ok(got) = u8::try_from(*name) else { return false };
            if !got.eq_ignore_ascii_case(&c) {
                return false;
            }
            name = name.add(1);
        }
        *name == 0
    }
}

unsafe extern "efiapi" fn close(this: *mut raw::FileProtocolV1) -> Status {
    drop(unsafe { Box::from_raw(this.cast::<Open>()) });
    Status::SUCCESS
}

unsafe extern "efiapi" fn delete(this: *mut raw::FileProtocolV1) -> Status {
    unsafe { close(this) };
    Status::WARN_DELETE_FAILURE
}

unsafe extern "efiapi" fn read_file(
    this: *mut raw::FileProtocolV1, size: *mut usize, buffer: *mut c_void,
) -> Status {
    let open = unsafe { &mut *this.cast::<Open>() };
    // The root lists nothing.
    let rest = open.contents().and_then(|(_, data)| data.get(open.at..)).unwrap_or(&[]);
    let n = rest.len().min(unsafe { *size });
    if n > 0 {
        unsafe { ptr::copy_nonoverlapping(rest.as_ptr(), buffer.cast::<u8>(), n) };
    }
    open.at += n;
    unsafe { *size = n };
    Status::SUCCESS
}

unsafe extern "efiapi" fn write(
    _: *mut raw::FileProtocolV1, _: *mut usize, _: *const c_void,
) -> Status {
    Status::WRITE_PROTECTED
}

unsafe extern "efiapi" fn get_position(
    this: *const raw::FileProtocolV1, position: *mut u64,
) -> Status {
    let open = unsafe { &*this.cast::<Open>() };
    // This is also how callers tell a directory from a file.
    if open.file.is_none() {
        return Status::UNSUPPORTED;
    }
    unsafe { *position = open.at as u64 };
    Status::SUCCESS
}

unsafe extern "efiapi" fn set_position(this: *mut raw::FileProtocolV1, position: u64) -> Status {
    let open = unsafe { &mut *this.cast::<Open>() };
    match open.contents() {
        None if position != 0 => return Status::UNSUPPORTED,
        None => open.at = 0,
        // All ones means the end of the file.
        Some((_, data)) if position == u64::MAX => open.at = data.len(),
        Some(_) => open.at = position as usize,
    }
    Status::SUCCESS
}

unsafe extern "efiapi" fn get_info(
    this: *mut raw::FileProtocolV1, kind: *const Guid, size: *mut usize, buffer: *mut c_void,
) -> Status {
    if unsafe { kind.read_unaligned() } != raw::FileInfo::ID {
        return Status::UNSUPPORTED;
    }
    let (name, data) = unsafe { &*this.cast::<Open>() }.contents().unwrap_or(("", &[]));
    let names = core::mem::offset_of!(raw::FileInfo, file_name);
    let needed = names + 2 * (name.len() + 1);
    let given = unsafe { size.replace(needed) };
    if given < needed {
        return Status::BUFFER_TOO_SMALL;
    }
    let mut attribute = raw::FileAttribute::READ_ONLY;
    if name.is_empty() {
        attribute |= raw::FileAttribute::DIRECTORY;
    }
    let info = buffer.cast::<raw::FileInfo>();
    unsafe {
        ptr::write_bytes(buffer.cast::<u8>(), 0, needed);
        (&raw mut (*info).size).write_unaligned(needed as u64);
        (&raw mut (*info).file_size).write_unaligned(data.len() as u64);
        (&raw mut (*info).physical_size).write_unaligned(data.len() as u64);
        (&raw mut (*info).attribute).write_unaligned(attribute);
        for (i, c) in name.bytes().enumerate() {
            buffer.cast::<u8>().add(names + 2 * i).cast::<u16>().write_unaligned(u16::from(c));
        }
    }
    Status::SUCCESS
}

unsafe extern "efiapi" fn set_info(
    _: *mut raw::FileProtocolV1, _: *const Guid, _: usize, _: *const c_void,
) -> Status {
    Status::WRITE_PROTECTED
}

unsafe extern "efiapi" fn flush(_: *mut raw::FileProtocolV1) -> Status {
    Status::SUCCESS
}
