//! Experimental secondary SosoFS12 volume: native read-only descriptors.
//! No production root registration, raw inode exposure or namespace crossing.
//! Writes exist only in the explicitly enabled disposable-image test build.
use alloc::sync::Arc;
use sosofs::permissions::{AuthorizationError, DescriptorOwner, FileAccess, NamespaceRoot};
pub(crate) type Scope = Option<NamespaceRoot>;
use super::Credentials;
use soso_abi as abi;

#[cfg(feature = "drv-virtio-blk")]
use block_dev::{Block, BlockDevice, BlockError};

#[cfg(feature = "drv-virtio-blk")]
enum SecondaryDisk {
    Secondary(crate::fs::VirtioDev1),
    Root(crate::fs::RootDev),
    #[cfg(feature = "v12-installed-root")]
    Installed(crate::drivers::live_disk::InstalledV12RootDev),
    #[cfg(feature = "v12-installed-root")]
    Live(crate::drivers::live_disk::LiveV12RootDev),
}
#[cfg(feature = "drv-virtio-blk")]
impl BlockDevice for SecondaryDisk {
    fn block_count(&self) -> u64 { match self {
        Self::Secondary(d) => d.block_count(), Self::Root(d) => d.block_count(),
        #[cfg(feature = "v12-installed-root")]
        Self::Installed(d) => d.block_count(),
        #[cfg(feature = "v12-installed-root")]
        Self::Live(d) => d.block_count(),
    } }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        match self {
            Self::Secondary(d) => d.read_block(b, out), Self::Root(d) => d.read_block(b, out),
            #[cfg(feature = "v12-installed-root")]
            Self::Installed(d) => d.read_block(b, out),
            #[cfg(feature = "v12-installed-root")]
            Self::Live(d) => d.read_block(b, out),
        }
    }
    fn max_blocks_per_request(&self) -> usize {
        match self {
            Self::Secondary(d) => d.max_blocks_per_request(), Self::Root(d) => d.max_blocks_per_request(),
            #[cfg(feature = "v12-installed-root")]
            Self::Installed(d) => d.max_blocks_per_request(),
            #[cfg(feature = "v12-installed-root")]
            Self::Live(d) => d.max_blocks_per_request(),
        }
    }
    fn read_blocks(&mut self, start: u64, out: &mut [u8]) -> Result<(), BlockError> {
        match self {
            Self::Secondary(d) => d.read_blocks(start, out), Self::Root(d) => d.read_blocks(start, out),
            #[cfg(feature = "v12-installed-root")]
            Self::Installed(d) => d.read_blocks(start, out),
            #[cfg(feature = "v12-installed-root")]
            Self::Live(d) => d.read_blocks(start, out),
        }
    }
    fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> {
        if !writes_allowed() || failed() { return Err(BlockError::Io); }
        #[cfg(feature = "v12-test-crash")]
        crash_barrier("write", b);
        let result = match self {
            Self::Secondary(disk) if !root_test() => disk.write_block(b, data),
            #[cfg(feature = "drv-nvme")]
            Self::Root(disk @ crate::fs::RootDev::Nvme) if primary_writable() => disk.write_block(b, data),
            Self::Root(disk @ crate::fs::RootDev::Virtio(_)) if primary_writable() => disk.write_block(b, data),
            #[cfg(feature = "v12-installed-root")]
            Self::Installed(disk) if root_candidate() => disk.write_block(b, data),
            #[cfg(feature = "v12-installed-root")]
            Self::Live(disk) if root_candidate() => disk.write_block(b, data),
            _ => return Err(BlockError::Io),
        };
        if result.is_err() { poison(); }
        result
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        if !writes_allowed() || failed() { return Err(BlockError::Io); }
        #[cfg(feature = "v12-test-crash")]
        crash_barrier("flush", 0);
        let result = match self {
            Self::Secondary(disk) if !root_test() => disk.flush(),
            #[cfg(feature = "drv-nvme")]
            Self::Root(disk @ crate::fs::RootDev::Nvme) if primary_writable() => disk.flush(),
            Self::Root(disk @ crate::fs::RootDev::Virtio(_)) if primary_writable() => disk.flush(),
            #[cfg(feature = "v12-installed-root")]
            Self::Installed(disk) if root_candidate() => disk.flush(),
            #[cfg(feature = "v12-installed-root")]
            Self::Live(disk) if root_candidate() => disk.flush(),
            _ => return Err(BlockError::Io),
        };
        if result.is_err() { poison(); }
        result
    }
}

#[cfg(feature = "drv-virtio-blk")]
type Volume = sosofs::migration::RestrictedV12<sosofs::CachedBlockDevice<SecondaryDisk>>;
#[cfg(feature = "drv-virtio-blk")]
static VOLUME: spin::Once<spin::Mutex<Volume>> = spin::Once::new();

// A failed write/flush may have published a generation despite an error.
// Freeze the entire experimental volume until offline recovery/remount.
static FAILED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
fn failed() -> bool { FAILED.load(core::sync::atomic::Ordering::Acquire) }
fn poison() { FAILED.store(true, core::sync::atomic::Ordering::Release); }

// Only the explicitly built disposable QEMU crash fixture can arm this.
#[cfg(feature = "v12-test-crash")]
static CUT_AT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);
#[cfg(feature = "v12-test-crash")]
static CUT_OP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "v12-test-crash")]
fn crash_barrier(kind: &str, block: u64) {
    use core::sync::atomic::Ordering;
    if !root_test() { return; }
    let index = CUT_OP.fetch_add(1, Ordering::SeqCst);
    crate::println!("V12_CUT_OP {index} {kind} {block}");
    if index == CUT_AT.load(Ordering::Acquire) {
        // Stop BEFORE the selected request. The host kills the entire VM
        // after observing this marker. No shutdown or guest flush follows.
        x86_64::instructions::interrupts::disable();
        crate::println!("V12_CUT_STOP {index}");
        loop { x86_64::instructions::hlt(); }
    }
}

pub(crate) const PREFIX: &str = "/@v12";
static ROOT_TEST: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub(crate) fn root_test() -> bool { ROOT_TEST.load(core::sync::atomic::Ordering::Acquire) }
static INSTALLED_ROOT: core::sync::atomic::AtomicBool=core::sync::atomic::AtomicBool::new(false);
/// Actual mount provenance, not inferred from feature flags or ESP presence.
pub(crate) fn installed_root() -> bool {
    INSTALLED_ROOT.load(core::sync::atomic::Ordering::Acquire)
}
static LIVE_ROOT: core::sync::atomic::AtomicBool=core::sync::atomic::AtomicBool::new(false);
/// The mounted v12 root is the one of a live medium. Installing is its job:
/// it may reach the other disks, and there is no update to admit.
pub(crate) fn live_root() -> bool {
    LIVE_ROOT.load(core::sync::atomic::Ordering::Acquire)
}
#[cfg(feature="v12-encrypted-root")]
mod encrypted;
static ENCRYPTED_ROOT: core::sync::atomic::AtomicBool=core::sync::atomic::AtomicBool::new(false);
/// The root is the encrypted one and `VOLUME` stays empty. What does not ask
/// for it by name finds no writable root: see `writes_allowed`.
pub(crate) fn encrypted_root() -> bool {
    ENCRYPTED_ROOT.load(core::sync::atomic::Ordering::Acquire)
}
/// Called once the mount is open and the boot secrets are out of reach.
#[cfg(feature="v12-encrypted-root")]
pub(crate) fn admit_encrypted_root() {
    use core::sync::atomic::Ordering::Release;
    ENCRYPTED_ROOT.store(true,Release);
    RESERVED.store(true,Release);
    ROOT_TEST.store(true,Release);
}
/// Total and free blocks of the mounted v12 root.
pub(crate) fn root_space() -> Option<(u64, u64)> {
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::space(); }
    #[cfg(feature = "drv-virtio-blk")]
    { VOLUME.get().map(|volume| volume.lock().space()) }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { None }
}
pub(crate) fn root_write_test() -> bool { cfg!(feature = "v12-test-root-write") && root_test() }
/// Image layers, volumes, quotas and container logs on the v12 root: the
/// disposable overlay fixture, or an installed root of a kernel built with
/// `v12-containers`. Everything else keeps refusing them.
pub(crate) fn containers_enabled() -> bool {
    (cfg!(feature="v12-test-overlay") && root_write_test() && !root_candidate())
        || (cfg!(feature="v12-containers") && root_candidate())
}
/// The root of a whole system, not a fixture: its kernel reads its own files
/// there and starts sessions on it. The encrypted one always is.
pub(crate) fn root_candidate() -> bool { cfg!(feature = "v12-root") && root_test() || encrypted_root() }
fn primary_writable() -> bool { root_write_test() || root_candidate() }
static OTA_QUARANTINED: core::sync::atomic::AtomicBool=core::sync::atomic::AtomicBool::new(false);

static OTA_QUARANTINE_SITE: spin::Once<&'static core::panic::Location<'static>>=spin::Once::new();

/// Recovery rejection is sticky for this boot. Diagnostic reads remain
/// possible, but no ordinary root mutation may run after failed admission.
/// The first caller is kept (no logging here: some callers run very early
/// or under locks) so a refusal can later say which check fenced the root.
#[track_caller]
pub(crate) fn quarantine_ota_root() {
    let site=core::panic::Location::caller();
    OTA_QUARANTINE_SITE.call_once(||site);
    OTA_QUARANTINED.store(true,core::sync::atomic::Ordering::Release);
}

pub(crate) fn ota_quarantine_site() -> Option<&'static core::panic::Location<'static>> {
    OTA_QUARANTINE_SITE.get().copied()
}
pub(crate) fn ota_quarantined() -> bool {
    OTA_QUARANTINED.load(core::sync::atomic::Ordering::Acquire)
}

fn writes_allowed() -> bool {
    if ota_quarantined() || encrypted_root() { return false; }
    if root_test() { primary_writable() } else { cfg!(feature = "v12-test-write") }
}
pub(crate) fn path(path: &str) -> Option<&str> {
    if root_test() { return path.starts_with('/').then_some(path); }
    if path == PREFIX { Some("/") } else { path.strip_prefix(PREFIX).filter(|tail| tail.starts_with('/')) }
}
static RESERVED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub(crate) fn reserved(name: &str) -> bool {
    RESERVED.load(core::sync::atomic::Ordering::Acquire) && path(name).is_some()
}
pub(crate) fn mounted() -> bool {
    if encrypted_root() { return true; }
    #[cfg(feature = "drv-virtio-blk")]
    { VOLUME.get().is_some() }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { false }
}

/// An explicitly attached secondary virtio disk, never the running root.
/// Recognize incomplete/unknown formats too, so no models mount may write
/// into a migration candidate. BLK1 is not exported by the raw disk ABI.
#[cfg(feature = "drv-virtio-blk")]
pub(crate) fn mount_secondary() -> bool {
    use sosofs::layout::FormatMarker;
    if crate::drivers::virtio_blk::BLK1.get().is_none() { return false; }
    let mut disk = SecondaryDisk::Secondary(crate::fs::VirtioDev1);
    let probe = sosofs::migration::probe(&mut disk);
    if sosofs::migration::permits_other_filesystem(&probe) { return false; }
    // A failed read or any SosoFS marker is not a license to try a writable
    // models mount. Reserve the anchor even when the candidate cannot mount.
    RESERVED.store(true, core::sync::atomic::Ordering::Release);
    let Ok(markers) = probe else {
        crate::println!("V12_SECONDARY_PROBE_FAILED");
        return true;
    };
    if markers == [FormatMarker::Permissions12; 2] {
        match sosofs::migration::RestrictedV12::open_full(sosofs::CachedBlockDevice::with_capacity(disk, 64)) {
            Ok(fs) => {
                VOLUME.call_once(|| spin::Mutex::new(fs));
                if cfg!(feature = "v12-test-write") {
                    crate::println!("V12_SECONDARY_TEST_WRITE");
                } else {
                    crate::println!("V12_SECONDARY_READ_ONLY");
                }
            }
            Err(_) => crate::println!("V12_SECONDARY_REJECTED"),
        }
    }
    true
}

/// Compile-time test-only mount of a standalone primary virtio image.
/// No raw Sosofs handle is ever registered in crate::fs::FS. Writable only
/// in the separate disposable-root test build.
#[cfg(any(feature = "v12-test-root", feature = "v12-root"))]
pub(crate) fn mount_root_test(root: crate::fs::RootDev) -> bool {
    if cfg!(feature = "v12-test-write")
        || (cfg!(feature = "v12-root") && cfg!(feature = "v12-test-root"))
        || (cfg!(feature = "v12-test-gpt-root") && cfg!(feature = "v12-test-root-write"))
        || VOLUME.get().is_some() { return false; }
    use sosofs::layout::FormatMarker;
    let backend = match &root {
        crate::fs::RootDev::Virtio(_) if !cfg!(feature = "v12-test-gpt-root") => "virtio",
        crate::fs::RootDev::Nvme if !cfg!(feature = "v12-test-gpt-root") => "nvme",
        crate::fs::RootDev::Virtio(_) | crate::fs::RootDev::Nvme => return false,
        #[cfg(feature = "drv-live-disk")]
        crate::fs::RootDev::Live(part) => {
            if !cfg!(feature = "v12-test-gpt-root")
                || crate::drivers::live_disk::validate_v12_geometry(part) != Ok(true) {
                return false;
            }
            "gpt"
        },
    };
    // Only the explicit synthetic GPT fixture can register a Live root.
    // SecondaryDisk still has no Live write or flush arm.
    let mut disk = SecondaryDisk::Root(root);
    if sosofs::migration::probe(&mut disk) != Ok([FormatMarker::Permissions12; 2]) { return false; }
    let Ok(mut fs) = sosofs::migration::RestrictedV12::open_full(sosofs::CachedBlockDevice::with_capacity(disk, 64)) else { return false; };
    #[cfg(feature = "v12-test-crash")]
    {
        let identity = sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] };
        let Ok(raw) = fs.authorized(identity, 0o077).read_prefix("/.v12-cut", 21) else { return false; };
        let Ok(raw) = core::str::from_utf8(&raw) else { return false; };
        if raw.len() != 20 || !raw.bytes().all(|b| b.is_ascii_digit()) { return false; }
        let Ok(index) = raw.parse::<u64>() else { return false; };
        CUT_AT.store(index, core::sync::atomic::Ordering::Release);
    }
    VOLUME.call_once(|| spin::Mutex::new(fs));
    ROOT_TEST.store(true, core::sync::atomic::Ordering::Release);
    RESERVED.store(true, core::sync::atomic::Ordering::Release);
    if root_candidate() { crate::println!("V12_ROOT_CANDIDATE_WRITE backend={backend}"); }
    else if root_write_test() { crate::println!("V12_ROOT_TEST_WRITE backend={backend}"); }
    else { crate::println!("V12_ROOT_TEST_READ_ONLY backend={backend}"); }
    true
}

/// The root of an installed system or of a live medium; no legacy FS handle
/// is created. The partition capability was validated against both GPT copies and
/// the identity in the ESP, and cannot escape its pinned extent.
#[cfg(feature = "v12-installed-root")]
pub(crate) fn mount_gpt_root(root: &crate::drivers::live_disk::LiveRootDev) -> bool {
    if cfg!(feature = "v12-test-root") || cfg!(feature = "v12-test-write")
        || VOLUME.get().is_some() { return false; }
    use sosofs::layout::FormatMarker;
    let live = crate::drivers::live_disk::live_medium();
    let part = if live { crate::drivers::live_disk::live_v12_root(root).map(SecondaryDisk::Live) }
        else { crate::drivers::live_disk::installed_v12_root(root).map(SecondaryDisk::Installed) };
    let mut disk = match part {
        Ok(disk) => disk,
        Err(e) => { crate::println!("V12_INSTALLED_ADMISSION_REJECTED: {e}"); return false; }
    };
    if sosofs::migration::probe(&mut disk) != Ok([FormatMarker::Permissions12; 2]) {
        return false;
    }
    // A stick answers in milliseconds where an NVMe does in microseconds.
    let cache = if live { 1024 } else { 64 };
    let Ok(fs) = sosofs::migration::RestrictedV12::open_full(sosofs::CachedBlockDevice::with_capacity(disk, cache)) else { return false; };
    VOLUME.call_once(|| spin::Mutex::new(fs));
    ROOT_TEST.store(true, core::sync::atomic::Ordering::Release);
    RESERVED.store(true, core::sync::atomic::Ordering::Release);
    if live {
        LIVE_ROOT.store(true, core::sync::atomic::Ordering::Release);
        crate::println!("V12_LIVE_ROOT_MOUNTED");
    } else {
        INSTALLED_ROOT.store(true,core::sync::atomic::Ordering::Release);
        crate::println!("V12_ROOT_CANDIDATE_WRITE backend=gpt-nvme");
    }
    true
}

/// `None`: no writable installed v12 root is mounted.
#[cfg(feature = "v12-installed-root")]
pub(crate) fn conversion_pending() -> Option<bool> {
    if !installed_root() || failed() { return None; }
    Some(VOLUME.get()?.lock().conversion_pending())
}

#[cfg(feature = "v12-installed-root")]
pub(crate) fn confirm_conversion() -> Result<bool, sosofs::FsError> {
    if !installed_root() || failed() || ota_quarantined() { return Err(sosofs::FsError::Io); }
    VOLUME.get().ok_or(sosofs::FsError::Io)?.lock().confirm_conversion()
}

#[cfg(feature = "v12-installed-root")]
pub(crate) fn write_conversion_result(text: &str) -> Result<(), sosofs::FsError> {
    if !installed_root() || failed() || ota_quarantined() { return Err(sosofs::FsError::Io); }
    let mut volume = VOLUME.get().ok_or(sosofs::FsError::Io)?.lock();
    let id = sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] };
    volume.authorized(id, 0o077)
        .replace_or_create_regular(soso_abi::CONVERSION_RESULT_PATH, text.as_bytes(), crate::time::wall_secs(), 0o600)
        .map_err(|_| sosofs::FsError::Io)
}

#[cfg(feature="lxdde")]
static FIRMWARE_ADMITTED: core::sync::atomic::AtomicBool=core::sync::atomic::AtomicBool::new(false);

#[cfg(feature="lxdde")]
pub(crate) fn admit_firmware_at_boot(coherent:bool) {
    FIRMWARE_ADMITTED.store(coherent && root_candidate(),core::sync::atomic::Ordering::Release);
}

