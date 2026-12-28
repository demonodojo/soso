//! Experimental adapter for a disposable block-device image. No automatic
//! format or discovery, no kernel mount support. The caller must exclusively
//! own the device and provide trusted geometry and durable flush semantics.

use block_dev::{Block, BlockDevice, BLOCK_SIZE};
use crate::{
    Allocator,
    commit::{self, CommitError, DataBlock, DataIo, DataSession, Marker, SlotIo, MARKER_BYTES},
    image::MAX_IMAGE_BYTES,
};

pub mod lease;

pub const PAYLOAD_BLOCKS: u64 = MAX_IMAGE_BYTES.div_ceil(BLOCK_SIZE) as u64;
pub const SLOT_BLOCKS: u64 = 1 + PAYLOAD_BLOCKS;
pub const METADATA_BLOCKS: u64 = 2 * SLOT_BLOCKS;

// Keep the experimental data model and shared block device in agreement.
const _: () = assert!(commit::DATA_BLOCK_BYTES == BLOCK_SIZE);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Geometry {
    base: u64,
    end: u64,
    payload_blocks:u64,
}

impl Geometry {
    /// A bounded region [base, base + blocks), not necessarily the whole disk.
    /// Two slots each contain a dedicated marker block and payload blocks,
    /// followed by the data region. No device writes are performed.
    pub fn new(base: u64, blocks: u64, device_blocks: u64) -> Result<Self, CommitError> {
        Self::with_payload_blocks(base,blocks,device_blocks,PAYLOAD_BLOCKS)
    }

    /// Explicit new pool geometry; both slots are sized by setup.
    /// This does not resize an installed pool. The data start and
    /// marker locations depend on the trusted geometry.
    pub fn with_payload_blocks(base:u64,blocks:u64,device_blocks:u64,payload_blocks:u64)
        ->Result<Self,CommitError>{
        let end=base.checked_add(blocks).ok_or(CommitError::Geometry)?;
        let metadata=payload_blocks.checked_add(1).and_then(|n|n.checked_mul(2))
            .ok_or(CommitError::Geometry)?;
        let bytes=payload_blocks.checked_mul(BLOCK_SIZE as u64).ok_or(CommitError::Geometry)?;
        if payload_blocks==0 || bytes>u32::MAX as u64 || usize::try_from(bytes).is_err()
            || blocks<=metadata || end>device_blocks{return Err(CommitError::Geometry);}
        Ok(Self{base,end,payload_blocks})
    }

    /// Convert a native-sector region in the original namespace into
    /// 4 KiB page coordinates. Reject unaligned starts and lengths rather
    /// than silently rounding a partition boundary. A partial trailing
    /// page of the namespace itself remains inaccessible.
    pub fn from_native_sectors(first: u64, sectors: u64, device_sectors: u64, bytes: usize)
        -> Result<Self, CommitError>
    {
        Self::from_native_sectors_with_payload(first,sectors,device_sectors,bytes,PAYLOAD_BLOCKS)
    }

    pub fn from_native_sectors_with_payload(first:u64,sectors:u64,device_sectors:u64,
        bytes:usize,payload_blocks:u64)->Result<Self,CommitError>{
        if !matches!(bytes,512|4096){return Err(CommitError::Geometry);}
        let per_page = (BLOCK_SIZE / bytes) as u64;
        if first % per_page != 0 || sectors % per_page != 0
            || first.checked_add(sectors).is_none_or(|end| end > device_sectors)
        {
            return Err(CommitError::Geometry);
        }
        Self::with_payload_blocks(first/per_page,sectors/per_page,device_sectors/per_page,payload_blocks)
    }

    /// Full provisioned region, including markers and metadata payloads.
    pub fn region(self)->core::ops::Range<u64>{self.base..self.end}
    pub fn payload_capacity(self)->usize{self.payload_blocks as usize*BLOCK_SIZE}
    pub fn metadata_blocks(self)->u64{2*(1+self.payload_blocks)}
    pub fn data_start(self)->u64{self.base+self.metadata_blocks()}
    pub fn data_blocks(self) -> u64 { self.end - self.data_start() }

    fn marker_lba(self, slot: usize) -> Result<u64, CommitError> {
        if slot >= 2 { return Err(CommitError::Geometry); }
        Ok(self.base+slot as u64*(1+self.payload_blocks))
    }

    fn data_lba(self, physical: u64) -> Result<u64, CommitError> {
        if physical < self.data_start() || physical >= self.end {
            return Err(CommitError::Geometry);
        }
        Ok(physical)
    }
}

/// Owns the supplied device. Metadata operations are deliberately unbatched.
/// Reads invalidate the underlying cache entry before accessing it.
/// Writes invalidate before and after the operation.
pub struct Adapter<D: BlockDevice> {
    dev: D,
    geometry: Geometry,
}

impl<D: BlockDevice> Adapter<D> {
    pub fn new(mut dev: D, geometry: Geometry) -> Result<Self, CommitError> {
        if geometry.end > dev.block_count() {
            return Err(CommitError::Geometry);
        }
        dev.invalidate_all();
        Ok(Self { dev, geometry })
    }

