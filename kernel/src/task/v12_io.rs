//! Experimental secondary SosoFS12 volume: native read-only descriptors.
//! No root registration, raw inode exposure, writable mount or namespace crossing.
use alloc::sync::Arc;
use sosofs::permissions::{AuthorizationError, DescriptorOwner, FileAccess};
use super::Credentials;
use soso_abi as abi;

#[cfg(feature = "drv-virtio-blk")]
use block_dev::{Block, BlockDevice, BlockError};

#[cfg(feature = "drv-virtio-blk")]
struct ReadOnlyDisk(crate::fs::VirtioDev1);
#[cfg(feature = "drv-virtio-blk")]
impl BlockDevice for ReadOnlyDisk {
    fn block_count(&self) -> u64 { self.0.block_count() }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        self.0.read_block(b, out)
    }
    fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn flush(&mut self) -> Result<(), BlockError> { Err(BlockError::Io) }
}

#[cfg(feature = "drv-virtio-blk")]
type Volume = sosofs::migration::RestrictedV12<sosofs::CachedBlockDevice<ReadOnlyDisk>>;
#[cfg(feature = "drv-virtio-blk")]
static VOLUME: spin::Once<spin::Mutex<Volume>> = spin::Once::new();

pub(crate) const PREFIX: &str = "/@v12";
pub(crate) fn path(path: &str) -> Option<&str> {
    path.strip_prefix(PREFIX).filter(|tail| tail.starts_with('/'))
}
pub(crate) fn mounted() -> bool {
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
    let mut disk = ReadOnlyDisk(crate::fs::VirtioDev1);
    let Ok(markers) = sosofs::migration::probe(&mut disk) else { return false; };
    if !markers.iter().any(|m| matches!(m, FormatMarker::Permissions12 |
        FormatMarker::Migrating | FormatMarker::UnknownSosofs)) { return false; }
    if markers == [FormatMarker::Permissions12; 2] {
        match sosofs::migration::RestrictedV12::open(sosofs::CachedBlockDevice::with_capacity(disk, 64), 16_384) {
            Ok(fs) => {
                VOLUME.call_once(|| spin::Mutex::new(fs));
                crate::println!("V12_SECONDARY_READ_ONLY");
            }
            Err(_) => crate::println!("V12_SECONDARY_REJECTED"),
        }
    }
    true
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
}
impl ReadLease {
    pub(crate) fn read(&self, owner: DescriptorOwner, credentials: Credentials,
        offset: usize, out: &mut [u8]) -> Result<usize, i64> {
        if owner != self.owner { return Err(-abi::EACCES); }
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
            fs.descriptor(owner, self.id, credentials.filesystem_identity())
                .map_err(errno)?.read_at(offset, out).map_err(errno)
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        { let _ = (credentials, offset, out); Err(-abi::ENOSYS) }
    }
}
impl ReadLease {
    pub(crate) fn snapshot(&self, owner: DescriptorOwner, credentials: Credentials,
        offset: usize, len: usize) -> Result<alloc::vec::Vec<u8>, i64> {
        if owner != self.owner || owner.namespace != 0 { return Err(-abi::EACCES); }
        if len == 0 || len > 16 * 1024 * 1024 || offset.checked_add(len).is_none() {
            return Err(-abi::EINVAL);
        }
        let mut bytes = alloc::vec::Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| -abi::ENOMEM)?;
        bytes.resize(len, 0);
        #[cfg(feature = "drv-virtio-blk")]
        {
            let mut fs = VOLUME.get().ok_or(-abi::EIO)?.lock();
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
impl Drop for ReadLease {
    fn drop(&mut self) {
        #[cfg(feature = "drv-virtio-blk")]
        if let Some(fs) = VOLUME.get() {
            let _ = fs.lock().close_descriptor(self.owner, self.id, self.credentials.filesystem_identity());
        }
    }
}

pub(crate) fn open(path: &str, flags: u64) -> Result<Arc<ReadLease>, i64> {
    let (owner, credentials) = super::current_file_authority()?;
    if owner.namespace != 0 { return Err(-abi::EACCES); }
    if flags != abi::O_RDONLY { return Err(-abi::EROFS); }
    #[cfg(feature = "drv-virtio-blk")]
    {
        let id = VOLUME.get().ok_or(-abi::EIO)?.lock()
            .open_descriptor(owner, credentials.filesystem_identity(), path, FileAccess::Read)
            .map_err(errno)?;
        Ok(Arc::new(ReadLease { owner, credentials, id }))
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, credentials); Err(-abi::ENOSYS) }
}

/// Eager executable/DSO snapshot; caller supplies only kernel-derived
/// credentials, after enforcing the host-only execution boundary.
pub(crate) fn load_executable(path: &str, credentials: Credentials) -> Result<alloc::vec::Vec<u8>, i64> {
    #[cfg(feature = "drv-virtio-blk")]
    {
        VOLUME.get().ok_or(-abi::EIO)?.lock()
            .authorized(credentials.filesystem_identity(), 0o777)
            .load_executable(path).map_err(errno)
    }
    #[cfg(not(feature = "drv-virtio-blk"))]
    { let _ = (path, credentials); Err(-abi::ENOSYS) }
}