#[cfg(feature="lxdde")]
pub(crate) fn read_service_firmware(path:&str)->Result<alloc::vec::Vec<u8>,i64> {
    #[cfg(feature="drv-virtio-blk")]
    {
        if !root_candidate() || failed()
            || !FIRMWARE_ADMITTED.load(core::sync::atomic::Ordering::Acquire) {
            return Err(-abi::EACCES);
        }
        #[cfg(feature="v12-encrypted-root")]
        if encrypted_root() { return encrypted::read_service_firmware(path); }
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.try_lock().ok_or(-abi::EAGAIN)?;
        fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077)
            .read_service_firmware(path).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=path;Err(-abi::ENOSYS)}
}

/// Only the fixed kernel log channels use this entry point. The scheduler
/// may run it with another task current: never consult that task or PROCS.
pub(crate) fn append_service_log(name:&str,data:&[u8])->Result<(u64,bool),i64> {
    #[cfg(feature="drv-virtio-blk")]
    {
        #[cfg(feature="v12-encrypted-root")]
        if encrypted_root() { return encrypted::append_service_log(name,data); }
        if !root_candidate() || !writes_allowed() || failed() {return Err(-abi::EROFS);}
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.try_lock().ok_or(-abi::EAGAIN)?;
        fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077)
            .append_private_log(name,data,crate::time::wall_secs()).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=(name,data);Err(-abi::ENOSYS)}
}

/// Bounded boot-time service configuration. No raw inode handles and no
/// read through the legacy router. Only trusted PID 0 may call this.
#[cfg(feature="drv-virtio-blk")]
pub(crate) fn boot_read_prefix(path:&str,max:usize)->Result<alloc::vec::Vec<u8>,i64> {
    if !root_candidate() || super::current_pid()!=0 || failed() {
        return Err(-abi::EACCES);
    }
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::boot_read_prefix(path,max); }
    let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
    fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077)
        .read_prefix(path,max).map_err(errno)
}

/// Trusted boot recovery reads. No raw inode handles and no DAC bypass.
/// Only callable before task startup, on the mounted native root.
#[cfg(feature="drv-live-disk")]
pub(crate) fn boot_read(path:&str)->Result<Option<alloc::vec::Vec<u8>>,i64> {
    #[cfg(feature="drv-virtio-blk")]
    {
        if !root_test() || super::current_pid()!=0 || failed() {return Err(-abi::EACCES);}
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
        match view.read(path) {
            Ok(data)=>Ok(Some(data)),
            Err(AuthorizationError::Filesystem(sosofs::FsError::NotFound))=>Ok(None),
            Err(e)=>Err(errno(e)),
        }
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=path;Err(-abi::ENOSYS)}
}
#[cfg(feature="drv-live-disk")]
pub(crate) fn boot_list(path:&str)->Result<Option<alloc::vec::Vec<(alloc::string::String,u64)>>,i64> {
    #[cfg(feature="drv-virtio-blk")]
    {
        if !root_test() || super::current_pid()!=0 || failed() {return Err(-abi::EACCES);}
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
        match view.list(path) {
            Ok(data)=>Ok(Some(data)),
            Err(AuthorizationError::Filesystem(sosofs::FsError::NotFound))=>Ok(None),
            Err(e)=>Err(errno(e)),
        }
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=path;Err(-abi::ENOSYS)}
}

/// OTA evidence is measured in bounded chunks: managed files such as
/// bin/rustc (232 MB) must never need a buffer of their own size.
#[cfg(feature="v12-installed-root")]
fn ota_measure_history<D:BlockDevice>(view:&mut sosofs::permissions::AuthorizedV12<'_,'_,D>,path:&str,max:u64)
    ->Result<Option<soso_update_core::txn::journal::Contenido>,soso_update_core::txn::history::HistoryError> {
    let mut m=soso_update_core::txn::journal::Medidor::default();
    let found=view.ota_history_stream(path,max,&mut |chunk|m.tramo(chunk))
        .map_err(|_|soso_update_core::txn::history::HistoryError::Io)?;
    Ok(found.then(||m.fin()))
}

/// Content-only admission of literal root paths.
#[cfg(feature="v12-installed-root")]
fn ota_measure_literal<D:BlockDevice>(view:&mut sosofs::permissions::AuthorizedV12<'_,'_,D>,path:&str,max:u64)
    ->Result<Option<soso_update_core::txn::journal::Contenido>,()> {
    let max=usize::try_from(max).map_err(|_|())?;
    Ok(view.ota_active_read(path,max).map_err(|_|())?
        .map(|bytes|soso_update_core::txn::journal::Contenido::de(&bytes)))
}

#[cfg(feature="v12-ota")]
fn ota_measure_active<D:BlockDevice>(view:&mut sosofs::permissions::AuthorizedV12<'_,'_,D>,path:&str,max:u64)
    ->Result<Option<soso_update_core::txn::native_apply::FileImage>,()> {
    let mut m=soso_update_core::txn::journal::Medidor::default();
    let stat=view.ota_active_file_stream(path,max,&mut |chunk|m.tramo(chunk)).map_err(|_|())?;
    Ok(stat.map(|s|soso_update_core::txn::native_apply::FileImage{content:m.fin(),
        metadata:soso_update_core::txn::metadata::FileMetadata{uid:s.permissions.uid,gid:s.permissions.gid,
            mode:s.permissions.mode,mtime:s.mtime}}))
}

/// Compare and publish under the caller's single filesystem borrow. The
/// CoW commit happens only if the copied bytes are the announced image.
#[cfg(feature="v12-ota")]
fn ota_publish_measured<D:BlockDevice>(view:&mut sosofs::permissions::AuthorizedV12<'_,'_,D>,path:&str,
    expected:Option<&soso_update_core::txn::native_apply::FileImage>,
    target:Option<(&str,&soso_update_core::txn::native_apply::FileImage)>)->Result<(),()> {
    use sosofs::permissions::{InodePermissions,OtaFileStat};
    if ota_measure_active(view,path,u64::MAX)?.as_ref()!=expected {
        return Err(());
    }
    let stat=|i:&soso_update_core::txn::native_apply::FileImage|OtaFileStat{size:i.content.size,
        permissions:InodePermissions{uid:i.metadata.uid,gid:i.metadata.gid,mode:i.metadata.mode},
        mtime:i.metadata.mtime};
    let mut m=Some(soso_update_core::txn::journal::Medidor::default());
    view.ota_publish_file_from(path,expected.map(stat),target.map(|(from,i)|(from,stat(i))),
        &mut |chunk|match chunk {
            Some(chunk)=>m.as_mut().is_some_and(|m|{m.tramo(chunk);true}),
            None=>m.take().map(|m|m.fin()).as_ref()==target.map(|(_,i)|&i.content),
        }).map_err(|_|())
}

/// Bounded literal release read for native admission, independent of legacy boot_read.
#[cfg(feature="v12-installed-root")]
pub(crate) fn boot_native_release() -> Result<Option<alloc::vec::Vec<u8>>,i64> {
    boot_managed_read("etc/soso-release",4096)
}

/// A whole managed file, literal and unaliased, of at most max bytes.
#[cfg(feature="v12-installed-root")]
pub(crate) fn boot_managed_read(relative:&str,max:usize) -> Result<Option<alloc::vec::Vec<u8>>,i64> {
    if !root_candidate() || super::current_pid()!=0 || failed() { return Err(-abi::EACCES); }
    let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
    fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077)
        .ota_active_read(relative,max).map_err(errno)
}

/// Move the history of the classic updater out of the native one's way.
/// False if there was none. The rename is one durable transaction.
#[cfg(feature="v12-ota")]
pub(crate) fn boot_set_history_aside() -> Result<bool,i64> {
    if !installed_root() || super::current_pid()!=0 || failed() { return Err(-abi::EACCES); }
    let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
    let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    match view.rename_directory(soso_update_core::txn::history::BASE,"/var/lib/soso-update-v11",crate::time::wall_secs()) {
        Ok(())=>Ok(true),
        Err(AuthorizationError::Filesystem(sosofs::FsError::NotFound))=>Ok(false),
        Err(e)=>Err(errno(e)),
    }
}

/// Inspect the entire native OTA history under one filesystem borrow.
#[cfg(feature="v12-installed-root")]
pub(crate) fn boot_history(
    record: Option<&soso_update_core::BootRecord>, guid: &str,
) -> Result<soso_update_core::txn::history::Report, soso_update_core::txn::history::HistoryError> {
    use soso_update_core::txn::history::{self, HistoryError};
    if !root_candidate() || super::current_pid() != 0 || failed() {
        return Err(HistoryError::Io);
    }
    struct Reader<'a, 'id, D: block_dev::BlockDevice>(
        sosofs::permissions::AuthorizedV12<'a, 'id, D>);
    impl<D: block_dev::BlockDevice> history::Reader for Reader<'_, '_, D> {
        fn directories(&mut self) -> Result<alloc::vec::Vec<alloc::string::String>, HistoryError> {
            self.0.ota_history_list().map_err(|_| HistoryError::Io)
        }
        fn read(&mut self, path: &str, max: usize) -> Result<Option<alloc::vec::Vec<u8>>, HistoryError> {
            self.0.ota_history_read(path, max).map_err(|_| HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.0,path,max)
        }
    }
    let mut fs = VOLUME.get().ok_or(HistoryError::Io)?.lock();
    let mut reader = Reader(fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077));
    history::inspect(&mut reader, record, guid)
}

/// Hold the root filesystem still while an EFI decision is published: any
/// other writer waits here instead of reaching the fenced namespace.
#[cfg(feature="v12-ota")]
pub(crate) struct QuietRoot { _volume: spin::MutexGuard<'static, Volume> }
#[cfg(feature="v12-ota")]
pub(crate) fn quiesce_root() -> Option<QuietRoot> {
    VOLUME.get().map(|volume| QuietRoot { _volume: volume.lock() })
}

/// Whether this kernel may carry the transaction further. The evidence is in
/// the bound decision and its inventories, checked by every caller; this is
/// about the moment. Test builds also demand their marker on the root.
#[cfg(feature="v12-ota")]
pub(crate) fn ota_transaction_admitted(guid: &str, id: &soso_update_core::txn::TxnId) -> bool {
    #[cfg(feature="v12-test-ota-guest-write")]
    { ota_guest_fixture_matches(guid,id) }
    #[cfg(not(feature="v12-test-ota-guest-write"))]
    {
        let _=(guid,id);
        installed_root() && !ota_quarantined() && !failed()
            && crate::drivers::live_disk::native_io_pid_allowed()
    }
}

/// Explicit, root-owned disposable test marker bound to the exact ESP
/// and transaction. This is not an authorization format for production.
#[cfg(feature="v12-test-ota-guest-write")]
pub(crate) fn ota_guest_fixture_matches(guid: &str, id: &soso_update_core::txn::TxnId) -> bool {
    // PID 0 at boot, or the owner of the open arm/confirmation window: the
    // confirmation of a trial runs as PID 1.
    if !installed_root() || ota_quarantined() || failed()
        || !crate::drivers::live_disk::native_io_pid_allowed() {
        return false;
    }
    let Some(volume)=VOLUME.get() else {return false;};
    let mut fs=volume.lock();
    let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    use soso_update_core::txn::native_publish::guest_fixture;
    let expected=guest_fixture::marker(guid,*id);
    // One marker per rehearsed transaction, all of the same length.
    matches!(view.ota_active_read(guest_fixture::ROOT_MARKER,4096),
        Ok(Some(bytes)) if bytes.chunks(expected.len()).any(|m|m==expected.as_bytes()))
}

/// Select only root work for an explicit pending decision. A terminal
/// journal falls through to the separate EFI publication coordinator.
#[cfg(feature="v12-test-ota-guest-write")]
pub(crate) fn boot_root_work(record:&soso_update_core::BootRecord)
    ->Result<Option<(soso_update_core::txn::native_apply::Direction,
                      soso_update_core::txn::journal::Contenido)>,()>
{
    use soso_update_core::txn::{bootrec::Decision, journal::Journal,
        native_apply::Direction, history, reconcile::{reconcile,EstadoEsp,EstadoJournal,Recuperacion},TxnState};
    if !installed_root() || ota_quarantined() || super::current_pid()!=0 || failed() {
        return Err(());
    }
    if !matches!(record.decision,Decision::Armado|Decision::Revertir) {return Ok(None);}
    if record.dir!=record.id.dir() {return Err(());}
    let mut fs=VOLUME.get().ok_or(())?.lock();
    let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    let base=alloc::format!("{}/{}",history::BASE,record.dir);
    let a=view.ota_history_read(&alloc::format!("{base}/diario.0"),history::MAX_RECORD).map_err(|_|())?;
    let b=view.ota_history_read(&alloc::format!("{base}/diario.1"),history::MAX_RECORD).map_err(|_|())?;
    let j=Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|_|())?;
    if j.id!=record.id || j.version_nueva!=record.version_nueva || j.version_anterior!=record.version_anterior {
        return Err(());
    }
    let direction=match (record.decision,reconcile(&EstadoEsp::Registro(record.clone()),&EstadoJournal::Diario(j.clone()))) {
        (Decision::Armado,Recuperacion::Aplicar(_))=>Direction::Apply,
        (Decision::Revertir,Recuperacion::Revertir(_)) if j.estado!=TxnState::Armado=>Direction::Revert,
        _=>return Ok(None),
    };
    Ok(Some((direction,j.kernel_anterior.ok_or(())?)))
}

/// The caller owns the exclusive NVMe root window and has certified the
/// actual EFI backup. Hold the filesystem lock across all CoW operations
/// and rechecks. Never publish an EFI decision or admit init here.
#[cfg(feature="v12-test-ota-guest-write")]
pub(crate) fn boot_apply_root(record:&soso_update_core::BootRecord,guid:&str,
    retained:&soso_update_core::txn::journal::Contenido,
    direction:soso_update_core::txn::native_apply::Direction)
    ->Result<soso_update_core::txn::journal::Journal,soso_update_core::txn::native_apply::Error>
{
    use soso_update_core::txn::{history,native_apply::{self,Error}};
    if !installed_root() || ota_quarantined() || super::current_pid()!=0 || failed()
        || !ota_guest_fixture_matches(guid,&record.id) {return Err(Error::Io);}
    let measured=crate::ota_boot_identity::measured().ok_or(Error::Kernel)?;
    struct RootStore<'a,'id,D:BlockDevice> {
        view:sosofs::permissions::AuthorizedV12<'a,'id,D>,
        fenced:bool,
    }
    impl<D:BlockDevice> RootStore<'_,'_,D> {
        fn read_file(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,history::HistoryError> {
            self.view.ota_history_read(path,max).map_err(|_|history::HistoryError::Io)
        }
    }
    impl<D:BlockDevice> history::Reader for RootStore<'_,'_,D> {
        fn directories(&mut self)->Result<alloc::vec::Vec<alloc::string::String>,history::HistoryError> {
            self.view.ota_history_list().map_err(|_|history::HistoryError::Io)
        }
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,history::HistoryError> {
            self.view.ota_history_read(path,max).map_err(|_|history::HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.view,path,max)
        }
    }
    impl<D:BlockDevice> native_apply::Store for RootStore<'_,'_,D> {
        fn active(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,()> {
            self.view.ota_active_read(path,max).map_err(|_|())
        }
        fn replace_existing(&mut self,path:&str,data:&[u8])->Result<(),()> {
            if self.fenced {return Err(());}
            self.view.ota_replace_existing(path,data,0).map_err(|_|())
        }
        fn save_copy(&mut self,path:&str,data:&[u8])->Result<(),()> {
            if self.fenced {return Err(());}
            self.view.ota_save_journal_copy(path,data,0).map_err(|_|())
        }
        fn fence_uncertain(&mut self) {
            self.fenced=true;
            quarantine_ota_root();
        }
    }
    let mut fs=VOLUME.get().ok_or(Error::Io)?.lock();
    let view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    let mut store=RootStore{view,fenced:false};
    native_apply::run(&mut store,record,guid,&measured,retained,direction)
}

/// A2 admission for the single retained transaction. The release manifest
/// and both metadata inventories are immutable staged evidence, hashed by
/// the format-4 EFI decision. No legacy fallback is permitted.
#[cfg(feature="v12-installed-root")]
pub(crate) fn boot_history_bound(record:&soso_update_core::txn::bootrec::BoundBootRecord,
    guid:&str)->Result<soso_update_core::txn::history::Report,
        soso_update_core::txn::history::HistoryError> {
    use soso_update_core::txn::history::Reader as _;
    use soso_update_core::txn::{bootrec::BoundBootRecord,journal::Journal,history::{self,HistoryError}};
    if !installed_root() || ota_quarantined() || super::current_pid()!=0 || failed()
        || record.decision().dir!=record.decision().id.dir() {
        return Err(HistoryError::Io);
    }
    struct Reader<'a,'id,D:BlockDevice>(sosofs::permissions::AuthorizedV12<'a,'id,D>);
    impl<D:BlockDevice> history::Reader for Reader<'_,'_,D> {
        fn directories(&mut self)->Result<alloc::vec::Vec<alloc::string::String>,HistoryError> {
            self.0.ota_history_list().map_err(|_|HistoryError::Io)
        }
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,HistoryError> {
            self.0.ota_history_read(path,max).map_err(|_|HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.0,path,max)
        }
    }
    let mut fs=VOLUME.get().ok_or(HistoryError::Io)?.lock();
    let mut reader=Reader(fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077));
    let base=alloc::format!("{}/{}",history::BASE,record.decision().dir);
    let dirs=reader.directories()?;
    if !dirs.contains(&record.decision().dir) {return Err(HistoryError::Directory);}
    let a=reader.read(&alloc::format!("{base}/diario.0"),history::MAX_RECORD)?;
    let b=reader.read(&alloc::format!("{base}/diario.1"),history::MAX_RECORD)?;
    let journal=Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|_|HistoryError::Journal)?;
    let manifest=reader.read(&alloc::format!("{base}/{}",soso_update_core::txn::native_apply::NATIVE_MANIFEST_NAME),
        history::MAX_RECORD)?.ok_or(HistoryError::Metadata)?;
    let release=reader.read(&alloc::format!("{base}/{}",soso_update_core::txn::native_apply::NATIVE_RELEASE_METADATA_NAME),
        history::MAX_RECORD)?.ok_or(HistoryError::Metadata)?;
    let transaction=reader.read(&alloc::format!("{base}/{}",soso_update_core::txn::native_apply::NATIVE_TRANSACTION_METADATA_NAME),
        history::MAX_RECORD)?.ok_or(HistoryError::Metadata)?;
    if soso_update_core::sha256(&manifest)!=journal.id.0
        || soso_update_core::sha256(&release)!=record.release_metadata_digest() {
        return Err(HistoryError::Metadata);
    }
    let metadata=record.verify_inventory(&journal,&transaction).map_err(|_|HistoryError::Metadata)?;
    history::inspect_recovery_with_metadata(&mut reader,record.decision(),guid,
        core::slice::from_ref(&metadata))
}