    /// Explicit initialization of an empty allocator on a blank slot pair.
    /// Not a general-purpose mkfs command. Caller must independently verify
    /// that this region is disposable; blank markers do not prove that.
    pub fn initialize_empty(&mut self, allocator: &Allocator) -> Result<u64, CommitError> {
        if allocator.start != self.geometry.data_start()
            || allocator.total != self.geometry.data_blocks()
        {
            return Err(CommitError::Geometry);
        }
        commit::initialize(self, allocator)
    }

    pub fn open_session(self) -> Result<DataSession<Self>, CommitError> {
        let geometry = self.geometry;
        DataSession::open(self, geometry.data_start(), geometry.data_blocks())
    }

    fn read_at(&mut self, lba: u64, buf: &mut Block) -> Result<(), CommitError> {
        buf.fill(0);
        if lba < self.geometry.base || lba >= self.geometry.end || lba >= self.dev.block_count() {
            return Err(CommitError::Geometry);
        }
        self.dev.invalidate_block(lba);
        if self.dev.read_block(lba, buf).is_err() {
            buf.fill(0);
            self.dev.invalidate_block(lba);
            return Err(CommitError::Io);
        }
        Ok(())
    }

    fn write_at(&mut self, lba: u64, buf: &Block) -> Result<(), CommitError> {
        if lba < self.geometry.base || lba >= self.geometry.end || lba >= self.dev.block_count() {
            return Err(CommitError::Geometry);
        }
        self.dev.invalidate_block(lba);
        let result = self.dev.write_block(lba, buf);
        self.dev.invalidate_block(lba);
        result.map_err(|_| CommitError::Io)
    }

    fn payload_lba(&self, slot: usize, len: usize) -> Result<u64, CommitError> {
        if !(52..=self.geometry.payload_capacity()).contains(&len) {
            return Err(CommitError::Geometry);
        }
        Ok(self.geometry.marker_lba(slot)? + 1)
    }
}

impl<D: BlockDevice> SlotIo for Adapter<D> {
    fn payload_capacity(&self)->usize{self.geometry.payload_capacity()}
    fn read_marker(&mut self, slot: usize) -> Result<Marker, CommitError> {
        let lba = self.geometry.marker_lba(slot)?;
        let mut block = [0; BLOCK_SIZE];
        self.read_at(lba, &mut block)?;
        let mut marker = [0; MARKER_BYTES];
        marker.copy_from_slice(&block[..MARKER_BYTES]);
        Ok(marker)
    }

    fn write_marker(&mut self, slot: usize, marker: &Marker) -> Result<(), CommitError> {
        let lba = self.geometry.marker_lba(slot)?;
        let mut block = [0; BLOCK_SIZE];
        block[..MARKER_BYTES].copy_from_slice(marker);
        self.write_at(lba, &block)
    }

    fn read_payload(&mut self, slot: usize, bytes: &mut [u8]) -> Result<(), CommitError> {
        let lba = self.payload_lba(slot, bytes.len())?;
        let mut block = [0; BLOCK_SIZE];
        for (i, chunk) in bytes.chunks_mut(BLOCK_SIZE).enumerate() {
            if let Err(e) = self.read_at(lba + i as u64, &mut block) {
                bytes.fill(0);
                return Err(e);
            }
            chunk.copy_from_slice(&block[..chunk.len()]);
        }
        Ok(())
    }

    fn write_payload(&mut self, slot: usize, bytes: &[u8]) -> Result<(), CommitError> {
        let lba = self.payload_lba(slot, bytes.len())?;
        for (i, chunk) in bytes.chunks(BLOCK_SIZE).enumerate() {
            let mut block = [0; BLOCK_SIZE];
            block[..chunk.len()].copy_from_slice(chunk);
            self.write_at(lba + i as u64, &block)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), CommitError> {
        self.dev.flush().map_err(|_| CommitError::Io)
    }
}

impl<D: BlockDevice> DataIo for Adapter<D> {
    fn read_data(&mut self, physical: u64, block: &mut DataBlock) -> Result<(), CommitError> {
        block.fill(0);
        let lba = self.geometry.data_lba(physical)?;
        self.read_at(lba, block)
    }

    fn write_data(&mut self, physical: u64, block: &DataBlock) -> Result<(), CommitError> {
        let lba = self.geometry.data_lba(physical)?;
        self.write_at(lba, block)
    }
}

/// Native-sector transport contract for the experimental pool. Geometry
/// must remain fixed during exclusive ownership. A successful flush makes
/// all preceding writes durable. An atomic sector write may survive a
/// failed operation as either its complete old or complete new contents,
/// never a mixture; failures must not damage other aligned 4 KiB pages.
/// Implementors must establish this from transport/device evidence, not
/// infer it merely from the reported logical sector size.
pub trait SectorDevice {
    fn sector_bytes(&self) -> usize;
    fn sector_count(&self) -> u64;
    fn atomic_sector_writes(&self) -> bool;
    fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> Result<(), block_dev::BlockError>;
    fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), block_dev::BlockError>;
    fn flush(&mut self) -> Result<(), block_dev::BlockError>;
}

/// Translate a whole number of native sectors into the existing 4 KiB
/// BlockDevice interface. No read-modify-write, and no partial final page.
struct SectorBlocks<S> {
    dev: S,
    bytes: usize,
    per_block: u64,
    blocks: u64,
}