#[cfg(feature="v12-ota")]
pub(crate) fn boot_root_work_a2(record:&soso_update_core::txn::bootrec::BoundBootRecord)
    ->Result<Option<(soso_update_core::txn::native_apply::Direction,
        soso_update_core::txn::journal::Contenido)>,()> {
    use soso_update_core::txn::{bootrec::Decision,journal::Journal,history,
        native_apply::Direction,reconcile::{reconcile,EstadoEsp,EstadoJournal,Recuperacion}};
    if !installed_root() || ota_quarantined() || super::current_pid()!=0 || failed()
        || record.decision().dir!=record.decision().id.dir() {
        return Err(());
    }
    if !matches!(record.decision().decision,Decision::Armado|Decision::Revertir) {return Ok(None);}
    let mut fs=VOLUME.get().ok_or(())?.lock();
    let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    let base=alloc::format!("{}/{}",history::BASE,record.decision().dir);
    let a=view.ota_history_read(&alloc::format!("{base}/diario.0"),history::MAX_RECORD).map_err(|_|())?;
    let b=view.ota_history_read(&alloc::format!("{base}/diario.1"),history::MAX_RECORD).map_err(|_|())?;
    let journal=Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|_|())?;
    if journal.id!=record.decision().id
        || journal.version_nueva!=record.decision().version_nueva
        || journal.version_anterior!=record.decision().version_anterior {
        return Err(());
    }
    let direction=match (record.decision().decision,
        reconcile(&EstadoEsp::Registro(record.decision().clone()),&EstadoJournal::Diario(journal.clone()))) {
        (Decision::Armado,Recuperacion::Aplicar(_))=>Direction::Apply,
        (Decision::Revertir,Recuperacion::Revertir(_))=>Direction::Revert,
        _=>return Ok(None),
    };
    Ok(Some((direction,journal.kernel_anterior.ok_or(())?)))
}

/// Apply or resume the format-4 transaction using the real SosoFS CoW
/// backend. The only caller is the disposable guest recovery harness.
/// Read and certify all durable A2 staging evidence before EFI may be armed.
#[cfg(feature="v12-ota")]
///
/// `staged` is the operation the staged kernel pair belongs to: older closed
/// operations may still be retained next to it.
pub(crate) fn boot_prepare_arm_a2(staged:soso_update_core::txn::TxnId,before:&[u8],guid:&str,start_bytes:u64,failure_unit:u64)
    ->Result<soso_update_core::txn::native_publish::BoundCertifiedPublication,
        soso_update_core::txn::native_publish::PublishError> {
    use soso_update_core::txn::{history,native_apply,native_publish::BoundPublication,
        metadata::NativeMetadata,journal::Journal};
    use soso_update_core::txn::history::Reader as _;
    if !installed_root() || failed() || ota_quarantined() {
        return Err(soso_update_core::txn::native_publish::PublishError::Read);
    }
    let measured=crate::ota_boot_identity::measured()
        .ok_or(soso_update_core::txn::native_publish::PublishError::ActiveKernel)?;
    struct Reader<'a,'id,D:BlockDevice>(sosofs::permissions::AuthorizedV12<'a,'id,D>);
    impl<D:BlockDevice> history::Reader for Reader<'_,'_,D> {
        fn directories(&mut self)->Result<alloc::vec::Vec<alloc::string::String>,history::HistoryError> {
            self.0.ota_history_list().map_err(|_|history::HistoryError::Io)
        }
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,history::HistoryError> {
            self.0.ota_history_read(path,max).map_err(|_|history::HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.0,path,max)
        }
    }
    let mut fs=VOLUME.get().ok_or(soso_update_core::txn::native_publish::PublishError::Read)?.lock();
    let mut reader=Reader(fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077));
    let dirs=reader.directories().map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?;
    if !dirs.contains(&staged.dir()) {return Err(soso_update_core::txn::native_publish::PublishError::Journal);}
    let base=alloc::format!("{}/{}",history::BASE,staged.dir());
    let a=reader.read(&alloc::format!("{base}/diario.0"),history::MAX_RECORD)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?;
    let b=reader.read(&alloc::format!("{base}/diario.1"),history::MAX_RECORD)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?;
    let copies=[a.as_deref(),b.as_deref()];
    let journal=Journal::pick_native(copies)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?;
    if journal.id!=staged {return Err(soso_update_core::txn::native_publish::PublishError::Journal);}
    let manifest=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_MANIFEST_NAME),history::MAX_RECORD)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?
        .ok_or(soso_update_core::txn::native_publish::PublishError::Journal)?;
    let release=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_RELEASE_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?
        .ok_or(soso_update_core::txn::native_publish::PublishError::Journal)?;
    let transaction=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_TRANSACTION_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?
        .ok_or(soso_update_core::txn::native_publish::PublishError::Journal)?;
    let digest_raw=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_RELEASE_DIGEST_NAME),history::MAX_RECORD)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?
        .ok_or(soso_update_core::txn::native_publish::PublishError::Journal)?;
    let digest_text=core::str::from_utf8(&digest_raw)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?.trim();
    let digest=soso_update_core::hash::decode_hex_sha256(digest_text)
        .filter(|d|soso_update_core::hex_of(*d)==digest_text)
        .ok_or(soso_update_core::txn::native_publish::PublishError::Journal)?;
    if soso_update_core::sha256(&manifest)!=journal.id.0
        || soso_update_core::sha256(&release)!=digest {
        return Err(soso_update_core::txn::native_publish::PublishError::Journal);
    }
    let transaction_meta=NativeMetadata::parse(&transaction,&journal)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?;
    let plan=BoundPublication::prepare_arm(before,copies,&manifest,&release,digest,
        &transaction,start_bytes,failure_unit)?;
    history::inspect_recovery_with_metadata(&mut reader,plan.prospective_record().decision(),
        guid,core::slice::from_ref(&transaction_meta))
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::Journal)?;
    // The history reader only sees /var/lib/soso-update.
    let active_release=reader.0.ota_active_read("etc/soso-release",4096)
        .map_err(|_|soso_update_core::txn::native_publish::PublishError::ActiveRoot)?
        .ok_or(soso_update_core::txn::native_publish::PublishError::ActiveRoot)?;
    let mut read=|path:&str,max:u64|->Result<Option<native_apply::FileImage>,()> {
        ota_measure_active(&mut reader.0,path,max)
    };
    plan.certify_pair(&active_release,&measured,&mut read)
}

#[cfg(feature="v12-ota")]
pub(crate) fn boot_apply_root_a2(record:&soso_update_core::txn::bootrec::BoundBootRecord,
    guid:&str,retained:&soso_update_core::txn::journal::Contenido,
    direction:soso_update_core::txn::native_apply::Direction)
    ->Result<soso_update_core::txn::journal::Journal,soso_update_core::txn::native_apply::Error> {
    use soso_update_core::txn::history::Reader as _;
    use soso_update_core::txn::{history,native_apply::{self,Error}};
    if !installed_root() || ota_quarantined() || super::current_pid()!=0 || failed()
        || !ota_transaction_admitted(guid,&record.decision().id) {
        return Err(Error::Io);
    }
    let measured=crate::ota_boot_identity::measured().ok_or(Error::Kernel)?;
    struct RootStore<'a,'id,D:BlockDevice> {
        view:sosofs::permissions::AuthorizedV12<'a,'id,D>,
        fenced:bool,
    }
    impl<D:BlockDevice> history::Reader for RootStore<'_,'_,D> {
        fn directories(&mut self)->Result<alloc::vec::Vec<alloc::string::String>,history::HistoryError> {
            self.view.ota_history_list().map_err(|_|history::HistoryError::Io)
        }
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,history::HistoryError> {
            self.view.ota_history_read(path,max).map_err(|_|history::HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.view,path,max)
        }
    }
    impl<D:BlockDevice> native_apply::Store for RootStore<'_,'_,D> {
        fn active(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,()> {
            self.view.ota_active_read(path,max).map_err(|_|())
        }
        fn replace_existing(&mut self,_:&str,_:&[u8])->Result<(),()> {Err(())}
        fn save_copy(&mut self,path:&str,data:&[u8])->Result<(),()> {
            if self.fenced {return Err(());}
            self.view.ota_save_journal_copy(path,data,0).map_err(|_|())
        }
        fn active_image(&mut self,path:&str,max:u64)->Result<Option<native_apply::FileImage>,()> {
            ota_measure_active(&mut self.view,path,max)
        }
        fn publish_image(&mut self,path:&str,expected:Option<&native_apply::FileImage>,
            target:Option<(&str,&native_apply::FileImage)>)->Result<(),()> {
            if self.fenced {return Err(());}
            ota_publish_measured(&mut self.view,path,expected,target)
        }
        fn fence_uncertain(&mut self) {self.fenced=true;quarantine_ota_root();}
    }
    let mut fs=VOLUME.get().ok_or(Error::Io)?.lock();
    let view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    let mut store=RootStore{view,fenced:false};
    let base=alloc::format!("{}/{}",history::BASE,record.decision().dir);
    let manifest=store.read(&alloc::format!("{base}/{}",native_apply::NATIVE_MANIFEST_NAME),history::MAX_RECORD)
        .map_err(|_|Error::Io)?.ok_or(Error::Journal)?;
    let release=store.read(&alloc::format!("{base}/{}",native_apply::NATIVE_RELEASE_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|Error::Io)?.ok_or(Error::Journal)?;
    let transaction=store.read(&alloc::format!("{base}/{}",native_apply::NATIVE_TRANSACTION_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|Error::Io)?.ok_or(Error::Journal)?;
    native_apply::run_bound_with_inventory(&mut store,record,guid,&measured,retained,direction,
        &manifest,&release,&transaction)
}

/// Observe the fully applied pending pair on a fresh boot. No trial
/// launch, journal advance or confirmation is permitted by this result.
#[cfg(feature="v12-test-ota-guest-write")]
pub(crate) fn boot_observe_trial(record:&soso_update_core::BootRecord,guid:&str)
    ->Result<Option<(soso_update_core::txn::history::Report,soso_update_core::txn::native_trial::Binding)>,
        soso_update_core::txn::native_publish::PublishError>
{
    use soso_update_core::txn::{bootrec::Decision,TxnState,journal::Journal,history,native_trial,
        native_publish::{observe_trial,PublishError}};
    if record.decision!=Decision::Probando {return Ok(None);}
    if !installed_root() || ota_quarantined() || super::current_pid()!=0 || failed()
        || record.dir!=record.id.dir() {return Err(PublishError::Read);}
    struct Reader<'a,'id,D:BlockDevice>(sosofs::permissions::AuthorizedV12<'a,'id,D>);
    impl<D:BlockDevice> history::Reader for Reader<'_,'_,D> {
        fn directories(&mut self)->Result<alloc::vec::Vec<alloc::string::String>,history::HistoryError> {
            self.0.ota_history_list().map_err(|_|history::HistoryError::Io)
        }
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,history::HistoryError> {
            self.0.ota_history_read(path,max).map_err(|_|history::HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.0,path,max)
        }
    }
    let mut fs=VOLUME.get().ok_or(PublishError::Read)?.lock();
    let mut reader=Reader(fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077));
    let base=alloc::format!("{}/{}",history::BASE,record.dir);
    let a=reader.0.ota_history_read(&alloc::format!("{base}/diario.0"),history::MAX_RECORD)
        .map_err(|_|PublishError::Journal)?;
    let b=reader.0.ota_history_read(&alloc::format!("{base}/diario.1"),history::MAX_RECORD)
        .map_err(|_|PublishError::Journal)?;
    let j=Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|_|PublishError::Journal)?;
    if j.estado!=TxnState::Probando {return Ok(None);}
    let measured=crate::ota_boot_identity::measured().ok_or(PublishError::ActiveKernel)?;
    let release=reader.0.ota_active_read("etc/soso-release",4096)
        .map_err(|_|PublishError::ActiveRoot)?.ok_or(PublishError::ActiveRoot)?;
    observe_trial(record,&j,&release,&measured,|path,max|ota_measure_literal(&mut reader.0,path,max))?;
    let report=history::inspect_trial(&mut reader,record,guid).map_err(|_|PublishError::Journal)?;
    let binding=native_trial::Binding::new(record,&j,guid).map_err(|_|PublishError::Journal)?;
    Ok(Some((report,binding)))
}

/// Explicit request for exercising receipt consumption without launching
/// userspace. A pre-existing receipt always blocks a second consumption.
/// The request is part of the disposable fixture, not a production permit.
#[cfg(feature="v12-test-ota-guest-write")]
pub(crate) fn boot_trial_receipt_requested(binding:&soso_update_core::txn::native_trial::Binding)
    ->Result<bool,soso_update_core::txn::native_trial::Error>
{
    use soso_update_core::txn::native_trial::{Error,Status,MAX_RECEIPT};
    if !installed_root() || ota_quarantined() || super::current_pid()!=0 || failed() {
        return Err(Error::Read);
    }
    let mut fs=VOLUME.get().ok_or(Error::Read)?.lock();
    let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    let existing=view.ota_history_read(&binding.path(),MAX_RECEIPT).map_err(|_|Error::Read)?;
    if binding.inspect(existing.as_deref())?==Status::Consumed {
        crate::println!("V12_OTA_TEST_TRIAL_ALREADY_CONSUMED");
        return Ok(false);
    }
    let request=view.ota_history_read(&binding.test_request_path(),MAX_RECEIPT).map_err(|_|Error::Read)?;
    match request {
        None=>Ok(false),
        Some(bytes) if bytes==binding.receipt()=>Ok(true),
        Some(_)=>Err(Error::Foreign),
    }
}

/// Caller holds the certified exclusive root window. No userspace is
/// started in this test: deliberately drop the volatile launch permit.
#[cfg(feature="v12-test-ota-guest-write")]
pub(crate) fn boot_consume_trial_receipt(binding:soso_update_core::txn::native_trial::Binding)
    ->Result<(),soso_update_core::txn::native_trial::Error>
{
    use soso_update_core::txn::native_trial::{self,Error,MAX_RECEIPT};
    if !installed_root() || ota_quarantined() || super::current_pid()!=0 || failed() {
        return Err(Error::Read);
    }
    struct ReceiptStore<'a,'id,D:BlockDevice>(sosofs::permissions::AuthorizedV12<'a,'id,D>);
    impl<D:BlockDevice> native_trial::Store for ReceiptStore<'_,'_,D> {
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,()> {
            self.0.ota_history_read(path,max).map_err(|_|())
        }
        fn create_once(&mut self,path:&str,bytes:&[u8])->Result<(),()> {
            self.0.ota_create_trial_attempt(path,bytes,0).map_err(|_|())
        }
        fn fence_uncertain(&mut self) {quarantine_ota_root();}
    }
    let mut fs=VOLUME.get().ok_or(Error::Read)?.lock();
    let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
    let request=view.ota_history_read(&binding.test_request_path(),MAX_RECEIPT).map_err(|_|Error::Read)?;
    if request.as_deref()!=Some(binding.receipt()) {return Err(Error::Foreign);}
    let permit=native_trial::consume(&mut ReceiptStore(view),binding)?;
    drop(permit);
    Ok(())
}

/// A2 format-4 decision coordinator for the disposable guest. It reads
/// the complete immutable evidence and the active root under one SosoFS
/// borrow; no EFI write occurs until the caller consumes the certified plan.
#[cfg(feature="v12-ota")]
pub(crate) fn boot_terminal_plan_a2(before:&[u8],start_bytes:u64,failure_unit:u64,guid:&str)
    ->Result<(soso_update_core::txn::native_publish::BoundCertifiedPublication,
        soso_update_core::txn::history::Report),
        soso_update_core::txn::native_publish::PublishError> {
    use soso_update_core::txn::history::Reader as _;
    use soso_update_core::txn::{
        bootrec::{BoundBootRecord,Decision},
        history::{self,HistoryError},
        journal::Journal,
        metadata::{NativeMetadata,FileMetadata},
        native_apply::{self,FileImage},
        native_publish::{BoundPublication,PublishError},
        TxnState,
    };
    if !installed_root() || failed() || ota_quarantined()
        || !(super::current_pid()==0 || (super::current_pid()==1
            && ota_transaction_admitted(guid,&BoundBootRecord::pick(before)
                .map_err(|_|PublishError::Decision)?.decision().id))) {
        return Err(PublishError::Read);
    }
    let record=BoundBootRecord::pick(before).map_err(|_|PublishError::Decision)?;
    if record.decision().dir!=record.decision().id.dir() {
        return Err(PublishError::Journal);
    }
    let measured=crate::ota_boot_identity::measured().ok_or(PublishError::ActiveKernel)?;
    struct Reader<'a,'id,D:BlockDevice>(sosofs::permissions::AuthorizedV12<'a,'id,D>);
    impl<D:BlockDevice> history::Reader for Reader<'_,'_,D> {
        fn directories(&mut self)->Result<alloc::vec::Vec<alloc::string::String>,HistoryError> {
            self.0.ota_history_list().map_err(|_|HistoryError::Io)
        }
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,HistoryError> {
            self.0.ota_history_read(path,max).map_err(|_|HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.0,path,max)
        }
    }
    let mut fs=VOLUME.get().ok_or(PublishError::Read)?.lock();
    let mut reader=Reader(fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077));
    let base=alloc::format!("{}/{}",history::BASE,record.decision().dir);
    let dirs=reader.directories().map_err(|_|PublishError::Journal)?;
    if !dirs.contains(&record.decision().dir) {return Err(PublishError::Journal);}
    let a=reader.read(&alloc::format!("{base}/diario.0"),history::MAX_RECORD)
        .map_err(|_|PublishError::Journal)?;
    let b=reader.read(&alloc::format!("{base}/diario.1"),history::MAX_RECORD)
        .map_err(|_|PublishError::Journal)?;
    let copies=[a.as_deref(),b.as_deref()];
    let journal=Journal::pick_native(copies).map_err(|_|PublishError::Journal)?;
    let manifest=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_MANIFEST_NAME),history::MAX_RECORD)
        .map_err(|_|PublishError::Journal)?.ok_or(PublishError::Journal)?;
    let release_meta=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_RELEASE_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|PublishError::Journal)?.ok_or(PublishError::Journal)?;
    let transaction=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_TRANSACTION_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|PublishError::Journal)?.ok_or(PublishError::Journal)?;
    if soso_update_core::sha256(&manifest)!=journal.id.0
        || soso_update_core::sha256(&release_meta)!=record.release_metadata_digest() {
        return Err(PublishError::Journal);
    }
    let metadata:NativeMetadata=record.verify_inventory(&journal,&transaction)
        .map_err(|_|PublishError::Journal)?;
    let report=history::inspect_recovery_with_metadata(&mut reader,record.decision(),guid,
        core::slice::from_ref(&metadata)).map_err(|_|PublishError::Journal)?;
    let active_release=reader.0.ota_active_read("etc/soso-release",4096)
        .map_err(|_|PublishError::ActiveRoot)?.ok_or(PublishError::ActiveRoot)?;
    let mut read=|path:&str,max:u64|->Result<Option<FileImage>,()> {
        ota_measure_active(&mut reader.0,path,max)
    };
    let plan=match (record.decision().decision,journal.estado) {
        (Decision::Armado,TxnState::Probando)=>BoundPublication::prepare_trial(before,copies,
            &record,&manifest,&release_meta,&transaction,start_bytes,failure_unit)?,
        (Decision::Probando,TxnState::Confirmado)=>BoundPublication::prepare_confirm(before,copies,
            &record,&manifest,&release_meta,&transaction,start_bytes,failure_unit)?,
        // A Probando record seen on a fresh boot with no health accreditation
        // is a failed attempt. Publish Revertir first; root changes happen
        // only on the following recovery pass.
        (Decision::Probando,TxnState::Probando)=>BoundPublication::prepare_revert_request(
            before,copies,&record,&manifest,&release_meta,&transaction,&active_release,&measured,
            &mut read,start_bytes,failure_unit)?,
        (Decision::Revertir,TxnState::Revertido)=>BoundPublication::prepare_revert_complete(
            before,copies,&record,&manifest,&release_meta,&transaction,&active_release,&measured,
            &mut read,start_bytes,failure_unit)?,
        _=>return Err(PublishError::Decision),
    };
    let certified=plan.certify_pair(&active_release,&measured,read)?;
    Ok((certified,report))
}

#[cfg(feature="v12-ota")]
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct A2TrialPermit {
    id:soso_update_core::txn::TxnId,
    boot_seq:u64,
    receipt_digest:soso_update_core::Hash256,
}
#[cfg(feature="v12-ota")]
static A2_TRIAL_PERMIT:spin::Mutex<Option<A2TrialPermit>>=spin::Mutex::new(None);

/// Whether this boot was admitted as an A2 trial that is still unconfirmed.
#[cfg(feature="v12-ota")]
pub(crate) fn a2_trial_admitted()->bool {A2_TRIAL_PERMIT.lock().is_some()}

#[cfg(feature="v12-ota")]
pub(crate) fn a2_trial_permit_active(record:&soso_update_core::txn::bootrec::BoundBootRecord)->bool {
    let Some(permit)=*A2_TRIAL_PERMIT.lock() else {return false;};
    permit.id==record.decision().id && permit.boot_seq==record.decision().seq
        && permit.receipt_digest!=[0;32]
}
#[cfg(feature="v12-ota")]
fn clear_a2_trial_permit(record:&soso_update_core::txn::bootrec::BoundBootRecord)->bool {
    let mut slot=A2_TRIAL_PERMIT.lock();
    if slot.is_some_and(|p|p.id==record.decision().id && p.boot_seq==record.decision().seq) {
        *slot=None;true
    } else {false}
}

/// Returns Some(true) for a newly consumed one-shot launch permit,
/// Some(false) for a receipt already consumed on a previous boot, and
/// None when this journal is not a first trial boot.
#[cfg(feature="v12-ota")]
pub(crate) fn boot_consume_trial_a2(record:&soso_update_core::txn::bootrec::BoundBootRecord,
    guid:&str)->Result<Option<bool>,()> {
    use soso_update_core::txn::{history,native_apply,native_trial::{self,BoundBinding},
        native_publish::observe_bound_trial,journal::Journal,metadata::{NativeMetadata,FileMetadata},TxnState};
    use soso_update_core::txn::bootrec::Decision;
    if !installed_root() || super::current_pid()!=0 || failed() || ota_quarantined()
        || record.decision().decision!=Decision::Probando
        || !ota_transaction_admitted(guid,&record.decision().id) {
        return Err(());
    }
    if a2_trial_permit_active(record) {return Ok(Some(true));}
    let measured=crate::ota_boot_identity::measured().ok_or(())?;
    struct TrialStore<'a,'id,D:BlockDevice>(sosofs::permissions::AuthorizedV12<'a,'id,D>,bool);
    impl<D:BlockDevice> TrialStore<'_,'_,D> {
        fn read_file(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,()> {
            self.0.ota_history_read(path,max).map_err(|_|())
        }
    }
    impl<D:BlockDevice> history::Reader for TrialStore<'_,'_,D> {
        fn directories(&mut self)->Result<alloc::vec::Vec<alloc::string::String>,history::HistoryError> {
            self.0.ota_history_list().map_err(|_|history::HistoryError::Io)
        }
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,history::HistoryError> {
            self.0.ota_history_read(path,max).map_err(|_|history::HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.0,path,max)
        }
    }
    impl<D:BlockDevice> native_trial::Store for TrialStore<'_,'_,D> {
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,()> {
            self.0.ota_history_read(path,max).map_err(|_|())
        }
        fn create_once(&mut self,path:&str,bytes:&[u8])->Result<(),()> {
            if self.1 {return Err(());}
            self.0.ota_create_trial_attempt(path,bytes,0).map_err(|_|())
        }
        fn fence_uncertain(&mut self) {self.1=true;quarantine_ota_root();}
    }
    let mut fs=VOLUME.get().ok_or(())?.lock();
    let mut store=TrialStore(fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077),false);
    let base=alloc::format!("{}/{}",history::BASE,record.decision().dir);
    let dirs=history::Reader::directories(&mut store).map_err(|_|())?;
    if !dirs.contains(&record.decision().dir) {return Err(());}
    let a=store.read_file(&alloc::format!("{base}/diario.0"),history::MAX_RECORD).map_err(|_|())?;
    let b=store.read_file(&alloc::format!("{base}/diario.1"),history::MAX_RECORD).map_err(|_|())?;
    let journal=Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|_|())?;
    if journal.estado!=TxnState::Probando {return Ok(None);}
    let manifest=store.read_file(&alloc::format!("{base}/{}",native_apply::NATIVE_MANIFEST_NAME),history::MAX_RECORD)
        .map_err(|_|())?.ok_or(())?;
    let release=store.read_file(&alloc::format!("{base}/{}",native_apply::NATIVE_RELEASE_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|())?.ok_or(())?;
    let transaction=store.read_file(&alloc::format!("{base}/{}",native_apply::NATIVE_TRANSACTION_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|())?.ok_or(())?;
    if soso_update_core::sha256(&manifest)!=journal.id.0
        || soso_update_core::sha256(&release)!=record.release_metadata_digest() {
        return Err(());
    }
    let metadata:NativeMetadata=record.verify_inventory(&journal,&transaction).map_err(|_|())?;
    history::inspect_recovery_with_metadata(&mut store,record.decision(),guid,
        core::slice::from_ref(&metadata)).map_err(|_|())?;
    let active_release=store.0.ota_active_read("etc/soso-release",4096).map_err(|_|())?.ok_or(())?;
    let mut read=|path:&str,max:u64|->Result<Option<native_apply::FileImage>,()> {
        ota_measure_active(&mut store.0,path,max)
    };
    observe_bound_trial(record,&journal,&manifest,&release,&transaction,&active_release,
        &measured,&mut read).map_err(|_|())?;
    let binding=BoundBinding::new(record,&journal,guid,&transaction).map_err(|_|())?;
    let permit=match native_trial::consume_bound(&mut store,binding) {
        Ok(permit)=>permit,
        Err(native_trial::Error::AlreadyConsumed)=>return Ok(Some(false)),
        Err(_)=>return Err(()),
    };
    let binding=permit.binding();
    let mut slot=A2_TRIAL_PERMIT.lock();
    if slot.is_some() {return Err(());}
    *slot=Some(A2TrialPermit{id:binding.id(),boot_seq:binding.boot_seq(),
        receipt_digest:binding.digest()});
    Ok(Some(true))
}

/// Names the refused health check; every one of them fails closed alike.
#[cfg(feature="v12-ota")]
#[cfg_attr(feature="v12-test-ota-fail-health",allow(dead_code))]
fn a2_health_reject(line:u32) {crate::println!("V12_OTA_A2_HEALTH_REJECTED line={line}");}

/// PID 1 health gate for A2. The caller reaches this only after init's
/// shell-readiness policy succeeds. First certify the complete running pair,
/// then durably advance the journal; EFI confirmation is a separate step.
#[cfg(feature="v12-ota")]
pub(crate) fn boot_confirm_trial_a2(record:&soso_update_core::txn::bootrec::BoundBootRecord,
    guid:&str)->Result<(),()> {
    #[cfg(feature="v12-test-ota-fail-health")]
    {
        let _=(record,guid);
        crate::println!("V12_OTA_A2_TEST_HEALTH_REJECTED");
        return Err(());
    }
    use soso_update_core::txn::history::Reader as _;
    use soso_update_core::txn::{history,native_apply,native_publish::observe_bound_trial,
        native_trial::{self,BoundBinding},bootrec::Decision,journal::Journal,
        metadata::{NativeMetadata,FileMetadata},TxnEvent,TxnState};
    if !installed_root() || super::current_pid()!=1 || failed() || ota_quarantined()
        || !ota_transaction_admitted(guid,&record.decision().id)
        || record.decision().decision!=Decision::Probando {
        return Err(a2_health_reject(line!()));
    }
    let measured=crate::ota_boot_identity::measured().ok_or_else(||a2_health_reject(line!()))?;
    struct Reader<'a,'id,D:BlockDevice>(sosofs::permissions::AuthorizedV12<'a,'id,D>);
    impl<D:BlockDevice> history::Reader for Reader<'_,'_,D> {
        fn directories(&mut self)->Result<alloc::vec::Vec<alloc::string::String>,history::HistoryError> {
            self.0.ota_history_list().map_err(|_|history::HistoryError::Io)
        }
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,history::HistoryError> {
            self.0.ota_history_read(path,max).map_err(|_|history::HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.0,path,max)
        }
    }
    let mut fs=VOLUME.get().ok_or_else(||a2_health_reject(line!()))?.lock();
    let mut reader=Reader(fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077));
    let base=alloc::format!("{}/{}",history::BASE,record.decision().dir);
    let dirs=reader.directories().map_err(|_|a2_health_reject(line!()))?;
    if !dirs.contains(&record.decision().dir) {return Err(a2_health_reject(line!()));}
    let a=reader.read(&alloc::format!("{base}/diario.0"),history::MAX_RECORD)
        .map_err(|_|a2_health_reject(line!()))?;
    let b=reader.read(&alloc::format!("{base}/diario.1"),history::MAX_RECORD)
        .map_err(|_|a2_health_reject(line!()))?;
    let copies=[a.as_deref(),b.as_deref()];
    let mut journal=Journal::pick_native(copies).map_err(|_|a2_health_reject(line!()))?;
    if journal.estado!=TxnState::Probando || journal.id!=record.decision().id {return Err(a2_health_reject(line!()));}
    let manifest=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_MANIFEST_NAME),history::MAX_RECORD)
        .map_err(|_|a2_health_reject(line!()))?.ok_or_else(||a2_health_reject(line!()))?;
    let release=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_RELEASE_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|a2_health_reject(line!()))?.ok_or_else(||a2_health_reject(line!()))?;
    let transaction=reader.read(&alloc::format!("{base}/{}",native_apply::NATIVE_TRANSACTION_METADATA_NAME),history::MAX_RECORD)
        .map_err(|_|a2_health_reject(line!()))?.ok_or_else(||a2_health_reject(line!()))?;
    if soso_update_core::sha256(&manifest)!=journal.id.0
        || soso_update_core::sha256(&release)!=record.release_metadata_digest() {
        return Err(a2_health_reject(line!()));
    }
    let metadata:NativeMetadata=record.verify_inventory(&journal,&transaction).map_err(|_|a2_health_reject(line!()))?;
    let binding=BoundBinding::new(record,&journal,guid,&transaction).map_err(|_|a2_health_reject(line!()))?;
    let permit=*A2_TRIAL_PERMIT.lock();
    if !permit.is_some_and(|p|p.id==binding.id() && p.boot_seq==binding.boot_seq()
        && p.receipt_digest==binding.digest()) {
        return Err(a2_health_reject(line!()));
    }
    let receipt=reader.read(&binding.path(),native_trial::MAX_RECEIPT)
        .map_err(|_|a2_health_reject(line!()))?.ok_or_else(||a2_health_reject(line!()))?;
    if receipt.as_slice()!=binding.receipt() || soso_update_core::sha256(&receipt)!=binding.digest() {
        return Err(a2_health_reject(line!()));
    }
    history::inspect_recovery_with_metadata(&mut reader,record.decision(),guid,
        core::slice::from_ref(&metadata)).map_err(|_|a2_health_reject(line!()))?;
    let active_release=reader.0.ota_active_read("etc/soso-release",4096)
        .map_err(|_|a2_health_reject(line!()))?.ok_or_else(||a2_health_reject(line!()))?;
    let mut read=|path:&str,max:u64|->Result<Option<native_apply::FileImage>,()> {
        ota_measure_active(&mut reader.0,path,max)
    };
    observe_bound_trial(record,&journal,&manifest,&release,&transaction,&active_release,
        &measured,&mut read).map_err(|_|a2_health_reject(line!()))?;
    journal.avanzar(TxnEvent::PruebaSuperada).map_err(|_|a2_health_reject(line!()))?;
    let bytes=journal.prepare_native_advance(copies).map_err(|_|a2_health_reject(line!()))?;
    let index=(journal.seq%2) as usize;
    let path=alloc::format!("{base}/diario.{index}");
    reader.0.ota_save_journal_copy(&path,&bytes,0).map_err(|_|a2_health_reject(line!()))?;
    let after_a=reader.0.ota_history_read(&alloc::format!("{base}/diario.0"),history::MAX_RECORD).map_err(|_|a2_health_reject(line!()))?;
    let after_b=reader.0.ota_history_read(&alloc::format!("{base}/diario.1"),history::MAX_RECORD).map_err(|_|a2_health_reject(line!()))?;
    let after=[after_a,after_b];
    if after[index].as_deref()!=Some(bytes.as_slice())
        || after[1-index]!=if index==0 {b} else {a}
        || Journal::pick_native([after[0].as_deref(),after[1].as_deref()]).map_err(|_|a2_health_reject(line!()))?!=journal {
        quarantine_ota_root();
        return Err(a2_health_reject(line!()));
    }
    if !clear_a2_trial_permit(record) {quarantine_ota_root();return Err(a2_health_reject(line!()));}
    Ok(())
}

/// Prepare the prospective terminal decision under one filesystem lock.
/// Only called by a future exclusive early-recovery coordinator that has
/// independently accredited the ESP failure unit. This performs no writes.
#[cfg(feature="v12-ota")]
#[allow(dead_code)]
pub(crate) fn boot_terminal_plan(
    before: &[u8], start_bytes: u64, certified_failure_unit: u64, guid: &str,
    allow_trial: bool,
) -> Result<(soso_update_core::txn::native_publish::CertifiedPublication,
             soso_update_core::txn::history::Report), soso_update_core::txn::native_publish::PublishError> {
    use soso_update_core::txn::{
        bootrec::{BootLayout, BootRecord},
        history::{self, HistoryError},
        native_publish::{TerminalPublication, PublishError},
    };
    if !root_candidate() || super::current_pid()!=0 || failed() {
        return Err(PublishError::Read);
    }
    let record = BootRecord::pick_layout(BootLayout::Native,before).map_err(|_|PublishError::Decision)?;
    if record.dir != record.id.dir() { return Err(PublishError::Journal); }
    let measured = crate::ota_boot_identity::measured().ok_or(PublishError::ActiveKernel)?;
    struct Reader<'a,'id,D:block_dev::BlockDevice>(sosofs::permissions::AuthorizedV12<'a,'id,D>);
    impl<D:block_dev::BlockDevice> history::Reader for Reader<'_,'_,D> {
        fn directories(&mut self)->Result<alloc::vec::Vec<alloc::string::String>,HistoryError> {
            self.0.ota_history_list().map_err(|_|HistoryError::Io)
        }
        fn read(&mut self,path:&str,max:usize)->Result<Option<alloc::vec::Vec<u8>>,HistoryError> {
            self.0.ota_history_read(path,max).map_err(|_|HistoryError::Io)
        }
        fn measure(&mut self,path:&str,max:u64)->Result<Option<soso_update_core::txn::journal::Contenido>,history::HistoryError> {
            ota_measure_history(&mut self.0,path,max)
        }
    }
    let mut fs=VOLUME.get().ok_or(PublishError::Read)?.lock();
    let mut reader=Reader(fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077));
    let a=reader.0.ota_history_read(&alloc::format!("{}/{}/diario.0",history::BASE,record.dir),history::MAX_RECORD)
        .map_err(|_|PublishError::Journal)?;
    let b=reader.0.ota_history_read(&alloc::format!("{}/{}/diario.1",history::BASE,record.dir),history::MAX_RECORD)
        .map_err(|_|PublishError::Journal)?;
    let copies=[a.as_deref(),b.as_deref()];
    let plan=if allow_trial && record.decision==soso_update_core::txn::bootrec::Decision::Armado {
        // A cancelled operation can still use the ordinary terminal path.
        match TerminalPublication::trial_from_durable_copies(before,copies,start_bytes,certified_failure_unit) {
            Ok(p)=>p,
            Err(PublishError::Decision)=>TerminalPublication::from_durable_copies(before,copies,start_bytes,certified_failure_unit)?,
            Err(e)=>return Err(e),
        }
    } else {
        TerminalPublication::from_durable_copies(before,copies,start_bytes,certified_failure_unit)?
    };
    let report=if plan.prospective_record().decision==soso_update_core::txn::bootrec::Decision::Probando {
        history::inspect_trial(&mut reader,plan.prospective_record(),guid)
    } else { history::inspect(&mut reader,Some(plan.prospective_record()),guid) }
        .map_err(|_|PublishError::Journal)?;
    let release=reader.0.ota_active_read("etc/soso-release",4096)
        .map_err(|_|PublishError::ActiveRoot)?.ok_or(PublishError::ActiveRoot)?;
    let plan=plan.certify_pair(&release,&measured,|path,max|ota_measure_literal(&mut reader.0,path,max))?;
    // The coordinator must still check the actual retained EFI kernel,
    // idle kernel metadata, hardware accreditation and exclusive writer
    // ownership before consuming this plan in Session::publish.
    Ok((plan,report))
}