impl<S: SectorDevice> SectorBlocks<S> {
    fn new(dev: S) -> Result<Self, CommitError> {
        let bytes = dev.sector_bytes();
        if !matches!(bytes, 512 | 4096) || !dev.atomic_sector_writes() {
            return Err(CommitError::Geometry);
        }
        let per_block = (BLOCK_SIZE / bytes) as u64;
        let blocks = dev.sector_count() / per_block;
        Ok(Self { dev, bytes, per_block, blocks })
    }

    fn first_sector(&self, block: u64) -> Result<u64, block_dev::BlockError> {
        if block >= self.blocks {
            return Err(block_dev::BlockError::OutOfRange);
        }
        block.checked_mul(self.per_block).ok_or(block_dev::BlockError::OutOfRange)
    }
}

impl<S: SectorDevice> BlockDevice for SectorBlocks<S> {
    fn block_count(&self) -> u64 { self.blocks }

    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), block_dev::BlockError> {
        buf.fill(0);
        let first = self.first_sector(block)?;
        for (i, chunk) in buf.chunks_exact_mut(self.bytes).enumerate() {
            if let Err(e) = self.dev.read_sector(first + i as u64, chunk) {
                buf.fill(0);
                return Err(e);
            }
        }
        Ok(())
    }

    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), block_dev::BlockError> {
        let first = self.first_sector(block)?;
        for (i, chunk) in buf.chunks_exact(self.bytes).enumerate() {
            self.dev.write_sector(first + i as u64, chunk)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), block_dev::BlockError> { self.dev.flush() }
}

/// Sector-aware variant of Adapter. The on-disk geometry and the 32-byte
/// marker are unchanged. Only the first native sector of each dedicated
/// marker page is read or written. Payload and data still use 4 KiB pages.
/// Both retirement and publication use exactly one native sector followed
/// by the existing protocol's flush. The remaining bytes of that marker
/// page are reserved and ignored. No kernel/NVMe binding is supplied here.
pub struct SectorAdapter<S: SectorDevice> {
    inner: Adapter<SectorBlocks<S>>,
}

impl<S: SectorDevice> SectorAdapter<S> {
    pub fn new(dev: S, geometry: Geometry) -> Result<Self, CommitError> {
        Ok(Self { inner: Adapter::new(SectorBlocks::new(dev)?, geometry)? })
    }

    /// The region must start on a 4 KiB boundary in the original device.
    /// Input coordinates here are 4 KiB pages, not native sectors.
    pub fn initialize_empty(&mut self, allocator: &Allocator) -> Result<u64, CommitError> {
        let g = self.inner.geometry;
        if allocator.start != g.data_start() || allocator.total != g.data_blocks() {
            return Err(CommitError::Geometry);
        }
        commit::initialize(self, allocator)
    }

    pub fn open_session(self) -> Result<DataSession<Self>, CommitError> {
        let g = self.inner.geometry;
        DataSession::open(self, g.data_start(), g.data_blocks())
    }
}

impl<S: SectorDevice> SlotIo for SectorAdapter<S> {
    fn payload_capacity(&self)->usize{self.inner.geometry.payload_capacity()}
    fn read_marker(&mut self, slot: usize) -> Result<Marker, CommitError> {
        let page = self.inner.geometry.marker_lba(slot)?;
        let dev = &mut self.inner.dev;
        let sector = dev.first_sector(page).map_err(|_| CommitError::Geometry)?;
        let mut buf = [0; BLOCK_SIZE];
        dev.dev.read_sector(sector, &mut buf[..dev.bytes]).map_err(|_| CommitError::Io)?;
        let mut marker = [0; MARKER_BYTES];
        marker.copy_from_slice(&buf[..MARKER_BYTES]);
        Ok(marker)
    }

    fn write_marker(&mut self, slot: usize, marker: &Marker) -> Result<(), CommitError> {
        let page = self.inner.geometry.marker_lba(slot)?;
        let dev = &mut self.inner.dev;
        let sector = dev.first_sector(page).map_err(|_| CommitError::Geometry)?;
        let mut buf = [0; BLOCK_SIZE];
        buf[..MARKER_BYTES].copy_from_slice(marker);
        dev.dev.write_sector(sector, &buf[..dev.bytes]).map_err(|_| CommitError::Io)
    }

    fn read_payload(&mut self, slot: usize, bytes: &mut [u8]) -> Result<(), CommitError> {
        self.inner.read_payload(slot, bytes)
    }

    fn write_payload(&mut self, slot: usize, bytes: &[u8]) -> Result<(), CommitError> {
        self.inner.write_payload(slot, bytes)
    }

    fn flush(&mut self) -> Result<(), CommitError> { self.inner.flush() }
}

impl<S: SectorDevice> DataIo for SectorAdapter<S> {
    fn read_data(&mut self, physical: u64, block: &mut DataBlock) -> Result<(), CommitError> {
        self.inner.read_data(physical, block)
    }