/// Early OTA mutations use the native authorized view, never the legacy
/// VFS. Each file publication is one CoW transaction.
#[cfg(feature="drv-live-disk")]
pub(crate) fn boot_write(path:&str,data:&[u8],mode:u16)->Result<(),i64> {
    #[cfg(feature="drv-virtio-blk")]
    {
        if !root_test() || super::current_pid()!=0 || failed() {return Err(-abi::EACCES);}
        if !writes_allowed() {return Err(-abi::EROFS);}
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0);
        view.replace_or_create_regular(path,data,crate::time::wall_secs(),mode).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=(path,data,mode);Err(-abi::ENOSYS)}
}
#[cfg(feature="drv-live-disk")]
pub(crate) fn boot_remove(path:&str)->Result<(),i64> {
    #[cfg(feature="drv-virtio-blk")]
    {
        if !root_test() || super::current_pid()!=0 || failed() {return Err(-abi::EACCES);}
        if !writes_allowed() {return Err(-abi::EROFS);}
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        let mut view=fs.authorized(sosofs::permissions::Identity{uid:0,gid:0,groups:&[]},0o077);
        match view.unlink_file(path) {
            Ok(())|Err(AuthorizationError::Filesystem(sosofs::FsError::NotFound))=>Ok(()),
            Err(e)=>Err(errno(e)),
        }
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=path;Err(-abi::ENOSYS)}
}

fn errno(e: AuthorizationError) -> i64 {
    match e {
        AuthorizationError::Denied => -abi::EACCES,
        AuthorizationError::InvalidPath => -abi::EINVAL,
        AuthorizationError::Filesystem(e) => super::syscall::fs_errno(e),
    }
}

/// Kernel-owned lease. Its last reference releases the mount-local registry
/// entry, including failed FD admission and deferred process-exit cleanup.
/// Never obtains PROCS while holding the volume lock.
pub struct ReadLease {
    owner: DescriptorOwner,
    credentials: Credentials,
    id: u64,
    mode: FileAccess,
    directory_path: Option<alloc::string::String>,
    scope: Scope,
    overlay_directory: bool,
    model: bool,
    /// On the encrypted root: `id` is an inode and nothing has to be closed.
    encrypted: bool,
    /// Inode this description holds a `flock` on; 0 if none.
    flock_ino: core::sync::atomic::AtomicU64,
}
/// Fresh value for each new lease: a lock never follows a delegation.
#[allow(clippy::declare_interior_mutable_const)]
const NO_FLOCK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Keeps v12 inodes apart from the other filesystems in the lock table.
const FLOCK_V12_BIT: u64 = 1 << 62;
/// Only the unconfined candidate sees this immutable virtual mount.
/// Do not lexically collapse a traversal through an unrelated directory.
/// Called only from the dedicated model fault path under PROCS. Never
/// resolve a pathname or consult the legacy VFS on a fault.
#[cfg(feature="v12-installed-root")]
pub(crate) fn read_model_mapping(ino:u64,offset:usize,out:&mut [u8])->Result<(),i64>{
    if !root_candidate() || failed() || ino<crate::fs::MODEL_INODE_BASE{return Err(-abi::EACCES);}
    if crate::fs::candidate_model_read(ino,offset,out)?!=out.len(){return Err(-abi::EIO);}
    Ok(())
}

fn model_route(path:&str,scope:Scope)->bool {
    scope.is_none() && cfg!(feature="v12-installed-root") && root_candidate()
        && path.starts_with('/') && path.split('/').find(|c|!c.is_empty() && *c!=".")==Some("models")
}
#[cfg(feature="v12-installed-root")]
fn model_lookup(path:&str)->Result<u64,i64>{
    if path.len()>4096 || path.as_bytes().contains(&0) {return Err(-abi::EINVAL);}
    // Resolve each component against the immutable index, rather than
    // lexically deleting a missing name or traversing through a file.
    let mut parts = path.split('/').filter(|c| !c.is_empty() && *c != ".");
    if parts.next() != Some("models") { return Err(-abi::EACCES); }
    let mut canonical = alloc::string::String::from("/models");
    let mut ino = crate::fs::candidate_model_lookup(&canonical)?;
    // Preserve dot components after the mount anchor for ENOTDIR.
    let mut inside = false;
    for component in path.split('/').filter(|c| !c.is_empty()) {
        if !inside {
            if component == "models" { inside = true; }
            continue;
        }
        if crate::fs::candidate_model_metadata(ino)?.1.file_type != sosofs::layout::FT_DIR {
            return Err(-abi::ENOTDIR);
        }
        match component {
            "." => continue,
            ".." => {
                // In-mount parent navigation is safe; escape into the real
                // root still requires an explicit absolute path.
                if canonical == "/models" { return Err(-abi::EACCES); }
                let parent = canonical.rfind('/').ok_or(-abi::EIO)?;
                canonical.truncate(parent);
            }
            name => { canonical.push('/'); canonical.push_str(name); }
        }
        ino = crate::fs::candidate_model_lookup(&canonical)?;
    }
    if path.ends_with('/') && crate::fs::candidate_model_metadata(ino)?.1.file_type != sosofs::layout::FT_DIR {
        return Err(-abi::ENOTDIR);
    }
    Ok(ino)
}
#[cfg(feature="v12-installed-root")]
fn open_model(path:&str,flags:u64,owner:DescriptorOwner,credentials:Credentials)->Result<Arc<ReadLease>,i64>{
    if owner.namespace!=0 {return Err(-abi::EACCES);}
    if flags!=abi::O_RDONLY && flags!=DIRECTORY_OPEN {return Err(-abi::EROFS);}
    let id=model_lookup(path)?;
    let (_,st,_)=crate::fs::candidate_model_metadata(id)?;
    let (mode,directory_path)=if st.file_type==sosofs::layout::FT_DIR {
        (FileAccess::Directory,Some(crate::fs::candidate_model_path(id)?))
    }else{
        if flags==DIRECTORY_OPEN {return Err(-abi::ENOTDIR);}
        (FileAccess::Read,None)
    };
    Ok(Arc::new(ReadLease{owner,credentials,id,mode,directory_path,scope:None,
        overlay_directory:false,model:true,encrypted:false,flock_ino:NO_FLOCK}))
}
impl ReadLease {
    /// Capture the immutable backing identity while the live lease is
    /// authorized. The mapping belongs to the address space, not the FD.
    pub(crate) fn model_mapping(&self,owner:DescriptorOwner,credentials:Credentials)
        ->Result<Option<(u64,u64)>,i64>{
        if !self.model {return Ok(None);}
        self.check_model(owner,credentials)?;
        let (ino,st,_)=self.metadata(owner,credentials)?;
        if st.file_type!=sosofs::layout::FT_FILE{return Err(-abi::EISDIR);}
        Ok(Some((ino,st.size.get())))
    }

    /// Nodo de `/models` que mantiene abierto, si es uno.
    pub(crate) fn model_id(&self)->Option<u64>{self.model.then_some(self.id)}

    fn check_model(&self,owner:DescriptorOwner,credentials:Credentials)->Result<(),i64>{
        if !self.model || owner!=self.owner || owner.namespace!=0 || credentials!=self.credentials
            || !root_candidate() || failed(){return Err(-abi::EACCES);}
        Ok(())
    }
}

impl ReadLease {
    pub(crate) fn read(&self, owner: DescriptorOwner, credentials: Credentials,
        offset: usize, out: &mut [u8]) -> Result<usize, i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {return self.encrypted_read(owner,credentials,offset,out);}
        #[cfg(feature="v12-installed-root")]
        if self.model {self.check_model(owner,credentials)?;return crate::fs::candidate_model_read(self.id,offset,out);}
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            fs.descriptor(owner, self.id, credentials.filesystem_identity())
                .map_err(errno)?.read_at(offset, out).map_err(errno)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, offset, out); Err(-abi::ENOSYS) }
    }
}
impl ReadLease {
    pub(crate) fn metadata(&self, owner: DescriptorOwner, credentials: Credentials)
        -> Result<(u64, sosofs::layout::InodeItem, sosofs::layout::InodePermissions), i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {return self.encrypted_metadata(owner,credentials);}
        #[cfg(feature="v12-installed-root")]
        if self.model {self.check_model(owner,credentials)?;return crate::fs::candidate_model_metadata(self.id);}
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            if self.overlay_directory {
                return fs.overlay_directory_metadata(owner,self.id,credentials.filesystem_identity()).map_err(errno);
            }
            fs.descriptor(owner, self.id, credentials.filesystem_identity())
                .map_err(errno)?.metadata().map_err(errno)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = credentials; Err(-abi::ENOSYS) }
    }
    pub(crate) fn snapshot(&self, owner: DescriptorOwner, credentials: Credentials,
        offset: usize, len: usize) -> Result<alloc::vec::Vec<u8>, i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        if len == 0 || len > 16 * 1024 * 1024 || offset.checked_add(len).is_none() {
            return Err(-abi::EINVAL);
        }
        let mut bytes = alloc::vec::Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| -abi::ENOMEM)?;
        bytes.resize(len, 0);
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {
            if self.encrypted_read(owner,credentials,offset,&mut bytes)?!=len {return Err(-abi::EINVAL);}
            return Ok(bytes);
        }
        #[cfg(feature="v12-installed-root")]
        if self.model {
            self.check_model(owner,credentials)?;
            if crate::fs::candidate_model_read(self.id,offset,&mut bytes)?!=len {return Err(-abi::EINVAL);}
            return Ok(bytes);
        }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            let mut file = fs.descriptor(owner, self.id, credentials.filesystem_identity()).map_err(errno)?;
            for (i, chunk) in bytes.chunks_mut(4096).enumerate() {
                if file.read_at(offset + i * 4096, chunk).map_err(errno)? != chunk.len() {
                    return Err(-abi::EINVAL);
                }
            }
            Ok(bytes)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = credentials; Err(-abi::ENOSYS) }
    }
}
impl ReadLease {
    pub(crate) fn append(&self, owner: DescriptorOwner, credentials: Credentials,
        data: &[u8], mtime: u64) -> Result<(usize, usize), i64> {
        if !writes_allowed() && !self.encrypted { return Err(-abi::EROFS); }
        if owner != self.owner || !matches!(self.mode, FileAccess::Write | FileAccess::ReadWriteAppend) {
            return Err(-abi::EACCES);
        }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {
            return Ok((data.len(),self.encrypted_write(owner,credentials,None,data,mtime)?));
        }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            let mut file = fs.descriptor(owner, self.id, credentials.filesystem_identity()).map_err(errno)?;
            // Each bounded append commits synchronously. Permission denial
            // and ENOSPC do not poison; a device write/flush error does.
            let (_, st, _) = file.metadata().map_err(errno)?;
            let end = usize::try_from(st.size.get()).ok()
                .and_then(|size| size.checked_add(data.len())).ok_or(-abi::EINVAL)?;
            if !data.is_empty() { file.append(data, mtime).map_err(errno)?; }
            Ok((data.len(), end))
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, data, mtime); Err(-abi::ENOSYS) }
    }
}

impl ReadLease {
    /// Key of this open file in the `flock` table, remembered until its last
    /// descriptor closes. Host files only: containers share image inodes, and
    /// one must not be able to block another through them.
    pub(crate) fn flock_key(&self, owner: DescriptorOwner, credentials: Credentials) -> Result<u64, i64> {
        if self.model || self.scope.is_some() || owner.namespace != 0 || self.directory() {
            return Err(-abi::EINVAL);
        }
        let key = self.metadata(owner, credentials)?.0 | FLOCK_V12_BIT;
        self.flock_ino.store(key, core::sync::atomic::Ordering::Release);
        Ok(key)
    }
    pub(crate) fn flock_held_key(&self) -> Option<u64> {
        Some(self.flock_ino.load(core::sync::atomic::Ordering::Acquire)).filter(|key| *key != 0)
    }
    pub(crate) fn readable(&self) -> bool { matches!(self.mode, FileAccess::Read | FileAccess::ReadWrite | FileAccess::ReadWriteAppend) }
    pub(crate) fn writable(&self) -> bool { matches!(self.mode, FileAccess::Write | FileAccess::WritePositioned | FileAccess::ReadWrite | FileAccess::ReadWriteAppend) }
    pub(crate) fn positioned(&self) -> bool { matches!(self.mode, FileAccess::WritePositioned | FileAccess::ReadWrite) }
    pub(crate) fn directory(&self) -> bool { self.mode == FileAccess::Directory }

    /// Publish the mounted models directory in both directory ABIs. The
    /// on-disk placeholder, if present, is shadowed by the synthetic inode.
    /// Without a placeholder insert a single ordinal after the Linux dots
    /// (or first for native getdents). No mutation of the writable root.
    #[cfg(all(feature="v12-installed-root", feature="drv-virtio-blk"))]
    fn root_models_page(&self, fs: &mut Volume, owner: DescriptorOwner,
        credentials: Credentials, skip: usize, max: usize, posix: bool)
        -> Result<Option<alloc::vec::Vec<(alloc::string::String, u64, u8)>>, i64> {
        if !root_candidate() || self.scope.is_some() || owner.namespace != 0
            || self.overlay_directory || self.directory_path.as_deref() != Some("/") {
            return Ok(None);
        }
        let synthetic = match crate::fs::candidate_model_lookup("/models") {
            Ok(ino) => ino,
            Err(e) if e == -abi::ENOENT => return Ok(None),
            Err(e) => return Err(e),
        };
        if max == 0 || max > 64 { return Err(-abi::EINVAL); }
        let identity = credentials.filesystem_identity();
        let (ino, _, _) = fs.descriptor(owner, self.id, identity)
            .map_err(errno)?.metadata().map_err(errno)?;
        if ino != sosofs::layout::ROOT_INODE { return Ok(None); }
        let mut file = fs.descriptor(owner, self.id, identity).map_err(errno)?;
        // A shadowed placeholder's own READ permission is irrelevant:
        // enumerate the root through the already authorized directory lease.
        let placeholder = file.directory_contains("models").map_err(errno)?;
        let prefix = if posix { 2 } else { 0 };
        let physical_skip = if !placeholder && skip > prefix { skip - 1 } else { skip };
        // Always call the ordinary listing first, even for a synthetic-only
        // page, so the lease and LIST_DIRECTORY permission are revalidated.
        let mut page = if posix {
            file.directory_page_posix("/", physical_skip, max)
        } else {
            file.directory_page(physical_skip, max)
        }.map_err(errno)?;
        if placeholder {
            for (name, ino, kind) in &mut page {
                if name == "models" {
                    *ino = synthetic;
                    *kind = sosofs::layout::FT_DIR;
                }
            }
        } else if skip <= prefix {
            let at = prefix - skip;
            if at < max && at <= page.len() {
                if page.len() == max { page.pop(); }
                page.try_reserve(1).map_err(|_| -abi::ENOMEM)?;
                page.insert(at, (alloc::string::String::from("models"),
                    synthetic, sosofs::layout::FT_DIR));
            }
        }
        Ok(Some(page))
    }

    pub(crate) fn directory_page(&self, owner: DescriptorOwner, credentials: Credentials,
        skip: usize, max: usize) -> Result<alloc::vec::Vec<(alloc::string::String, u64, u8)>, i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {return self.encrypted_page(owner,credentials,skip,max,false);}
        #[cfg(feature="v12-installed-root")]
        if self.model {self.check_model(owner,credentials)?;return crate::fs::candidate_model_page(self.id,skip,max,false);}
        if !self.directory() { return Err(-abi::ENOTDIR); }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            #[cfg(feature="v12-installed-root")]
            if let Some(page) = self.root_models_page(&mut fs, owner, credentials, skip, max, false)? {
                return Ok(page);
            }
            if self.overlay_directory {
                return fs.overlay_directory_page(owner,self.id,credentials.filesystem_identity(),skip,max,false).map_err(errno);
            }
            fs.descriptor(owner, self.id, credentials.filesystem_identity())
                .map_err(errno)?.directory_page(skip, max).map_err(errno)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, skip, max); Err(-abi::ENOSYS) }
    }

    pub(crate) fn directory_page_posix(&self, owner: DescriptorOwner, credentials: Credentials,
        skip: usize, max: usize) -> Result<alloc::vec::Vec<(alloc::string::String, u64, u8)>, i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {return self.encrypted_page(owner,credentials,skip,max,true);}
        #[cfg(feature="v12-installed-root")]
        if self.model {self.check_model(owner,credentials)?;return crate::fs::candidate_model_page(self.id,skip,max,true);}
        if !self.directory() { return Err(-abi::ENOTDIR); }
        let hint = self.directory_path.as_deref().ok_or(-abi::ENOTDIR)?;
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            #[cfg(feature="v12-installed-root")]
            if let Some(page) = self.root_models_page(&mut fs, owner, credentials, skip, max, true)? {
                return Ok(page);
            }
            if self.overlay_directory {
                return fs.overlay_directory_page(owner,self.id,credentials.filesystem_identity(),skip,max,true).map_err(errno);
            }
            fs.descriptor(owner, self.id, credentials.filesystem_identity())
                .map_err(errno)?.directory_page_posix(hint, skip, max).map_err(errno)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, hint, skip, max); Err(-abi::ENOSYS) }
    }

    pub(crate) fn write_at(&self, owner: DescriptorOwner, credentials: Credentials,
        offset: usize, data: &[u8], mtime: u64) -> Result<usize, i64> {
        if !writes_allowed() && !self.encrypted { return Err(-abi::EROFS); }
        if owner != self.owner || !self.positioned() {
            return Err(-abi::EACCES);
        }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {
            return self.encrypted_write(owner,credentials,Some(offset),data,mtime).map(|_|data.len());
        }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            fs.descriptor(owner, self.id, credentials.filesystem_identity())
                .map_err(errno)?.write_at(offset, data, mtime).map_err(errno)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, offset, data, mtime); Err(-abi::ENOSYS) }
    }

    pub(crate) fn truncate(&self, owner: DescriptorOwner, credentials: Credentials,
        len: u64, mtime: u64) -> Result<(), i64> {
        if !writes_allowed() && !self.encrypted { return Err(-abi::EROFS); }
        if owner != self.owner || !self.writable() {
            return Err(-abi::EACCES);
        }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {return self.encrypted_truncate(owner,credentials,len,mtime);}
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            fs.descriptor(owner, self.id, credentials.filesystem_identity())
                .map_err(errno)?.truncate(len, mtime).map_err(errno)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, len, mtime); Err(-abi::ENOSYS) }
    }

    /// The kernel invokes this only while building a child FD table under
    /// PROCS. Source and target are derived from live task state.
    pub(crate) fn delegate(&self, owner: DescriptorOwner, credentials: Credentials,
        target: DescriptorOwner, target_credentials: Credentials) -> Result<Arc<Self>, i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {return self.encrypted_delegate(owner,credentials,target,target_credentials);}
        #[cfg(feature="v12-installed-root")]
        if self.model {
            self.check_model(owner,credentials)?;
            if target.namespace!=0 {return Err(-abi::EACCES);}
            return Ok(Arc::new(Self{owner:target,credentials:target_credentials,id:self.id,
                mode:self.mode,directory_path:self.directory_path.clone(),scope:None,
                overlay_directory:false,model:true,encrypted:false,flock_ino:NO_FLOCK}));
        }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            let id = fs.delegate_descriptor(owner, self.id, credentials.filesystem_identity(),
                target, target_credentials.filesystem_identity()).map_err(errno)?;
            Ok(Arc::new(Self { owner: target, credentials: target_credentials, id,
                mode: self.mode, directory_path: self.directory_path.clone(), scope:self.scope,
                overlay_directory:self.overlay_directory,model:false,encrypted:false,flock_ino:NO_FLOCK }))
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, target, target_credentials); Err(-abi::ENOSYS) }
    }
    /// A host file open only for writing: what a container may receive as
    /// its stdout or stderr (Socker's log, a shell redirection).
    pub(crate) fn output_only(&self) -> bool {
        !self.model && self.scope.is_none() && self.owner.namespace == 0
            && matches!(self.mode, FileAccess::Write | FileAccess::WritePositioned)
    }
    /// The only lease that crosses into a container. The caller has checked
    /// ContainerAdmin; SosoFS checks the direction, the rights and the file.
    pub(crate) fn delegate_output(&self, owner: DescriptorOwner, credentials: Credentials,
        target: DescriptorOwner, target_credentials: Credentials) -> Result<Arc<Self>, i64> {
        if !containers_enabled() || owner != self.owner || !self.output_only() {
            return Err(-abi::EACCES);
        }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            let id = fs.delegate_output_descriptor(owner, self.id, credentials.filesystem_identity(),
                target, target_credentials.filesystem_identity()).map_err(errno)?;
            Ok(Arc::new(Self { owner: target, credentials: target_credentials, id,
                mode: self.mode, directory_path: None, scope: None,
                overlay_directory: false, model:false,encrypted:false,flock_ino:NO_FLOCK }))
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, target, target_credentials); Err(-abi::ENOSYS) }
    }
    pub(crate) fn sync(&self, owner: DescriptorOwner, credentials: Credentials) -> Result<(), i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {return self.encrypted_sync(owner,credentials);}
        #[cfg(feature="v12-installed-root")]
        if self.model {return self.check_model(owner,credentials);}
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            // All v12 mutations commit synchronously; acknowledge only a live
            // authorized descriptor on an unpoisoned mount.
            if self.overlay_directory {
                return fs.overlay_directory_metadata(owner,self.id,credentials.filesystem_identity()).map(|_|()).map_err(errno);
            }
            fs.descriptor(owner, self.id, credentials.filesystem_identity())
                .map_err(errno)?.validate().map_err(errno)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = credentials; Err(-abi::ENOSYS) }
    }
}

impl Drop for ReadLease {
    fn drop(&mut self) {
        if self.model || self.encrypted {return;}
        #[cfg(feature = "drv-virtio-blk")]
        if let Some(fs) = VOLUME.get() {
            let _ = fs.lock().close_descriptor(self.owner, self.id, self.credentials.filesystem_identity());
        }
    }
}

/// A relative path captures the actual directory identity at syscall
/// entry, not a string that a concurrent rename can retarget.
#[derive(Clone, Copy)]
pub(crate) enum PathRequest<'a> {
    Absolute(&'a str),
    Relative { ino: u64, hint: &'a str, tail: &'a str },
}
#[cfg(feature = "drv-virtio-blk")]
fn resolve_request(fs: &mut Volume, credentials: Credentials, request: PathRequest<'_>,scope:Scope)
    -> Result<alloc::string::String, i64> {
    match request {
        PathRequest::Absolute(path) => Ok(alloc::string::String::from(path)),
        PathRequest::Relative { ino, hint, tail } => {
            if tail.is_empty() || tail.starts_with('/') { return Err(-abi::EINVAL); }
            #[cfg(feature="v12-installed-root")]
            if model_route(hint,scope) {
                let base=crate::fs::candidate_model_path(ino)?;
                if base!=hint {return Err(-abi::EACCES);}
                return Ok(alloc::format!("{base}/{tail}"));
            }
            let identity=credentials.filesystem_identity();
            let base=if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
                fs.mounted_directory_path_for_inode(namespace,identity,ino,hint).map_err(errno)?
            } else {
                fs.authorized_scoped(identity,0o077,scope).map_err(errno)?
                    .directory_path_for_inode(ino,hint).map_err(errno)?
            };
            let joined = alloc::format!("{}/{}", base.trim_end_matches('/'), tail);
            if joined.len() > 4096 { return Err(-abi::ENAMETOOLONG); }
            Ok(joined)
        }
    }
}

pub(crate) const EXCLUSIVE_CREATE: u64 =
    abi::O_WRONLY | abi::O_APPEND | abi::O_CREAT | abi::O_EXCL;

/// Caller has revalidated kernel-owned identity and reserved FD capacity.
/// Lock order is PROCS -> VOLUME, as for existing v12 descriptor I/O;
/// never acquire PROCS from the volume or a lease destructor.
/// Open with possible creation or truncation, while the caller holds its
/// reserved descriptor slot. No legacy fallback and no mode downgrade.
pub(crate) fn open_mutating(path: AtPath<'_>, owner: DescriptorOwner, credentials: Credentials,
    flags: u64, requested: u16, scope: Scope, nofollow: bool) -> Result<Arc<ReadLease>, i64> {
    let mode = write_mode(flags)?;
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() {
        return encrypted::open_writable(path,mode,flags,requested,nofollow,owner,credentials,scope);
    }
    if !writes_allowed() || scope.is_some_and(|s| s.read_only()) { return Err(-abi::EROFS); }
    if scope.is_some() != (owner.namespace != 0) { return Err(-abi::EACCES); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        let path = resolve_at(&mut fs, owner, credentials, path, scope)?;
        if model_route(&path,scope) {return Err(-abi::EROFS);}
        if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
            if namespace!=owner.namespace {return Err(-abi::EACCES);}
            let id=fs.open_mounted_mutating_descriptor(owner,credentials.filesystem_identity(),
                &path,mode,flags&abi::O_CREAT!=0,flags&abi::O_EXCL!=0,
                flags&abi::O_TRUNC!=0,nofollow,requested,0o077,crate::time::wall_secs()).map_err(errno)?;
            return Ok(Arc::new(ReadLease{owner,credentials,id,mode,directory_path:None,
                scope,overlay_directory:false,model:false,encrypted:false,flock_ino:NO_FLOCK}));
        }
        // Exclusive creation already rejects any existing final entry with
        // EEXIST, including symlinks, without following it.
        if nofollow && flags & abi::O_EXCL == 0 {
            fs.authorized_scoped(credentials.filesystem_identity(),0o077,scope).map_err(errno)?
                .reject_final_symlink(&path, flags & abi::O_CREAT != 0).map_err(errno)?;
        }
        let id = fs.open_mutating_scoped_descriptor(owner, credentials.filesystem_identity(),
            &path, mode, flags & abi::O_CREAT != 0, flags & abi::O_EXCL != 0,
            flags & abi::O_TRUNC != 0, requested, 0o077, crate::time::wall_secs(), scope)
            .map_err(errno)?;
        Ok(Arc::new(ReadLease { owner, credentials, id, mode, directory_path: None, scope,overlay_directory:false,model:false,encrypted:false,flock_ino:NO_FLOCK }))
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, credentials, requested, mode, nofollow); Err(-abi::ENOSYS) }
}

fn write_mode(flags: u64) -> Result<FileAccess, i64> {
    let known = abi::O_WRONLY | abi::O_RDWR | abi::O_APPEND | abi::O_CREAT | abi::O_EXCL | abi::O_TRUNC;
    if flags & !known != 0 || flags & abi::O_EXCL != 0 && flags & abi::O_CREAT == 0 {
        return Err(-abi::EINVAL);
    }
    match (flags & (abi::O_WRONLY | abi::O_RDWR), flags & abi::O_APPEND != 0) {
        (abi::O_WRONLY, false) => Ok(FileAccess::WritePositioned),
        (abi::O_WRONLY, true) => Ok(FileAccess::Write),
        (abi::O_RDWR, false) => Ok(FileAccess::ReadWrite),
        (abi::O_RDWR, true) => Ok(FileAccess::ReadWriteAppend),
        _ => Err(-abi::EINVAL),
    }
}

pub(crate) const DIRECTORY_OPEN: u64 = 1 << 63; // internal kernel flag only

pub(crate) fn open_at(path: AtPath<'_>, flags: u64) -> Result<Arc<ReadLease>, i64> {
    open_at_options(path, flags, false)
}

pub(crate) fn open_at_options(path: AtPath<'_>, flags: u64, nofollow: bool) -> Result<Arc<ReadLease>, i64> {
    let (owner, credentials,scope) = super::current_v12_authority()?;
    let mode = if flags == abi::O_RDONLY || flags == DIRECTORY_OPEN {
        FileAccess::Read
    } else {
        if flags & (abi::O_CREAT | abi::O_EXCL | abi::O_TRUNC) != 0 { return Err(-abi::EINVAL); }
        let mode = write_mode(flags)?;
        #[cfg(feature="v12-encrypted-root")]
        if encrypted_root() {
            return encrypted::open_writable(path,mode,flags,0,nofollow,owner,credentials,scope);
        }
        if !writes_allowed() || scope.is_some_and(|s|s.read_only()) { return Err(-abi::EROFS); }
        mode
    };
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::open(path,flags,nofollow,owner,credentials,scope); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        let path = resolve_at(&mut fs, owner, credentials, path,scope)?;
        #[cfg(feature="v12-installed-root")]
        if model_route(&path,scope) {return open_model(&path,flags,owner,credentials);}
        if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
            if namespace!=owner.namespace {return Err(-abi::EACCES);}
            return open_overlay_locked(&mut fs,scope,&path,owner,credentials,mode,
                flags==DIRECTORY_OPEN,nofollow);
        }
        if nofollow {
            fs.authorized_scoped(credentials.filesystem_identity(),0o077,scope).map_err(errno)?
                .reject_final_symlink(&path, false).map_err(errno)?;
        }
        let mode = if mode == FileAccess::Read {
            let (_, st, _) = fs.authorized_scoped(credentials.filesystem_identity(), 0o077,scope).map_err(errno)?
                .path_metadata(&path, true).map_err(errno)?;
            if st.file_type == sosofs::layout::FT_DIR { FileAccess::Directory }
            else if flags == DIRECTORY_OPEN { return Err(-abi::ENOTDIR); }
            else { mode }
        } else { mode };
        open_locked(&mut fs, &path, owner, credentials, mode,scope)
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, credentials, mode, nofollow); Err(-abi::ENOSYS) }
}

#[cfg(feature = "drv-virtio-blk")]
fn open_overlay_locked(fs:&mut Volume,scope:Scope,path:&str,
    owner:DescriptorOwner,credentials:Credentials,mode:FileAccess,directory_only:bool,nofollow:bool)
    ->Result<Arc<ReadLease>,i64> {
    if fs.mount_namespace_for_root(scope).map_err(errno)?!=Some(owner.namespace) {return Err(-abi::EACCES);}
    let identity=credentials.filesystem_identity();
    if mode!=FileAccess::Read {
        let id=fs.open_mounted_mutating_descriptor(owner,identity,path,mode,
            false,false,false,nofollow,0,0o077,crate::time::wall_secs()).map_err(errno)?;
        return Ok(Arc::new(ReadLease{owner,credentials,id,mode,directory_path:None,
            scope,overlay_directory:false,model:false,encrypted:false,flock_ino:NO_FLOCK}));
    }
    let (_,st,_)=fs.mounted_path_metadata(owner.namespace,identity,path,!nofollow).map_err(errno)?;
    if nofollow && st.file_type==sosofs::layout::FT_SYMLINK {return Err(-40);}
    if st.file_type==sosofs::layout::FT_DIR {
        let canonical=fs.canonical_overlay_mount_path(owner.namespace,identity,path,!nofollow,false).map_err(errno)?;
        let id=fs.open_overlay_directory_descriptor(owner,identity,path,nofollow).map_err(errno)?;
        return Ok(Arc::new(ReadLease{owner,credentials,id,mode:FileAccess::Directory,
            directory_path:Some(canonical),scope,overlay_directory:true,model:false,encrypted:false,flock_ino:NO_FLOCK}));
    }
    if directory_only {return Err(-abi::ENOTDIR);}
    let id=fs.open_mounted_read_descriptor(owner,identity,path,!nofollow).map_err(errno)?;
    Ok(Arc::new(ReadLease{owner,credentials,id,mode:FileAccess::Read,directory_path:None,
        scope,overlay_directory:false,model:false,encrypted:false,flock_ino:NO_FLOCK}))
}

#[cfg(feature = "drv-virtio-blk")]
fn open_locked(fs: &mut Volume, path: &str, owner: DescriptorOwner, credentials: Credentials,
    mode: FileAccess,scope:Scope) -> Result<Arc<ReadLease>, i64> {
    let identity = credentials.filesystem_identity();
    let directory_path = if mode == FileAccess::Directory {
        Some(fs.authorized_scoped(identity, 0o077,scope).map_err(errno)?.directory_path(path).map_err(errno)?)
    } else { None };
    let id = fs.open_scoped_descriptor(owner, identity, path, mode,scope).map_err(errno)?;
    Ok(Arc::new(ReadLease { owner, credentials, id, mode, directory_path,scope,overlay_directory:false,model:false,encrypted:false,flock_ino:NO_FLOCK }))
}

impl ReadLease {
    #[cfg(feature = "drv-virtio-blk")]
    fn relative_locked(&self, fs: &mut Volume, owner: DescriptorOwner, credentials: Credentials,
        relative: &str) -> Result<alloc::string::String, i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        if relative.is_empty() || relative.starts_with('/') || relative.len() > 4096 {
            return Err(-abi::EINVAL);
        }
        let base = self.directory_path.as_deref().ok_or(-abi::ENOTDIR)?;
        #[cfg(feature="v12-installed-root")]
        if self.model {
            self.check_model(owner,credentials)?;
            let joined=alloc::format!("{base}/{relative}");
            // Check traversal even when the caller intends a mutation.
            // Every resolved path remains inside /models; mutation routing
            // still rejects it, including paths involving in-mount '..'.
            if relative.split('/').any(|p| p == "..") { model_lookup(&joined)?; }
            return Ok(joined);
        }
        let identity = credentials.filesystem_identity();
        if self.overlay_directory {
            return fs.overlay_directory_relative(owner,self.id,identity,relative).map_err(errno);
        }
        let (anchor, _, _) = fs.descriptor(owner, self.id, identity)
            .map_err(errno)?.metadata().map_err(errno)?;
        let base = fs.authorized_scoped(identity, 0o077,self.scope).map_err(errno)?
            .directory_path_for_inode(anchor, base).map_err(errno)?;
        let path = alloc::format!("{}/{}", base.trim_end_matches('/'), relative);
        if path.len() > 4096 { return Err(-abi::ENAMETOOLONG); }
        Ok(path)
    }

    /// Open relative to the original inode, even after rename.
    /// A removed anchor or one outside the permitted tree fails closed.
    pub(crate) fn open_relative(&self, owner: DescriptorOwner, credentials: Credentials,
        relative: &str, directory_only: bool) -> Result<Arc<ReadLease>, i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        if relative.is_empty() || relative.starts_with('/') || relative.len() > 4096 { return Err(-abi::EINVAL); }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {
            return encrypted::open(AtPath::DirFd(self,relative),
                if directory_only{DIRECTORY_OPEN}else{abi::O_RDONLY},false,owner,credentials,self.scope);
        }
        let base = self.directory_path.as_deref().ok_or(-abi::ENOTDIR)?;
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            let identity = credentials.filesystem_identity();
            let path = self.relative_locked(&mut fs, owner, credentials, relative)?;
            #[cfg(feature="v12-installed-root")]
            if model_route(&path,self.scope) {
                return open_model(&path,if directory_only{DIRECTORY_OPEN}else{abi::O_RDONLY},owner,credentials);
            }
            let scope=self.scope;
            if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
                if namespace!=owner.namespace {return Err(-abi::EACCES);}
                return open_overlay_locked(&mut fs,scope,&path,owner,credentials,FileAccess::Read,
                    directory_only,false);
            }
            let (_, st, _) = fs.authorized_scoped(identity, 0o077,scope).map_err(errno)?.path_metadata(&path, true).map_err(errno)?;
            let mode = if st.file_type == sosofs::layout::FT_DIR { FileAccess::Directory }
                else if directory_only { return Err(-abi::ENOTDIR); }
                else { FileAccess::Read };
            open_locked(&mut fs, &path, owner, credentials, mode,scope)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, base, directory_only); Err(-abi::ENOSYS) }
    }
}