    fn write_data(&mut self, physical: u64, block: &DataBlock) -> Result<(), CommitError> {
        self.inner.write_data(physical, block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use block_dev::{BlockError, MemBlockDevice};
    use crate::commit::NewBlock;

    #[test]
    fn provisioned_metadata_geometry_admits_more_than_1024_volumes(){
        let pages=2*(16+1)+4;
        let mut disk=MemBlockDevice::new(pages);
        let g=Geometry::with_payload_blocks(0,pages,pages,16).unwrap();
        assert_eq!(g.payload_capacity(),16*BLOCK_SIZE);
        assert_eq!(g.data_start(),34);
        let mut a=Allocator::new(g.data_start(),g.data_blocks()).unwrap();
        for id in 1..=1100{a.create_volume(id,1).unwrap();}
        let expected=a.snapshot();
        {
            let mut adapter=Adapter::new(Borrowed(&mut disk),g).unwrap();
            adapter.initialize_empty(&a).unwrap();
            let session=adapter.open_session().unwrap();
            assert_eq!(session.snapshot().unwrap(),expected);
        }
        let session=Adapter::new(Borrowed(&mut disk),g).unwrap().open_session().unwrap();
        assert_eq!(session.snapshot().unwrap(),expected);

        let mut small=MemBlockDevice::new(8);
        let small_g=Geometry::with_payload_blocks(0,8,8,1).unwrap();
        let mut too_many=Allocator::new(small_g.data_start(),small_g.data_blocks()).unwrap();
        for id in 1..=1100{too_many.create_volume(id,1).unwrap();}
        let before=small.clone();
        let mut adapter=Adapter::new(Borrowed(&mut small),small_g).unwrap();
        assert!(matches!(adapter.initialize_empty(&too_many),Err(CommitError::Image(crate::image::ImageError::TooLarge))));
        drop(adapter);
        assert_eq!(small.data(),before.data());
    }

    // Exclusive borrowed view lets the tests drop a session and reopen
    // the same bytes without exposing a raw device from DataSession.
    struct Borrowed<'a>(&'a mut MemBlockDevice);
    impl BlockDevice for Borrowed<'_> {
        fn block_count(&self) -> u64 { self.0.block_count() }
        fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), BlockError> {
            self.0.read_block(lba, buf)
        }
        fn write_block(&mut self, lba: u64, buf: &Block) -> Result<(), BlockError> {
            self.0.write_block(lba, buf)
        }
        fn flush(&mut self) -> Result<(), BlockError> { self.0.flush() }
    }

    // Native sectors are indivisible in this model. Success may reach
    // media immediately or remain volatile until flush; a failed write
    // may persist either its complete sector or none. This is stronger
    // coverage of the sector contract, not certification of hardware.
    #[derive(Clone)]
    struct NativeImage {
        working: alloc::vec::Vec<u8>,
        durable: alloc::vec::Vec<u8>,
        bytes: usize,
        atomic: bool,
        step: usize,
        cut: usize,
        persist: bool,
        eager: bool,
    }

    impl NativeImage {
        fn new(bytes: usize, sectors: u64) -> Self {
            let data = vec![0; bytes * sectors as usize];
            Self { working: data.clone(), durable: data, bytes, atomic: true,
                step: 0, cut: usize::MAX, persist: false, eager: false }
        }

        fn range(&self, sector: u64, len: usize)
            -> Result<core::ops::Range<usize>, BlockError>
        {
            if len != self.bytes || sector >= self.working.len() as u64 / self.bytes as u64 {
                return Err(BlockError::OutOfRange);
            }
            let start = sector as usize * self.bytes;
            Ok(start..start + len)
        }

        fn fails(&mut self) -> bool {
            self.step += 1;
            self.step == self.cut
        }

        fn crash(&mut self) {
            self.working.clone_from(&self.durable);
            self.step = 0;
            self.cut = usize::MAX;
        }
    }

    impl SectorDevice for &mut NativeImage {
        fn sector_bytes(&self) -> usize { self.bytes }
        fn sector_count(&self) -> u64 { (self.working.len() / self.bytes) as u64 }
        fn atomic_sector_writes(&self) -> bool { self.atomic }
        fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
            let range = self.range(sector, out.len())?;
            out.copy_from_slice(&self.working[range]);
            Ok(())
        }
        fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), BlockError> {
            let range = self.range(sector, data.len())?;
            if self.fails() {
                if self.persist { self.durable[range].copy_from_slice(data); }
                return Err(BlockError::Io);
            }
            self.working[range.clone()].copy_from_slice(data);
            if self.eager { self.durable[range].copy_from_slice(data); }
            Ok(())
        }
        fn flush(&mut self) -> Result<(), BlockError> {
            if self.fails() {
                if self.persist { self.durable.clone_from(&self.working); }
                return Err(BlockError::Io);
            }
            self.durable.clone_from(&self.working);
            Ok(())
        }
    }

    #[test]
    fn native_sector_geometry_requires_atomicity_and_bounds() {
        let pages = METADATA_BLOCKS + 4;
        let g = Geometry::new(0, pages, pages).unwrap();
        assert_eq!(Geometry::from_native_sectors(0, pages * 8, pages * 8 + 7, 512), Ok(g));
        assert_eq!(Geometry::from_native_sectors(0, pages, pages, 4096), Ok(g));
        assert_eq!(Geometry::from_native_sectors(1, pages * 8, pages * 8 + 8, 512),
            Err(CommitError::Geometry));
        assert_eq!(Geometry::from_native_sectors(8, pages * 8 - 1, pages * 8 + 8, 512),
            Err(CommitError::Geometry));
        assert_eq!(Geometry::from_native_sectors(u64::MAX - 7, 16, u64::MAX, 512),
            Err(CommitError::Geometry));
        assert_eq!(Geometry::from_native_sectors(0, pages, pages, 1024),
            Err(CommitError::Geometry));
        let mut bad = NativeImage::new(1024, pages * 4);
        assert!(matches!(SectorAdapter::new(&mut bad, g), Err(CommitError::Geometry)));
        let mut bad = NativeImage::new(512, pages * 8);
        bad.atomic = false;
        assert!(matches!(SectorAdapter::new(&mut bad, g), Err(CommitError::Geometry)));
        let mut short = NativeImage::new(512, pages * 8 - 1);
        assert!(matches!(SectorAdapter::new(&mut short, g), Err(CommitError::Geometry)));
        let mut extra = NativeImage::new(512, pages * 8 + 7);
        let mut dev = SectorAdapter::new(&mut extra, g).unwrap();
        assert_eq!(dev.inner.dev.block_count(), pages);
        assert_eq!(dev.write_data(g.end, &[1; BLOCK_SIZE]), Err(CommitError::Geometry));
        assert_eq!(dev.write_marker(2, &[1; MARKER_BYTES]), Err(CommitError::Geometry));
        drop(dev);
        assert_eq!(extra.step, 0);
    }

    #[test]
    fn native_marker_uses_exactly_one_sector_without_touching_reserved_tail() {
        for bytes in [512, 4096] {
            let pages = METADATA_BLOCKS + 4;
            let g = Geometry::new(1, pages - 2, pages).unwrap();
            let mut image = NativeImage::new(bytes, pages * (BLOCK_SIZE / bytes) as u64);
            let start = g.marker_lba(0).unwrap() as usize * BLOCK_SIZE;
            image.working[start + bytes..start + BLOCK_SIZE].fill(0xa6);
            image.durable.clone_from(&image.working);
            let mut dev = SectorAdapter::new(&mut image, g).unwrap();
            dev.write_marker(0, &[0x61; MARKER_BYTES]).unwrap();
            dev.flush().unwrap();
            assert_eq!(dev.read_marker(0), Ok([0x61; MARKER_BYTES]));
            drop(dev);
            assert_eq!(image.step, 2);
            assert!(image.durable[start + MARKER_BYTES..start + bytes].iter().all(|&b| b == 0));
            assert!(image.durable[start + bytes..start + BLOCK_SIZE].iter().all(|&b| b == 0xa6));
        }
    }

    #[test]
    fn native_and_legacy_adapters_share_the_same_disk_format() {
        let pages = METADATA_BLOCKS + 8;
        let g = Geometry::new(0, pages, pages).unwrap();
        for bytes in [512, 4096] {
            let mut disk = MemBlockDevice::new(pages);
            let mut a = Allocator::new(g.data_start(), g.data_blocks()).unwrap();
            a.create_volume(1, 16).unwrap();
            let mut dev = Adapter::new(Borrowed(&mut disk), g).unwrap();
            dev.initialize_empty(&a).unwrap();
            let mut s = dev.open_session().unwrap();
            s.write(1, 0, &[0x41; BLOCK_SIZE]).unwrap();
            drop(s);

            let mut image = NativeImage::new(bytes, pages * (BLOCK_SIZE / bytes) as u64);
            image.working.copy_from_slice(disk.data());
            image.durable.clone_from(&image.working);
            let mut s = SectorAdapter::new(&mut image, g).unwrap().open_session().unwrap();
            let mut buf = [0; BLOCK_SIZE];
            s.read(1, 0, &mut buf).unwrap();
            assert_eq!(buf, [0x41; BLOCK_SIZE]);
            s.write(1, 0, &[0x42; BLOCK_SIZE]).unwrap();
            drop(s);

            disk.data_mut().copy_from_slice(&image.durable);
            let mut s = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
            assert_eq!(s.generation(), Ok(3));
            s.read(1, 0, &mut buf).unwrap();
            assert_eq!(buf, [0x42; BLOCK_SIZE]);
        }
    }

    #[test]
    fn sector_cuts_recover_complete_generation_with_safe_deferred_reuse() {
        use block_dev::BlockDevice;
        for bytes in [512, 4096] {
            let pages = METADATA_BLOCKS + 12;
            let g = Geometry::new(1, pages - 2, pages).unwrap();
            let mut image = NativeImage::new(bytes, pages * (BLOCK_SIZE / bytes) as u64);
            image.working[..BLOCK_SIZE].fill(0x81);
            let end = g.end as usize * BLOCK_SIZE;
            image.working[end..].fill(0x82);
            image.durable.clone_from(&image.working);
            let mut a = Allocator::new(g.data_start(), g.data_blocks()).unwrap();
            a.create_volume(1, 16).unwrap();
            a.create_volume(2, 16).unwrap();
            a.create_volume(3, 16).unwrap();
            let mut dev = SectorAdapter::new(&mut image, g).unwrap();
            dev.initialize_empty(&a).unwrap();
            let mut s = dev.open_session().unwrap();
            s.write(1, 0, &[0x73; BLOCK_SIZE]).unwrap();
            s.write(3, 0, &[0x29; BLOCK_SIZE]).unwrap();
            // The previous generation still owns the discarded block.
            assert_eq!(s.discard(1, 0, 1), Ok(1));
            assert_eq!(s.space().unwrap().quarantined, 1);
            let generation = s.generation().unwrap();
            let old = s.snapshot().unwrap();
            drop(s);
            image.crash();

            // Two data pages, a one-page metadata image, and one sector
            // each for retirement and publication: 30 steps at 512 B,
            // nine at 4096 B. Include every sector and every flush.
            let mut baseline = image.clone();
            let mut s = SectorAdapter::new(&mut baseline, g).unwrap().open_session().unwrap();
            {
                let mut dev = s.buffered_volume(2, 2).unwrap();
                dev.write_block(0, &[0x51; BLOCK_SIZE]).unwrap();
                dev.write_block(1, &[0x52; BLOCK_SIZE]).unwrap();
                dev.flush().unwrap();
            }
            let new = s.snapshot().unwrap();
            drop(s);
            let steps = baseline.step;
            assert_eq!(steps, 3 * (BLOCK_SIZE / bytes) + 6);
            assert_eq!(new.volumes[1].extents[0].physical, g.data_start());
            for cut in 1..=steps {
                for eager in [false, true] {
                    for persist in [false, true] {
                        let mut failed = image.clone();
                        failed.cut = cut;
                        failed.eager = eager;
                        failed.persist = persist;
                        let mut s = SectorAdapter::new(&mut failed, g).unwrap().open_session().unwrap();
                        {
                            let mut dev = s.buffered_volume(2, 2).unwrap();
                            dev.write_block(0, &[0x51; BLOCK_SIZE]).unwrap();
                            dev.write_block(1, &[0x52; BLOCK_SIZE]).unwrap();
                            assert!(dev.flush().is_err());
                        }
                        assert_eq!(s.generation(), Err(CommitError::Poisoned));
                        drop(s);
                        failed.crash();
                        let mut s = SectorAdapter::new(&mut failed, g).unwrap().open_session().unwrap();
                        let published = (cut == steps - 1 && persist)
                            || (cut == steps && (eager || persist));
                        assert_eq!(s.generation(), Ok(generation + if published { 1 } else { 0 }));
                        assert_eq!(s.snapshot().unwrap(), if published { new.clone() } else { old.clone() });
                        let mut buf = [0xff; BLOCK_SIZE];
                        s.read(1, 0, &mut buf).unwrap();
                        assert_eq!(buf, [0; BLOCK_SIZE]);
                        for (lba, value) in [(0, 0x51), (1, 0x52)] {
                            s.read(2, lba, &mut buf).unwrap();
                            assert_eq!(buf, [if published { value } else { 0 }; BLOCK_SIZE]);
                        }
                        s.read(3, 0, &mut buf).unwrap();
                        assert_eq!(buf, [0x29; BLOCK_SIZE]);
                        drop(s);
                        assert!(failed.durable[..BLOCK_SIZE].iter().all(|&b| b == 0x81));
                        assert!(failed.durable[end..].iter().all(|&b| b == 0x82));
                        // If retirement never reached media, the older
                        // marker and its data must both remain intact.
                        if (cut == 1 && !persist) || (cut == 2 && !eager && !persist) {
                            let marker = g.marker_lba(0).unwrap() as usize * BLOCK_SIZE;
                            assert_eq!(&failed.durable[marker..marker + MARKER_BYTES],
                                &image.durable[marker..marker + MARKER_BYTES]);
                            let first = g.data_start() as usize * BLOCK_SIZE;
                            assert!(failed.durable[first..first + BLOCK_SIZE].iter().all(|&b| b == 0x73));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn geometry_and_slot_bounds() {
        assert_eq!(Geometry::new(0, METADATA_BLOCKS, METADATA_BLOCKS), Err(CommitError::Geometry));
        assert_eq!(Geometry::new(u64::MAX, 2, u64::MAX), Err(CommitError::Geometry));
        assert_eq!(Geometry::new(5, METADATA_BLOCKS + 2, METADATA_BLOCKS + 6), Err(CommitError::Geometry));
        let g = Geometry::new(5, METADATA_BLOCKS + 2, METADATA_BLOCKS + 8).unwrap();
        let mut dev = Adapter::new(MemBlockDevice::new(METADATA_BLOCKS + 8), g).unwrap();
        assert_eq!(dev.write_marker(2, &[0; MARKER_BYTES]), Err(CommitError::Geometry));
        assert_eq!(dev.write_payload(0, &[0; 51]), Err(CommitError::Geometry));
        assert_eq!(dev.write_payload(1, &vec![0; MAX_IMAGE_BYTES + 1]), Err(CommitError::Geometry));
        assert_eq!(dev.write_data(g.data_start() - 1, &[1; BLOCK_SIZE]), Err(CommitError::Geometry));
        assert_eq!(dev.write_data(g.end, &[1; BLOCK_SIZE]), Err(CommitError::Geometry));
        let wrong = Allocator::new(g.data_start() + 1, g.data_blocks()).unwrap();
        assert_eq!(dev.initialize_empty(&wrong), Err(CommitError::Geometry));
    }

    #[test]
    fn payload_crosses_block_boundary_without_touching_other_slot() {
        let g = Geometry::new(2, METADATA_BLOCKS + 4, METADATA_BLOCKS + 8).unwrap();
        let mut dev = Adapter::new(MemBlockDevice::new(METADATA_BLOCKS + 8), g).unwrap();
        let marker = [0x33; MARKER_BYTES];
        dev.write_marker(1, &marker).unwrap();
        let mut input = vec![0x42; MAX_IMAGE_BYTES];
        input[BLOCK_SIZE] = 0x11;
        dev.write_payload(0, &input).unwrap();
        let mut output = vec![0; input.len()];
        dev.read_payload(0, &mut output).unwrap();
        assert_eq!(input, output);
        assert_eq!(dev.read_marker(1), Ok(marker));
        let short = vec![0x27; BLOCK_SIZE + 17];
        dev.write_payload(0, &short).unwrap();
        let mut output = vec![0; short.len()];
        dev.read_payload(0, &mut output).unwrap();
        assert_eq!(short, output);
        let mut tail = [0; BLOCK_SIZE];
        dev.dev.read_block(g.marker_lba(0).unwrap() + 2, &mut tail).unwrap();
        assert!(tail[17..].iter().all(|&b| b == 0));
    }

    // A block-addressed image with a volatile write cache. A failing write
    // may persist a prefix; a failing flush may persist all or none.
    #[derive(Clone)]
    struct CrashImage {
        working: MemBlockDevice,
        durable: MemBlockDevice,
        step: usize,
        cut: usize,
        persist: bool,
    }

    impl CrashImage {
        fn from_disk(disk: MemBlockDevice, cut: usize, persist: bool) -> Self {
            Self { working: disk.clone(), durable: disk, step: 0, cut, persist }
        }

        fn failure(&mut self) -> bool {
            self.step += 1;
            self.step == self.cut
        }
    }

    struct FaultView<'a>(&'a mut CrashImage);
    impl BlockDevice for FaultView<'_> {
        fn block_count(&self) -> u64 { self.0.working.block_count() }
        fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<(), BlockError> {
            self.0.working.read_block(lba, buf)
        }
        fn write_block(&mut self, lba: u64, buf: &Block) -> Result<(), BlockError> {
            if self.0.failure() {
                if self.0.persist {
                    let mut old = [0; BLOCK_SIZE];
                    self.0.durable.read_block(lba, &mut old)?;
                    // Includes a torn 32-byte marker in the first sector.
                    old[..16].copy_from_slice(&buf[..16]);
                    self.0.durable.write_block(lba, &old)?;
                }
                return Err(BlockError::Io);
            }
            self.0.working.write_block(lba, buf)
        }
        fn flush(&mut self) -> Result<(), BlockError> {
            if self.0.failure() {
                if self.0.persist { self.0.durable = self.0.working.clone(); }
                return Err(BlockError::Io);
            }
            self.0.durable = self.0.working.clone();
            Ok(())
        }
    }

    #[test]
    fn block_image_recovery_at_every_publication_boundary() {
        let g = Geometry::new(1, METADATA_BLOCKS + 8, METADATA_BLOCKS + 10).unwrap();
        let mut disk = MemBlockDevice::new(METADATA_BLOCKS + 10);
        let mut a = Allocator::new(g.data_start(), g.data_blocks()).unwrap();
        a.create_volume(1, 16).unwrap();
        a.create_volume(2, 16).unwrap();
        disk.write_block(0, &[0x81; BLOCK_SIZE]).unwrap();
        disk.write_block(g.end, &[0x82; BLOCK_SIZE]).unwrap();
        let mut adapter = Adapter::new(Borrowed(&mut disk), g).unwrap();
        adapter.initialize_empty(&a).unwrap();
        let mut s = adapter.open_session().unwrap();
        a.allocate(1, 0, 2, 1).unwrap();
        let keep = [0x47; BLOCK_SIZE];
        s.apply(1, a, &[NewBlock { volume: 1, logical: 0, data: &keep }]).unwrap();
        let mut a = Allocator::restore(g.data_start(), g.data_blocks(), &s.snapshot().unwrap()).unwrap();
        a.allocate(2, 0, 2, 1).unwrap();
        let next = a.snapshot();
        drop(s);
        let fresh = [0x52; BLOCK_SIZE];
        // Nine operations: retirement marker/flush, two data blocks/flush,
        // one payload block/flush, new marker/flush.
        for cut in 1..=9 {
            for persist in [false, true] {
                let mut image = CrashImage::from_disk(disk.clone(), cut, persist);
                let mut s = Adapter::new(FaultView(&mut image), g).unwrap().open_session().unwrap();
                let a = Allocator::restore(g.data_start(), g.data_blocks(), &next).unwrap();
                assert_eq!(
                    s.apply(2, a, &[NewBlock { volume: 2, logical: 0, data: &fresh }]),
                    Err(CommitError::Io)
                );
                assert_eq!(s.generation(), Err(CommitError::Poisoned));
                drop(s);
                let mut s = Adapter::new(Borrowed(&mut image.durable), g).unwrap().open_session().unwrap();
                let published = cut == 9 && persist;
                assert_eq!(s.generation(), Ok(if published { 3 } else { 2 }));
                let mut buf = [0xff; BLOCK_SIZE];
                s.read(1, 0, &mut buf).unwrap();
                assert_eq!(buf, keep);
                s.read(2, 0, &mut buf).unwrap();
                assert_eq!(buf, if published { fresh } else { [0; BLOCK_SIZE] });
                s.read(2, 1, &mut buf).unwrap();
                assert_eq!(buf, [0; BLOCK_SIZE]);
                drop(s);
                image.durable.read_block(0, &mut buf).unwrap();
                assert_eq!(buf, [0x81; BLOCK_SIZE]);
                image.durable.read_block(g.end, &mut buf).unwrap();
                assert_eq!(buf, [0x82; BLOCK_SIZE]);
            }
        }
    }

    #[test]
    fn multi_block_metadata_publication_survives_each_cut() {
        let g = Geometry::new(0, METADATA_BLOCKS + 8, METADATA_BLOCKS + 8).unwrap();
        let mut disk = MemBlockDevice::new(METADATA_BLOCKS + 8);
        let mut a = Allocator::new(g.data_start(), g.data_blocks()).unwrap();
        a.create_volume(1, 16).unwrap();
        let old = a.snapshot();
        let mut adapter = Adapter::new(Borrowed(&mut disk), g).unwrap();
        adapter.initialize_empty(&a).unwrap();
        drop(adapter);
        for id in 2..=120 {
            a.create_volume(id, 16).unwrap();
        }
        let next = a.snapshot();
        let encoded = crate::image::encode(&a, 2).unwrap();
        assert_eq!(encoded.len().div_ceil(BLOCK_SIZE), 2);
        // Retire marker/flush, data flush, two payload writes/flush,
        // new marker/flush: eight operations, sixteen outcomes.
        for cut in 1..=8 {
            for persist in [false, true] {
                let mut image = CrashImage::from_disk(disk.clone(), cut, persist);
                let mut s = Adapter::new(FaultView(&mut image), g).unwrap().open_session().unwrap();
                let a = Allocator::restore(g.data_start(), g.data_blocks(), &next).unwrap();
                assert_eq!(s.apply(1, a, &[]), Err(CommitError::Io));
                assert_eq!(s.generation(), Err(CommitError::Poisoned));
                drop(s);
                let s = Adapter::new(Borrowed(&mut image.durable), g).unwrap().open_session().unwrap();
                let published = cut == 8 && persist;
                assert_eq!(s.generation(), Ok(if published { 2 } else { 1 }));
                assert_eq!(s.snapshot().unwrap(), if published { next.clone() } else { old.clone() });
            }
        }
    }

    #[test]
    fn image_remount_reuses_data_and_preserves_outside_region() {
        let g = Geometry::new(3, METADATA_BLOCKS + 8, METADATA_BLOCKS + 15).unwrap();
        let mut disk = MemBlockDevice::new(METADATA_BLOCKS + 15);
        disk.write_block(2, &[0x91; BLOCK_SIZE]).unwrap();
        disk.write_block(g.end, &[0x92; BLOCK_SIZE]).unwrap();
        disk.write_block(g.data_start(), &[0xa5; BLOCK_SIZE]).unwrap();
        let mut a = Allocator::new(g.data_start(), g.data_blocks()).unwrap();
        a.create_volume(1, 16).unwrap();
        a.create_volume(2, 16).unwrap();
        let mut adapter = Adapter::new(Borrowed(&mut disk), g).unwrap();
        adapter.initialize_empty(&a).unwrap();
        let mut s = adapter.open_session().unwrap();
        a.allocate(1, 0, 2, 1).unwrap();
        let data = [0x55; BLOCK_SIZE];
        s.apply(1, a, &[NewBlock { volume: 1, logical: 0, data: &data }]).unwrap();
        drop(s);
        let mut s = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
        let mut buf = [0xff; BLOCK_SIZE];
        s.read(1, 0, &mut buf).unwrap();
        assert_eq!(buf, data);
        s.read(1, 1, &mut buf).unwrap();
        assert_eq!(buf, [0; BLOCK_SIZE]);
        let mut a = Allocator::restore(g.data_start(), g.data_blocks(), &s.snapshot().unwrap()).unwrap();
        let old = a.release(1, 0).unwrap();
        s.apply(2, a, &[]).unwrap();
        assert_eq!(s.space().unwrap().quarantined, 2);
        drop(s);
        let mut s = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
        let mut a = Allocator::restore(g.data_start(), g.data_blocks(), &s.snapshot().unwrap()).unwrap();
        assert_eq!(a.allocate(2, 0, 2, 1).unwrap().physical, old.physical);
        s.apply(3, a, &[]).unwrap();
        s.read(2, 0, &mut buf).unwrap();
        assert_eq!(buf, [0; BLOCK_SIZE]);
        drop(s);
        let mut s = Adapter::new(Borrowed(&mut disk), g).unwrap().open_session().unwrap();
        assert_eq!(s.generation(), Ok(4));
        s.read(2, 0, &mut buf).unwrap();
        assert_eq!(buf, [0; BLOCK_SIZE]);
        drop(s);
        disk.read_block(2, &mut buf).unwrap();
        assert_eq!(buf, [0x91; BLOCK_SIZE]);
        disk.read_block(g.end, &mut buf).unwrap();
        assert_eq!(buf, [0x92; BLOCK_SIZE]);
    }
}