/// Eager executable/DSO snapshot; caller supplies only kernel-derived
/// credentials, after enforcing the host-only execution boundary.
pub(crate) fn load_executable(path: &str, credentials: Credentials,scope:Scope) -> Result<alloc::vec::Vec<u8>, i64> {
    load_executable_request(PathRequest::Absolute(path), credentials,scope)
}
pub(crate) fn load_executable_request(path: PathRequest<'_>, credentials: Credentials,scope:Scope) -> Result<alloc::vec::Vec<u8>, i64> {
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::load(path,credentials,scope); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        let path = resolve_request(&mut fs, credentials, path,scope)?;
        if model_route(&path,scope) {return Err(-abi::EACCES);}
        let identity=credentials.filesystem_identity();
        if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
            return fs.mounted_load_executable(namespace,identity,&path).map_err(errno);
        }
        fs.authorized_scoped(identity,0o777,scope).map_err(errno)?
            .load_executable(&path).map_err(errno)
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, credentials); Err(-abi::ENOSYS) }
}

/// Resolve a bare executable name within the authenticated namespace.
/// Relative/empty PATH entries use the inherited directory inode under the
/// same volume lock. A new namespace starts at its own virtual root.
pub(crate) fn load_executable_on_path(name: &str, env: &str, credentials: Credentials, scope: Scope,
    cwd: Option<(u64, &str)>)
    -> Result<alloc::vec::Vec<u8>, i64> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." || name.as_bytes().contains(&0) {
        return Err(-abi::EINVAL);
    }
    let search = env.lines().find_map(|line| line.strip_prefix("PATH=")).unwrap_or("/bin:/sbin");
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::load_on_path(name,search,credentials,scope,cwd); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        let identity=credentials.filesystem_identity();
        let namespace=fs.mount_namespace_for_root(scope).map_err(errno)?;
        let mut denied = false;
        for (index, dir) in search.split(':').enumerate() {
            if index >= 64 { return Err(-abi::EINVAL); }
            let candidate = if dir.starts_with('/') {
                alloc::format!("{}/{}", dir.trim_end_matches('/'), name)
            } else {
                // Do not normalize '..' lexically: scoped lookup must check
                // each traversed directory and clamp traversal at its root.
                let base = match cwd {
                    #[cfg(feature="v12-installed-root")]
                    Some((ino,hint)) if model_route(hint,scope)=>{
                        let path=crate::fs::candidate_model_path(ino)?;
                        if path!=hint{return Err(-abi::EACCES);}
                        path
                    },
                    Some((ino,hint))=>match namespace {
                        Some(n)=>fs.mounted_directory_path_for_inode(n,identity,ino,hint).map_err(errno)?,
                        None=>fs.authorized_scoped(identity,0o777,scope).map_err(errno)?
                            .directory_path_for_inode(ino,hint).map_err(errno)?,
                    },
                    None => alloc::string::String::from("/"),
                };
                if dir.is_empty() {
                    alloc::format!("{}/{}", base.trim_end_matches('/'), name)
                } else {
                    alloc::format!("{}/{}/{}", base.trim_end_matches('/'), dir.trim_end_matches('/'), name)
                }
            };
            if candidate.len() > 4096 { return Err(-abi::ENAMETOOLONG); }
            if model_route(&candidate,scope) {denied=true;continue;}
            let result=match namespace {
                Some(n)=>fs.mounted_load_executable(n,identity,&candidate),
                None=>fs.authorized_scoped(identity,0o777,scope).map_err(errno)?
                    .load_executable(&candidate),
            };
            match result.map_err(errno) {
                Ok(data) => return Ok(data),
                Err(e) if e == -abi::ENOENT || e == -abi::ENOTDIR => {},
                Err(e) if e == -abi::EACCES => denied = true,
                Err(e) => return Err(e),
            }
        }
        Err(if denied { -abi::EACCES } else { -abi::ENOENT })
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (search, credentials, scope, cwd); Err(-abi::ENOSYS) }
}

/// Root selection is allowed only on the primary v12 volume. The caller
/// must have ContainerAdmin and must reject unsupported overlay/mount policy.
pub(crate) fn admit_namespace(path:&str,credentials:Credentials,read_only:bool,quota_bytes:u64)
    -> Result<(NamespaceRoot,alloc::string::String),i64> {
    if !root_test() || !credentials.allows(0,super::Capability::ContainerAdmin) {return Err(-abi::EACCES);}
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() {return Err(-abi::EIO);}
        fs.namespace_root_with_quota(credentials.filesystem_identity(),path,read_only,quota_bytes).map_err(errno)
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    {let _=(path,read_only,quota_bytes);Err(-abi::ENOSYS)}
}

/// Caller holds PROCS through process publication. Directory moves and
/// removals use the same lock order, so the checked topology stays valid.
pub(crate) fn validate_namespace_admission(scope: NamespaceRoot, canonical: &str,
    credentials: Credentials, quota_bytes: u64, roots: &[NamespaceRoot]) -> Result<(), i64> {
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        // The earlier name may have been renamed or replaced while the
        // ELF was loaded. Check both the canonical spelling and inode.
        let (current, name) = fs.namespace_root_with_quota(credentials.filesystem_identity(),
            canonical, scope.read_only(), quota_bytes).map_err(errno)?;
        if current != scope || name != canonical { return Err(-abi::EAGAIN); }
        // Single-root namespaces retain exclusive reservations even
        // when their descriptor scope is read-only. Future overlay
        // admission may use the explicit shared-lower role instead.
        use sosofs::permissions::RootReservation;
        let candidate=RootReservation::exclusive(scope);
        fs.reservation_conflicts(candidate,candidate).map_err(errno)?;
        for root in roots {
            if fs.reservation_conflicts(candidate,RootReservation::exclusive(*root)).map_err(errno)? {
                return Err(-abi::EBUSY);
            }
        }
        for live in fs.live_overlay_reservations().map_err(errno)? {
            if fs.reservation_conflicts(candidate,live).map_err(errno)? {return Err(-abi::EBUSY);}
        }
        Ok(())
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (scope, canonical, credentials, quota_bytes, roots); Err(-abi::ENOSYS) }
}

/// Prepare overlay admission without exposing a live namespace. The
/// spawn path must complete all ELF/cwd/FD checks before publication.
pub(crate) fn prepare_overlay_namespace(upper:&str,lowers:&[&str],credentials:Credentials,quota:u64)
    ->Result<sosofs::permissions::OverlayRoots,i64> {
    if !root_test() || !writes_allowed() || !credentials.allows(0,super::Capability::ContainerAdmin) {
        return Err(-abi::EACCES);
    }
    #[cfg(feature="drv-virtio-blk")]
    {
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed(){return Err(-abi::EIO);}
        fs.prepare_overlay_roots(credentials.filesystem_identity(),upper,lowers,quota).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=(upper,lowers,quota);Err(-abi::ENOSYS)}
}

/// Snapshot-bound spawn candidate: ELF, DSOs and cwd must be obtained
/// at the same committed generation, or the whole task must be retried.
pub(crate) fn prepare_overlay_spawn(upper:&str,lowers:&[&str],credentials:Credentials,quota:u64)
    ->Result<sosofs::migration::PreparedOverlay,i64> {
    if !root_test() || !writes_allowed() || !credentials.allows(0,super::Capability::ContainerAdmin) {
        return Err(-abi::EACCES);
    }
    #[cfg(feature="drv-virtio-blk")]
    {
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed(){return Err(-abi::EIO);}
        fs.prepare_overlay_spawn(credentials.filesystem_identity(),upper,lowers,quota).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=(upper,lowers,quota);Err(-abi::ENOSYS)}
}

/// Trusted mount configuration for a new process. No userspace ABI or
/// production activation is implied by preparing this candidate.
/// Experimental root-block extension: v12_mount=DEST|UPPER|LOWER[|LOWER...].
/// All physical paths are revalidated by SosoFS, not the legacy VFS.
pub(crate) const MOUNT_SPEC_PREFIX:&str="v12_mount=";
pub(crate) const STORAGE_SPEC_PREFIX:&str="v12_storage=";
type StorageLimits=(Option<u64>,Option<u64>,Option<u64>,Option<u64>);
pub(crate) fn parse_storage_spec(spec:&str)->Result<StorageLimits,i64> {
    let spec=spec.strip_prefix(STORAGE_SPEC_PREFIX).ok_or(-abi::EINVAL)?;
    let fields:alloc::vec::Vec<&str>=spec.split('|').collect();
    if !(2..=4).contains(&fields.len()) {return Err(-abi::EINVAL);}
    let mut limits=[None;4];
    for (i,v) in fields.iter().enumerate() {
        if *v=="-" {continue;}
        if v.is_empty() || !v.bytes().all(|b|b.is_ascii_digit()) {return Err(-abi::EINVAL);}
        limits[i]=Some(v.parse::<u64>().map_err(|_|-abi::EINVAL)?);
    }
    if limits.iter().all(Option::is_none) {return Err(-abi::EINVAL);}
    Ok((limits[0],limits[1],limits[2],limits[3]))
}
pub(crate) fn valid_mount_spec(spec:&str)->bool {
    let Some(spec)=spec.strip_prefix(MOUNT_SPEC_PREFIX) else{return false;};
    let fields:alloc::vec::Vec<&str>=spec.split('|').collect();
    if fields.len()<3 || fields.len()>10 {return false;}
    fields.iter().all(|p|p.starts_with('/') && *p!="/" && p.len()<=4096 &&
        p[1..].split('/').all(|c|!c.is_empty() && c!="." && c!=".." &&
            !c.contains(['\0','\r','\n','\t'])))
}
pub(crate) fn prepare_configured_overlay_spawn(upper:&str,lowers:&[&str],specs:&[&str],
    volumes:&[super::path::Montaje],credentials:Credentials,quota:u64,storage:Option<StorageLimits>)->Result<sosofs::migration::PreparedOverlay,i64> {
    if !containers_enabled() || !credentials.allows(0,super::Capability::ContainerAdmin) {
        return Err(-abi::EACCES);
    }
    // Exclusive layers receive fixed slices of the logical quota; volumes are
    // outside it, as on v11. Physical limits cannot tell a shared volume apart.
    if volumes.iter().any(|m|m._export.is_some() || (storage.is_some() && !m.solo_lectura)) {return Err(-abi::ENOSYS);}
    #[cfg(feature="drv-virtio-blk")]
    {
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed(){return Err(-abi::EIO);}
        let id=credentials.filesystem_identity();
        // Without an image the root is the container's own writable tree.
        let root=if lowers.is_empty() {fs.prepare_direct_mount(id,upper,quota)}
            else {fs.prepare_overlay_roots(id,upper,lowers,quota)}.map_err(errno)?;
        let mut table=sosofs::permissions::OverlayMountTable::new(root);
        for spec in specs {
            if !valid_mount_spec(spec){return Err(-abi::EINVAL);}
            let fields:alloc::vec::Vec<&str>=spec[MOUNT_SPEC_PREFIX.len()..].split('|').collect();
            let topology=fs.prepare_overlay_roots(id,fields[1],&fields[2..],0).map_err(errno)?;
            table.add(fields[0],topology).map_err(errno)?;
        }
        for volume in volumes {
            // Several containers may use one volume at once, as in Compose;
            // read-only is a property of each mount, not of the data.
            let topology=if volume.fichero {fs.prepare_file_mount(id,&volume.origen)}
                else {fs.prepare_shared_volume(id,&volume.origen,volume.solo_lectura)}.map_err(errno)?;
            table.add(&volume.destino,topology).map_err(errno)?;
        }
        if quota!=0 {table.partition_logical_quota(quota).map_err(errno)?;}
        if let Some((blocks,items,temporary,leaves))=storage {
            if let Some(limit)=blocks {table.set_physical_data_limit(limit).map_err(errno)?;}
            if let Some(limit)=items {table.set_metadata_item_limit(limit).map_err(errno)?;}
            if let Some(limit)=temporary {table.set_transaction_block_limit(limit);}
            if let Some(limit)=leaves {table.set_metadata_leaf_limit(limit).map_err(errno)?;}
        }
        fs.prepare_mounted_spawn(id,table).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=(upper,lowers,specs,volumes);Err(-abi::ENOSYS)}
}

pub(crate) fn prepare_mounted_spawn(table:sosofs::permissions::OverlayMountTable,credentials:Credentials)
    ->Result<sosofs::migration::PreparedOverlay,i64> {
    if !containers_enabled() || !credentials.allows(0,super::Capability::ContainerAdmin) {
        return Err(-abi::EACCES);
    }
    #[cfg(feature="drv-virtio-blk")]
    {
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed(){return Err(-abi::EIO);}
        fs.prepare_mounted_spawn(credentials.filesystem_identity(),table).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=table;Err(-abi::ENOSYS)}
}

pub(crate) fn prepared_overlay_executable(candidate:&sosofs::migration::PreparedOverlay,
    credentials:Credentials,path:&str)->Result<alloc::vec::Vec<u8>,i64> {
    #[cfg(feature="drv-virtio-blk")]
    {
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed(){return Err(-abi::EIO);}
        if !fs.overlay_spawn_current(candidate).map_err(errno)? {return Err(-abi::EAGAIN);}
        fs.prepared_overlay_executable(candidate,credentials.filesystem_identity(),path).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=(candidate,credentials,path);Err(-abi::ENOSYS)}
}

pub(crate) fn prepared_overlay_on_path(candidate:&sosofs::migration::PreparedOverlay,
    credentials:Credentials,name:&str,env:&str)->Result<alloc::vec::Vec<u8>,i64> {
    if name.is_empty() || name.contains('/') || matches!(name,"."|"..") {return Err(-abi::EINVAL);}
    let search=env.lines().find_map(|line|line.strip_prefix("PATH=")).unwrap_or("/bin:/sbin");
    let mut denied=false;
    for (index,dir) in search.split(':').enumerate() {
        if index>=64 {return Err(-abi::EINVAL);}
        // New overlay always starts at its own root. A relative PATH
        // entry is not resolved against the host's current directory.
        let path=alloc::format!("/{}/{}",dir.trim_matches('/'),name);
        if path.len()>4096 {return Err(-abi::ENAMETOOLONG);}
        match prepared_overlay_executable(candidate,credentials,&path) {
            Ok(data)=>return Ok(data),
            Err(e) if e == -abi::ENOENT || e == -abi::ENOTDIR=>{},
            Err(e) if e == -abi::EACCES=>denied=true,
            Err(e)=>return Err(e),
        }
    }
    Err(if denied{-abi::EACCES}else{-abi::ENOENT})
}

pub(crate) fn prepared_overlay_directory(candidate:&sosofs::migration::PreparedOverlay,
    credentials:Credentials,path:&str)->Result<(u64,alloc::string::String),i64> {
    #[cfg(feature="drv-virtio-blk")]
    {
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed(){return Err(-abi::EIO);}
        if !fs.overlay_spawn_current(candidate).map_err(errno)? {return Err(-abi::EAGAIN);}
        fs.prepared_overlay_directory(candidate,credentials.filesystem_identity(),path).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=(candidate,credentials,path);Err(-abi::ENOSYS)}
}

/// Call with PROCS held, only after all fallible task setup. A stale
/// generation never publishes guards or a runnable process.
pub(crate) fn publish_overlay_spawn(namespace:u64,candidate:sosofs::migration::PreparedOverlay,
    credentials:Credentials,exclusive_roots:&[NamespaceRoot])->Result<(),i64> {
    if !root_test() || !writes_allowed() || !credentials.allows(0,super::Capability::ContainerAdmin) {
        return Err(-abi::EACCES);
    }
    #[cfg(feature="drv-virtio-blk")]
    {
        use sosofs::permissions::RootReservation;
        let mut external=alloc::vec::Vec::new();
        external.try_reserve_exact(exclusive_roots.len()).map_err(|_|-abi::ENOMEM)?;
        external.extend(exclusive_roots.iter().copied().map(RootReservation::exclusive));
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed(){return Err(-abi::EIO);}
        if !fs.publish_overlay_spawn(namespace,credentials.filesystem_identity(),candidate,&external)
            .map_err(errno)? {return Err(-abi::EAGAIN);}
        Ok(())
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=(namespace,candidate,exclusive_roots);Err(-abi::ENOSYS)}
}

/// The future spawn publisher must hold PROCS through this call and
/// insertion of the process. Do not call for a partially built task.
pub(crate) fn publish_overlay_namespace(namespace:u64,topology:sosofs::permissions::OverlayRoots,
    credentials:Credentials,exclusive_roots:&[NamespaceRoot])->Result<(),i64> {
    if !root_test() || !writes_allowed() || !credentials.allows(0,super::Capability::ContainerAdmin) {
        return Err(-abi::EACCES);
    }
    #[cfg(feature="drv-virtio-blk")]
    {
        use sosofs::permissions::RootReservation;
        let mut external=alloc::vec::Vec::new();
        external.try_reserve_exact(exclusive_roots.len()).map_err(|_|-abi::ENOMEM)?;
        external.extend(exclusive_roots.iter().copied().map(RootReservation::exclusive));
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed(){return Err(-abi::EIO);}
        fs.admit_overlay_namespace(namespace,credentials.filesystem_identity(),topology,&external).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=(namespace,topology,exclusive_roots);Err(-abi::ENOSYS)}
}

/// Invoke only after the last live process in the namespace is gone.
/// Existing leases retain its image guards until their last close.
pub(crate) fn retire_overlay_namespace(namespace:u64)->Result<(),i64> {
    #[cfg(feature="drv-virtio-blk")]
    {
        let mut fs=VOLUME.get().ok_or(-abi::EIO)?.lock();
        fs.retire_overlay_namespace(namespace).map_err(errno)
    }
    #[cfg(not(feature="drv-virtio-blk"))]
    {let _=namespace;Err(-abi::ENOSYS)}
}

fn external_path(inner: alloc::string::String) -> alloc::string::String {
    if root_test() { inner }
    else if inner == "/" { alloc::string::String::from(PREFIX) }
    else { alloc::format!("{PREFIX}{inner}") }
}

/// Resolve and capture the stable inode under the same volume lock.
pub(crate) fn directory_path(path: PathRequest<'_>) -> Result<(u64, alloc::string::String), i64> {
    let (owner, credentials,scope) = super::current_v12_authority()?;
    directory_path_as(path,credentials,scope)
}
pub(crate) fn directory_path_as(path: PathRequest<'_>, credentials: Credentials,scope:Scope)
    -> Result<(u64,alloc::string::String),i64> {
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::directory_path(path,credentials,scope); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        let path = resolve_request(&mut fs, credentials, path,scope)?;
        #[cfg(feature="v12-installed-root")]
        if model_route(&path,scope) {
            let ino=model_lookup(&path)?;
            return Ok((ino,crate::fs::candidate_model_path(ino)?));
        }
        let identity=credentials.filesystem_identity();
        let (ino,inner)=if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
            fs.mounted_directory_identity(namespace,identity,&path).map_err(errno)?
        }else{
            fs.authorized_scoped(identity,0o077,scope).map_err(errno)?
                .directory_identity(&path).map_err(errno)?
        };
        Ok((ino, external_path(inner)))
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, credentials); Err(-abi::ENOSYS) }
}

pub(crate) fn cwd_path(ino: u64, hint: &str) -> Result<alloc::string::String, i64> {
    let (owner, credentials,scope) = super::current_v12_authority()?;
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::cwd_path(ino,hint,credentials,scope); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        #[cfg(feature="v12-installed-root")]
        if model_route(hint,scope) {
            let path=crate::fs::candidate_model_path(ino)?;
            if path!=hint{return Err(-abi::EACCES);}
            return Ok(path);
        }
        let identity=credentials.filesystem_identity();
        let inner=if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
            fs.mounted_directory_path_for_inode(namespace,identity,ino,hint).map_err(errno)?
        }else{
            fs.authorized_scoped(identity,0o077,scope).map_err(errno)?
                .directory_path_for_inode(ino,hint).map_err(errno)?
        };
        Ok(external_path(inner))
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (ino, hint, credentials); Err(-abi::ENOSYS) }
}

impl ReadLease {
    pub(crate) fn chdir(&self, owner: DescriptorOwner, credentials: Credentials)
        -> Result<(u64, alloc::string::String), i64> {
        if owner != self.owner || !self.directory() {
            return Err(-abi::EACCES);
        }
        #[cfg(feature="v12-encrypted-root")]
        if self.encrypted {return self.encrypted_chdir(owner,credentials);}
        #[cfg(feature="v12-installed-root")]
        if self.model {self.check_model(owner,credentials)?;return Ok((self.id,crate::fs::candidate_model_path(self.id)?));}
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            let identity = credentials.filesystem_identity();
            if self.overlay_directory {
                let (ino,_,_)=fs.overlay_directory_metadata(owner,self.id,identity).map_err(errno)?;
                let inner=fs.mounted_directory_path_for_inode(owner.namespace,identity,ino,
                    self.directory_path.as_deref().ok_or(-abi::ENOTDIR)?).map_err(errno)?;
                return Ok((ino,external_path(inner)));
            }
            let (ino, _, _) = fs.descriptor(owner, self.id, identity)
                .map_err(errno)?.metadata().map_err(errno)?;
            let hint = self.directory_path.as_deref().ok_or(-abi::ENOTDIR)?;
            let inner = fs.authorized_scoped(identity, 0o077,self.scope).map_err(errno)?.directory_path_for_inode(ino, hint).map_err(errno)?;
            Ok((ino, external_path(inner)))
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = credentials; Err(-abi::ENOSYS) }
    }
}

pub(crate) fn access_at(path: AtPath<'_>, mode: u64) -> Result<u64, i64> {
    if mode & !7 != 0 { return Err(-abi::EINVAL); }
    let (owner, credentials, scope) = super::current_v12_authority()?;
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::access(path,mode,owner,credentials,scope); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        let path = resolve_at(&mut fs, owner, credentials, path, scope)?;
        #[cfg(feature="v12-installed-root")]
        if model_route(&path,scope) {
            let (_,st,_)=crate::fs::candidate_model_metadata(model_lookup(&path)?)?;
            if mode&2!=0{return Err(-abi::EROFS);}
            if mode&1!=0 && st.file_type!=sosofs::layout::FT_DIR{return Err(-abi::EACCES);}
            return Ok(0);
        }
        let identity=credentials.filesystem_identity();
        if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
            if namespace!=owner.namespace {return Err(-abi::EACCES);}
            if mode&2!=0 && !writes_allowed() {
                fs.mounted_check_access(namespace,identity,&path,0).map_err(errno)?;
                return Err(-abi::EROFS);
            }
            fs.mounted_check_access(namespace,identity,&path,mode as u8).map_err(errno)?;
            return Ok(0);
        }
        let mut view = fs.authorized_scoped(identity, 0o077, scope).map_err(errno)?;
        // Resolve even on RO mounts before reporting that write is prohibited.
        if mode & 2 != 0 && (!writes_allowed() || scope.is_some_and(|s| s.read_only())) {
            view.check_access(&path, 0).map_err(errno)?;
            return Err(-abi::EROFS);
        }
        view.check_access(&path, mode as u8).map_err(errno)?;
        Ok(0)
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, owner, credentials, scope); Err(-abi::ENOSYS) }
}

pub(crate) fn path_metadata(path: PathRequest<'_>, follow: bool) -> Result<(u64, sosofs::layout::InodeItem, sosofs::layout::InodePermissions), i64> {
    path_metadata_at(AtPath::Request(path), follow)
}
pub(crate) fn path_metadata_at(path: AtPath<'_>, follow: bool)
    -> Result<(u64, sosofs::layout::InodeItem, sosofs::layout::InodePermissions), i64> {
    let (owner, credentials,scope) = super::current_v12_authority()?;
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::path_metadata(path,follow,owner,credentials,scope); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        let path = resolve_at(&mut fs, owner, credentials, path,scope)?;
        #[cfg(feature="v12-installed-root")]
        if model_route(&path,scope) {
            return crate::fs::candidate_model_metadata(model_lookup(&path)?);
        }
        let identity=credentials.filesystem_identity();
        if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
            if namespace!=owner.namespace {return Err(-abi::EACCES);}
            return fs.mounted_path_metadata(namespace,identity,&path,follow).map_err(errno);
        }
        fs.authorized_scoped(identity,0o077,scope).map_err(errno)?.path_metadata(&path,follow).map_err(errno)
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, follow, credentials); Err(-abi::ENOSYS) }
}
pub(crate) fn readlink(path: PathRequest<'_>) -> Result<alloc::string::String, i64> {
    readlink_at(AtPath::Request(path))
}
pub(crate) fn readlink_at(path: AtPath<'_>) -> Result<alloc::string::String, i64> {
    let (owner, credentials,scope) = super::current_v12_authority()?;
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::readlink(path,owner,credentials,scope); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        let path = resolve_at(&mut fs, owner, credentials, path,scope)?;
        #[cfg(feature="v12-installed-root")]
        if model_route(&path,scope) {
            model_lookup(&path)?;
            return Err(-abi::EINVAL);
        }
        let identity=credentials.filesystem_identity();
        if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
            if namespace!=owner.namespace {return Err(-abi::EACCES);}
            return fs.mounted_readlink(namespace,identity,&path).map_err(errno);
        }
        fs.authorized_scoped(identity,0o077,scope).map_err(errno)?.readlink(&path).map_err(errno)
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, credentials); Err(-abi::ENOSYS) }
}

pub(crate) enum PathMutation<'a> {
    Mkdir(&'a str, u16),
    RemoveEntry(&'a str),
    Unlink(&'a str),
    Rmdir(&'a str),
    Chmod(&'a str, u16),
    Utime(&'a str, u64),
    Chown(&'a str, Option<u32>, Option<u32>),
    ChownAdmin(&'a str, Option<u32>, Option<u32>),
    Rename(&'a str, &'a str),
    Link(&'a str, &'a str),
    Symlink(&'a str, &'a str),
    Truncate(&'a str, u64),
}
pub(crate) fn mutate_path(path: PathRequest<'_>,
    op: impl for<'a> FnOnce(&'a str) -> PathMutation<'a>) -> Result<u64, i64> {
    super::with_current_v12_roots(|owner, credentials, scope, roots| {
        #[cfg(feature="v12-encrypted-root")]
        if encrypted_root() { return encrypted::mutate(AtPath::Request(path),op,owner,credentials,scope); }
        if !writes_allowed() || scope.is_some_and(|s|s.read_only()) { return Err(-abi::EROFS); }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            let path = resolve_request(&mut fs, credentials, path,scope)?;
            mutate_locked(&mut fs, owner,credentials,scope, op(&path),roots)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (path, op, credentials, roots); Err(-abi::ENOSYS) }
    })
}

pub(crate) fn symlink_request(path: PathRequest<'_>, target: &str) -> Result<u64,i64> {
    symlink_request_at(AtPath::Request(path), target)
}
pub(crate) fn symlink_request_at(path: AtPath<'_>, target: &str) -> Result<u64,i64> {
    let (owner, credentials,scope) = super::current_v12_authority()?;
    #[cfg(feature="v12-encrypted-root")]
    if encrypted_root() { return encrypted::symlink(path,target,owner,credentials,scope); }
    if !writes_allowed() || scope.is_some_and(|s|s.read_only()) { return Err(-abi::EROFS); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
        if failed() { return Err(-abi::EIO); }
        let path = resolve_at(&mut fs, owner, credentials, path,scope)?;
        mutate_locked(&mut fs, owner,credentials,scope, PathMutation::Symlink(&path, target), &[])
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, target, credentials); Err(-abi::ENOSYS) }
}

pub(crate) enum AtPath<'a> {
    Request(PathRequest<'a>),
    DirFd(&'a ReadLease, &'a str),
}

#[cfg(feature = "drv-virtio-blk")]
fn resolve_at(fs: &mut Volume, owner: DescriptorOwner, credentials: Credentials,
    request: AtPath<'_>, scope: Scope) -> Result<alloc::string::String, i64> {
    match request {
        AtPath::Request(path) => resolve_request(fs, credentials, path, scope),
        AtPath::DirFd(lease, tail) => {
            if lease.scope != scope { return Err(-abi::EACCES); }
            lease.relative_locked(fs, owner, credentials, tail)
        }
    }
}

pub(crate) fn open(path: PathRequest<'_>, flags: u64) -> Result<Arc<ReadLease>, i64> {
    open_at(AtPath::Request(path), flags)
}
pub(crate) fn mutate_pair(old: AtPath<'_>, new: AtPath<'_>, link: bool) -> Result<u64, i64> {
    super::with_current_v12_roots(|owner, credentials, scope, roots| {
        #[cfg(feature="v12-encrypted-root")]
        if encrypted_root() { return encrypted::mutate_pair(old,new,link,owner,credentials,scope); }
        if !writes_allowed() || scope.is_some_and(|s|s.read_only()) { return Err(-abi::EROFS); }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            let old = resolve_at(&mut fs, owner, credentials, old, scope)?;
            let new = resolve_at(&mut fs, owner, credentials, new, scope)?;
            let op = if link { PathMutation::Link(&old, &new) }
                else { PathMutation::Rename(&old, &new) };
            mutate_locked(&mut fs, owner,credentials,scope, op, roots)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (old, new, link, credentials, owner, roots); Err(-abi::ENOSYS) }
    })
}

#[cfg(feature = "drv-virtio-blk")]
fn mutate_locked(fs: &mut Volume, owner:DescriptorOwner,credentials: Credentials,scope:Scope, op: PathMutation<'_>, roots: &[NamespaceRoot]) -> Result<u64, i64> {
        let models=match &op {
            PathMutation::Rename(a,b)|PathMutation::Link(a,b)=>model_route(a,scope)||model_route(b,scope),
            PathMutation::Mkdir(a,_)|PathMutation::Chmod(a,_)|PathMutation::Utime(a,_)
            |PathMutation::Chown(a,_,_)|PathMutation::ChownAdmin(a,_,_)|PathMutation::Symlink(a,_)
            |PathMutation::Truncate(a,_)|PathMutation::Unlink(a)|PathMutation::Rmdir(a)
            |PathMutation::RemoveEntry(a)=>model_route(a,scope),
        };
        if models{return Err(-abi::EROFS);}
        if let Some(namespace)=fs.mount_namespace_for_root(scope).map_err(errno)? {
            if namespace!=owner.namespace {return Err(-abi::EACCES);}
            let identity=credentials.filesystem_identity();
            let now=crate::time::wall_secs();
            match op {
                PathMutation::Unlink(path)=>fs.mounted_remove(namespace,identity,path,false,now),
                PathMutation::Rmdir(path)=>fs.mounted_remove(namespace,identity,path,true,now),
                PathMutation::Rename(old,new)=>fs.mounted_rename(namespace,identity,old,new,now),
                PathMutation::RemoveEntry(path)=>{
                    let (_,st,_)=fs.mounted_path_metadata(namespace,identity,path,false).map_err(errno)?;
                    if st.file_type==sosofs::layout::FT_DIR {fs.mounted_remove(namespace,identity,path,true,now)}
                    else {fs.mounted_remove(namespace,identity,path,false,now)}
                },
                PathMutation::Mkdir(path,mode)=>fs.mounted_create(namespace,identity,path,None,mode,0o077,now),
                PathMutation::Symlink(path,target)=>fs.mounted_create(namespace,identity,path,Some(target),0o666,0o077,now),
                PathMutation::Link(old,new)=>fs.mounted_link(namespace,identity,old,new),
                PathMutation::Chmod(path,mode)=>fs.mounted_update(namespace,identity,path,
                    sosofs::permissions::OverlayUpdate::Chmod(mode),now),
                PathMutation::Chown(path,uid,gid)=>fs.mounted_update(namespace,identity,path,
                    sosofs::permissions::OverlayUpdate::Chown(uid,gid),now),
                PathMutation::Utime(path,time)=>fs.mounted_update(namespace,identity,path,
                    sosofs::permissions::OverlayUpdate::Utime(time),now),
                PathMutation::Truncate(path,len)=>fs.mounted_update(namespace,identity,path,
                    sosofs::permissions::OverlayUpdate::Truncate(len),now),
                PathMutation::ChownAdmin(..)=>return Err(-abi::EPERM),
            }.map_err(errno)?;
            return Ok(0);
        }
        let mut view = fs.authorized_scoped(credentials.filesystem_identity(), 0o077,scope).map_err(errno)?;
        let blocked = match &op {
            PathMutation::Rename(old, new) =>
                view.directory_change_conflicts(old, false, roots).map_err(errno)?
                    || view.directory_change_conflicts(new, true, roots).map_err(errno)?,
            PathMutation::RemoveEntry(path) | PathMutation::Rmdir(path) =>
                view.directory_change_conflicts(path, false, roots).map_err(errno)?,
            _ => false,
        };
        if blocked { return Err(-abi::EBUSY); }
        let now = crate::time::wall_secs();
        match op {
            PathMutation::Mkdir(path, mode) => view.create(path, &[], now, mode, true),
            PathMutation::RemoveEntry(path) => view.remove_entry(path),
            PathMutation::Unlink(path) => view.unlink_file(path),
            PathMutation::Rmdir(path) => view.remove_directory(path),
            PathMutation::Chmod(path, mode) => view.chmod(path, mode),
            PathMutation::Utime(path, mtime) => view.set_mtime(path, mtime),
            PathMutation::Chown(path, uid, gid) => view.change_owner(path, uid, gid),
            PathMutation::ChownAdmin(path, uid, gid) => {
                if scope.is_some() || !credentials.allows(0, super::credentials::Capability::UserAdmin) {
                    return Err(-abi::EPERM);
                }
                view.transfer_owner_as_admin(path, uid, gid)
            },
            PathMutation::Rename(old, new) => view.rename_entry(old, new, now),
            PathMutation::Link(old, new) => view.link_file(old, new),
            PathMutation::Symlink(path, target) => view.symlink(path, target, now),
            PathMutation::Truncate(path, len) => view.open_file(path, FileAccess::Write)
                .and_then(|mut file| file.truncate(len, now)),
        }.map_err(errno)?;
        Ok(0)
}

pub(crate) fn mutate_relative(lease: &ReadLease, relative: &str,
    op: impl for<'a> FnOnce(&'a str) -> PathMutation<'a>) -> Result<u64, i64> {
    super::with_current_v12_roots(|owner, credentials, scope, roots| {
        if owner != lease.owner || scope!=lease.scope { return Err(-abi::EACCES); }
        #[cfg(feature="v12-encrypted-root")]
        if encrypted_root() {
            return encrypted::mutate(AtPath::DirFd(lease,relative),op,owner,credentials,scope);
        }
        if !writes_allowed() || scope.is_some_and(|s|s.read_only()) { return Err(-abi::EROFS); }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            if failed() { return Err(-abi::EIO); }
            let path = lease.relative_locked(&mut fs, owner, credentials, relative)?;
            mutate_locked(&mut fs, owner,credentials,scope, op(&path), roots)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (relative, op, credentials, roots); Err(-abi::ENOSYS) }
    })
}


#[cfg(test)]
mod mount_spec_tests {
    use super::*;
    #[test]
    fn v12_mount_spec_requires_absolute_literal_paths() {
        assert!(valid_mount_spec("v12_mount=/data|/upper|/lower"));
        assert!(valid_mount_spec("v12_mount=/data/log|/upper|/base|/image"));
        for bad in ["v12_mount=/|/upper|/lower","v12_mount=/data|/upper",
            "v12_mount=/data|relative|/lower","v12_mount=/data|/up/../bad|/lower",
            "v12_mount=/data|/upper|/lower//x","v12_mount=/data|/upper|"] {
            assert!(!valid_mount_spec(bad));
        }
    }
}

#[cfg(test)]
mod storage_spec_tests {
    use super::*;
    #[test]
    fn v12_storage_spec_is_strict_and_zero_is_a_limit() {
        assert_eq!(parse_storage_spec("v12_storage=0|3"),Ok((Some(0),Some(3),None,None)));
        assert_eq!(parse_storage_spec("v12_storage=1024|4096"),Ok((Some(1024),Some(4096),None,None)));
        assert_eq!(parse_storage_spec("v12_storage=1024|4096|0"),Ok((Some(1024),Some(4096),Some(0),None)));
        assert_eq!(parse_storage_spec("v12_storage=1024|4096|128"),Ok((Some(1024),Some(4096),Some(128),None)));
        assert_eq!(parse_storage_spec("v12_storage=1|2|3|4"),Ok((Some(1),Some(2),Some(3),Some(4))));
        assert_eq!(parse_storage_spec("v12_storage=-|-|-|0"),Ok((None,None,None,Some(0))));
        for bad in ["v12_storage=-|-","v12_storage=1","v12_storage=1|","v12_storage=1|2|3|4|5","v12_storage=1|2|3|","v12_storage=1|2|","v12_storage=1|2|-1",
            "v12_storage=-1|3","v12_storage=+1|3","v12_storage=18446744073709551616|1"] {
            assert_eq!(parse_storage_spec(bad),Err(-abi::EINVAL));
        }
    }
}
