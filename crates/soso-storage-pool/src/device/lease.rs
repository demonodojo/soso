//! Exclusive device partitioning for experimental installed-pool setup.
//! All ranges are provisioned out of band and checked pairwise. The
//! caller must authenticate hardware identity and hold its global driver
//! lease; this is not GPT discovery. One error fences every sibling.
use super::*;
use alloc::vec::Vec;
use core::cell::{Cell,RefCell};
use block_dev::BlockError;

/// Independent physical geometry of a rotating incremental pool.
/// The two bank ranges may differ in size; all coordinates are 4 KiB
/// blocks on the same independently identified namespace.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct IncrementalGeometry{
    device_blocks:u64,banks:[(u64,u64);2],data:(u64,u64),
}
impl IncrementalGeometry{
    pub fn new(device_blocks:u64,banks:[(u64,u64);2],data:(u64,u64))->Result<Self,CommitError>{
        if banks.iter().any(|&(_,n)|n<2){return Err(CommitError::Geometry);}
        let ranges=[banks[0],banks[1],data];
        for (i,&(s,n)) in ranges.iter().enumerate(){
            let end=s.checked_add(n).ok_or(CommitError::Geometry)?;
            if n==0 || end>device_blocks || ranges[..i].iter().any(|&(p,m)|s<p+m && p<end){
                return Err(CommitError::Geometry);
            }
        }
        Ok(Self{device_blocks,banks,data})
    }
    pub fn data_start(self)->u64{self.data.0}
    pub fn data_blocks(self)->u64{self.data.1}
    pub fn device_blocks(self)->u64{self.device_blocks}
    pub fn ranges(self)->[(u64,u64);3]{[self.banks[0],self.banks[1],self.data]}
    /// Canonical material for SHA-256 by the trusted map authority.
    /// The caller independently authenticates the real device identity;
    /// neither reported capacity nor a disk header establishes identity.
    pub fn binding_material(self,device:[u8;32],pool:[u8;32],map_capacity:usize)
        ->Result<[u8;136],CommitError>{
        if device==[0;32] || pool==[0;32] || device==pool || map_capacity==0{
            return Err(CommitError::Geometry);
        }
        let capacity=u64::try_from(map_capacity).map_err(|_|CommitError::Geometry)?;
        let mut bytes=[0;136];
        bytes[..8].copy_from_slice(b"SOSPGEO1");
        bytes[8..40].copy_from_slice(&device);
        bytes[40..72].copy_from_slice(&pool);
        for (i,n) in [self.device_blocks,self.banks[0].0,self.banks[0].1,
            self.banks[1].0,self.banks[1].1,self.data.0,self.data.1,capacity].into_iter().enumerate(){
            bytes[72+i*8..80+i*8].copy_from_slice(&n.to_le_bytes());
        }
        Ok(bytes)
    }
    /// Validate coordinates and shared exclusive lease, not merely the
    /// lengths of the two banks and data view.
    pub(crate) fn check_regions<D:BlockDevice>(self,banks:&[Region<'_,'_,D>;2],
        data:&Region<'_,'_,D>)->Result<(),CommitError>{
        // Compare erased lease addresses only; the two input borrow
        // lifetimes need not be equal, and no pointer is dereferenced.
        let lease_address=core::ptr::from_ref(data.lease).cast::<()>();
        let ranges=self.ranges();
        if !Self::matches_region(&banks[0],ranges[0],self.device_blocks,lease_address) ||
            !Self::matches_region(&banks[1],ranges[1],self.device_blocks,lease_address) ||
            !Self::matches_region(data,ranges[2],self.device_blocks,lease_address){
            return Err(CommitError::Geometry);
        }
        Ok(())
    }
    fn matches_region<D:BlockDevice>(r:&Region<'_,'_,D>,(start,blocks):(u64,u64),
        device_blocks:u64,lease_address:*const ())->bool{
        !r.absolute && r.start==start && r.end==start+blocks &&
            r.lease.blocks==device_blocks && !r.lease.failed.get() &&
            core::ptr::from_ref(r.lease).cast::<()>()==lease_address
    }
}
/// Provisioned full geometry for the single-selector dynamic/primary
/// profile. The map journal remains outside the entire data/metadata
/// region. Extra independently provisioned authority regions must also
/// be excluded by the caller's common physical lease.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct DynamicGeometry{device_blocks:u64,pool:(u64,u64),journal:(u64,u64)}
impl DynamicGeometry{
    pub fn new(device_blocks:u64,pool:(u64,u64),journal:(u64,u64))->Result<Self,CommitError>{
        let pe=pool.0.checked_add(pool.1).ok_or(CommitError::Geometry)?;
        let je=journal.0.checked_add(journal.1).ok_or(CommitError::Geometry)?;
        if pool.1==0 || journal.1!=2 || pe>device_blocks || je>device_blocks ||
            (pool.0<je && journal.0<pe){return Err(CommitError::Geometry);}
        Ok(Self{device_blocks,pool,journal})
    }
    pub fn data_start(self)->u64{self.pool.0}
    pub fn data_blocks(self)->u64{self.pool.1}
    pub fn device_blocks(self)->u64{self.device_blocks}
    pub fn ranges(self)->[(u64,u64);2]{[self.pool,self.journal]}
    pub fn check_primary(self,pin:crate::commit::authenticated::dynamic::primary::PrimaryPin)
        ->Result<(),CommitError>{
        pin.encode()?;
        if pin.start!=self.pool.0 || pin.blocks!=self.pool.1{return Err(CommitError::Geometry);}
        Ok(())
    }
}
pub struct DeviceLease<'d,D>{dev:RefCell<&'d mut D>,blocks:u64,failed:Cell<bool>}
pub struct Region<'a,'d,D>{lease:&'a DeviceLease<'d,D>,start:u64,end:u64,absolute:bool}
impl<'d,D:BlockDevice> DeviceLease<'d,D>{
    pub fn new(dev:&'d mut D,expected_blocks:u64)->Result<Self,CommitError>{
        if expected_blocks==0 || dev.block_count()!=expected_blocks{return Err(CommitError::Geometry);}
        dev.invalidate_all();
        Ok(Self{dev:RefCell::new(dev),blocks:expected_blocks,failed:Cell::new(false)})
    }
    /// Exclusive split of a non-pool medium, e.g. independent custody.
    /// No implicit allocation or raw parent view. Coordinates are local
    /// to each region, all disjoint and sharing a single failure fence.
    pub fn split_local(&mut self,regions:&[(u64,u64)])
        ->Result<Vec<Region<'_,'d,D>>,CommitError>{
        if self.failed.get(){return Err(CommitError::Poisoned);}
        if regions.is_empty(){return Err(CommitError::Geometry);}
        let mut ranges=Vec::new();
        ranges.try_reserve_exact(regions.len())
            .map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for &(start,blocks) in regions{
            let end=start.checked_add(blocks).ok_or(CommitError::Geometry)?;
            if blocks==0 || end>self.blocks ||
                ranges.iter().any(|&(p,q)|start<q && p<end){
                return Err(CommitError::Geometry);
            }
            ranges.push((start,end));
        }
        let mut views=Vec::new();
        views.try_reserve_exact(ranges.len())
            .map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for (start,end) in ranges{
            views.push(Region{lease:self,start,end,absolute:false});
        }
        Ok(views)
    }
    /// One exclusive split for both metadata banks, local-coordinate
    /// data, checkpoint slots and optional migration source regions.
    /// No raw parent handle is returned. Every region shares fencing.
    pub fn split_incremental(&mut self,geometry:IncrementalGeometry,extra:&[(u64,u64)])
        ->Result<([Region<'_,'d,D>;2],Region<'_,'d,D>,Vec<Region<'_,'d,D>>),CommitError>{
        if self.failed.get(){return Err(CommitError::Poisoned);}
        if geometry.device_blocks!=self.blocks{return Err(CommitError::Geometry);}
        let fixed=geometry.ranges();
        let mut ranges=Vec::new();
        ranges.try_reserve_exact(extra.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for &(s,n) in extra{
            let end=s.checked_add(n).ok_or(CommitError::Geometry)?;
            if n==0 || end>self.blocks ||
                fixed.iter().any(|&(p,m)|s<p+m && p<end) ||
                ranges.iter().any(|&(p,e)|s<e && p<end){
                return Err(CommitError::Geometry);
            }
            ranges.push((s,end));
        }
        let local=|s:u64,e:u64|Region{lease:&*self,start:s,end:e,absolute:false};
        let bank=|i:usize|local(fixed[i].0,fixed[i].0+fixed[i].1);
        let mut views=Vec::new();
        views.try_reserve_exact(ranges.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for (s,e) in ranges{views.push(local(s,e));}
        Ok(([bank(0),bank(1)],local(fixed[2].0,fixed[2].0+fixed[2].1),views))
    }
    /// Typed single-selector split: returns the map checkpoint separately
    /// from any additional sibling ranges. Geometry is trusted setup, not
    /// discovered from a disk header. All views share the same fence.
    pub fn split_primary(&mut self,geometry:DynamicGeometry,extra:&[(u64,u64)])
        ->Result<(Region<'_,'d,D>,Region<'_,'d,D>,Vec<Region<'_,'d,D>>),CommitError>{
        if geometry.device_blocks!=self.blocks{return Err(CommitError::Geometry);}
        let mut ranges=Vec::new();
        ranges.try_reserve_exact(extra.len().checked_add(1).ok_or(CommitError::Geometry)?)
            .map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        ranges.push(geometry.journal);ranges.extend_from_slice(extra);
        let (pool,mut regions)=self.split_dynamic(geometry.pool.0,geometry.pool.1,&ranges)?;
        let journal=regions.remove(0);Ok((pool,journal,regions))
    }
    /// One local-coordinate region for the dynamic shadow profile.
    /// Its bank locations are authenticated within that region; no
    /// separate fixed bank handles or overlapping raw view are issued.
    pub fn split_dynamic(&mut self,start:u64,blocks:u64,extra:&[(u64,u64)])
        ->Result<(Region<'_,'d,D>,Vec<Region<'_,'d,D>>),CommitError>{
        if self.failed.get(){return Err(CommitError::Poisoned);}
        let end=start.checked_add(blocks).ok_or(CommitError::Geometry)?;
        if blocks==0 || end>self.blocks{return Err(CommitError::Geometry);}
        let mut ranges=Vec::new();
        ranges.try_reserve_exact(extra.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for &(s,n) in extra{
            let e=s.checked_add(n).ok_or(CommitError::Geometry)?;
            if n==0 || e>self.blocks || (s<end && start<e) ||
                ranges.iter().any(|&(p,q)|s<q && p<e){
                return Err(CommitError::Geometry);
            }
            ranges.push((s,e));
        }
        let mut views=Vec::new();
        views.try_reserve_exact(ranges.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for (s,e) in ranges{views.push(Region{lease:self,start:s,end:e,absolute:false});}
        Ok((Region{lease:self,start,end,absolute:false},views))
    }
    /// The pool view uses absolute block coordinates; the remaining
    /// views use local coordinates (including two-block NV slots).
    /// The exclusive borrow prevents a second overlapping split.
    pub fn split(&mut self,geometry:Geometry,regions:&[(u64,u64)])
        ->Result<(Region<'_,'d,D>,Vec<Region<'_,'d,D>>),CommitError>{
        if self.failed.get(){return Err(CommitError::Poisoned);}
        let pool=geometry.region();
        if pool.end>self.blocks{return Err(CommitError::Geometry);}
        let mut ranges=Vec::new();
        ranges.try_reserve_exact(regions.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for &(start,blocks) in regions{
            let end=start.checked_add(blocks).ok_or(CommitError::Geometry)?;
            if blocks==0 || end>self.blocks || (start<pool.end && pool.start<end) ||
                ranges.iter().any(|&(a,b)|start<b && a<end){return Err(CommitError::Geometry);}
            ranges.push((start,end));
        }
        let mut views=Vec::new();
        views.try_reserve_exact(ranges.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for (start,end) in ranges{views.push(Region{lease:self,start,end,absolute:false});}
        Ok((Region{lease:self,start:pool.start,end:pool.end,absolute:true},views))
    }
}
impl<D:BlockDevice> Region<'_,'_,D>{
    pub(crate) fn matches_local(&self,device_blocks:u64,start:u64,blocks:u64)->bool{
        !self.absolute && !self.lease.failed.get() && self.lease.blocks==device_blocks &&
            self.start==start && start.checked_add(blocks)==Some(self.end)
    }
    /// Check the same exclusive parent lease as another local view.
    /// Geometry equality alone cannot establish physical identity.
    pub(crate) fn shares_local_lease(&self,other:&Region<'_,'_,D>)->bool{
        !self.absolute && !other.absolute && !self.lease.failed.get() &&
            !other.lease.failed.get() &&
            core::ptr::from_ref(self.lease).cast::<()>()==core::ptr::from_ref(other.lease).cast::<()>()
    }
    /// Keep the same bounded region but use whole-device coordinates.
    /// Useful for authenticated legacy locators; no access outside it.
    pub fn into_absolute(mut self)->Self{self.absolute=true;self}
    fn physical(&self,n:u64)->Result<u64,BlockError>{
        let p=if self.absolute{n}else{self.start.checked_add(n).ok_or(BlockError::OutOfRange)?};
        if p<self.start || p>=self.end{return Err(BlockError::OutOfRange);}
        Ok(p)
    }
    fn io<T>(&self,f:impl FnOnce(&mut D)->Result<T,BlockError>)->Result<T,BlockError>{
        if self.lease.failed.get(){return Err(BlockError::Io);}
        let result=(||{
            let mut dev=self.lease.dev.try_borrow_mut().map_err(|_|BlockError::Io)?;
            if dev.block_count()!=self.lease.blocks{return Err(BlockError::Io);}
            f(&mut **dev)
        })();
        if result.is_err(){self.lease.failed.set(true);}
        result
    }
}
impl<D:BlockDevice> BlockDevice for Region<'_,'_,D>{
    fn block_count(&self)->u64{if self.absolute{self.lease.blocks}else{self.end-self.start}}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{
        out.fill(0);let p=self.physical(n)?;
        let result=self.io(|dev|{dev.invalidate_block(p);dev.read_block(p,out)?;
            if dev.last_read_cached(){return Err(BlockError::Io);}Ok(())});
        if result.is_err(){out.fill(0);}result
    }
    fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{
        let p=self.physical(n)?;
        self.io(|dev|{dev.invalidate_block(p);dev.write_block(p,bytes)?;dev.invalidate_block(p);Ok(())})
    }
    fn flush(&mut self)->Result<(),BlockError>{self.io(|dev|dev.flush())}
}

#[cfg(test)]
mod tests{
    use super::*;
    use block_dev::MemBlockDevice;
    #[test]
    fn custody_split_rejects_aliases_and_preserves_unlent_blocks(){
        let mut disk=MemBlockDevice::new(12);
        disk.data_mut().fill(0xa5);
        {
            let mut lease=DeviceLease::new(&mut disk,12).unwrap();
            assert!(lease.split_local(&[]).is_err());
            assert!(lease.split_local(&[(1,2),(2,2)]).is_err());
            assert!(lease.split_local(&[(u64::MAX,2)]).is_err());
            assert!(lease.split_local(&[(11,2)]).is_err());
            let mut regions=lease.split_local(&[(1,2),(6,2)]).unwrap();
            assert_eq!(regions[0].write_block(2,&[0;BLOCK_SIZE]),Err(BlockError::OutOfRange));
            regions[0].write_block(1,&[0x11;BLOCK_SIZE]).unwrap();
            regions[1].write_block(0,&[0x22;BLOCK_SIZE]).unwrap();
            regions[1].flush().unwrap();
        }
        for n in 0..12{
            let value=match n{2=>0x11,6=>0x22,_=>0xa5};
            assert_eq!(&disk.data()[n*BLOCK_SIZE..(n+1)*BLOCK_SIZE],&[value;BLOCK_SIZE]);
        }
    }
    #[test]
    fn primary_geometry_excludes_whole_pool_and_map_journal(){
        assert!(DynamicGeometry::new(32,(4,20),(3,2)).is_err());
        assert!(DynamicGeometry::new(32,(4,20),(0,1)).is_err());
        assert!(DynamicGeometry::new(32,(4,20),(31,2)).is_err());
        let g=DynamicGeometry::new(32,(4,20),(0,2)).unwrap();
        let mut dev=MemBlockDevice::new(32);let mut lease=DeviceLease::new(&mut dev,32).unwrap();
        assert!(lease.split_primary(g,&[(1,2)]).is_err());
        assert!(lease.split_primary(g,&[(23,2)]).is_err());
        let (pool,journal,other)=lease.split_primary(g,&[(24,2)]).unwrap();
        assert!(pool.matches_local(32,4,20));
        assert!(journal.matches_local(32,0,2));
        assert!(other[0].matches_local(32,24,2));
        assert!(pool.shares_local_lease(&journal));
    }
    #[test]
    fn installed_dynamic_lease_excludes_checkpoint_and_other_regions(){
        let mut dev=MemBlockDevice::new(32);
        let mut lease=DeviceLease::new(&mut dev,32).unwrap();
        assert!(lease.split_dynamic(4,20,&[(3,2)]).is_err());
        assert!(lease.split_dynamic(4,20,&[(24,2),(25,2)]).is_err());
        assert!(lease.split_dynamic(u64::MAX,2,&[]).is_err());
        let (mut pool,mut extra)=lease.split_dynamic(4,20,&[(0,2),(24,2)]).unwrap();
        assert!(pool.matches_local(32,4,20));
        assert!(!pool.matches_local(32,5,20));
        assert!(!extra[0].matches_local(32,4,20));
        assert_eq!(pool.write_block(20,&[1;BLOCK_SIZE]),Err(BlockError::OutOfRange));
        extra[1].write_block(1,&[2;BLOCK_SIZE]).unwrap();
        pool.write_block(19,&[3;BLOCK_SIZE]).unwrap();
    }
    #[test]
    fn installed_incremental_geometry_binds_order_coordinates_and_lease(){
        let g=IncrementalGeometry::new(32,[(0,4),(4,4)],(8,16)).unwrap();
        let other=IncrementalGeometry::new(32,[(4,4),(0,4)],(8,16)).unwrap();
        let m=g.binding_material([1;32],[2;32],4096).unwrap();
        assert_ne!(m,other.binding_material([1;32],[2;32],4096).unwrap());
        assert_ne!(m,g.binding_material([3;32],[2;32],4096).unwrap());
        assert_ne!(m,g.binding_material([1;32],[2;32],8192).unwrap());
        let mut dev=MemBlockDevice::new(32);
        let mut dev2=MemBlockDevice::new(32);
        let mut lease=DeviceLease::new(&mut dev,32).unwrap();
        let mut lease2=DeviceLease::new(&mut dev2,32).unwrap();
        let (banks,data,_)=lease.split_incremental(g,&[]).unwrap();
        let (_,foreign,_)=lease2.split_incremental(g,&[]).unwrap();
        assert!(g.check_regions(&banks,&data).is_ok());
        assert!(other.check_regions(&banks,&data).is_err());
        assert!(g.check_regions(&banks,&foreign).is_err());
    }
    #[test]
    fn installed_lease_rejects_overlap_and_preserves_guards(){
        let mut dev=MemBlockDevice::new(32);
        dev.data_mut().fill(0xa5);
        let g=Geometry::with_payload_blocks(4,16,32,1).unwrap();
        {
            let mut lease=DeviceLease::new(&mut dev,32).unwrap();
            assert!(lease.split(g,&[(3,2)]).is_err());
            assert!(lease.split(g,&[(20,2),(21,2)]).is_err());
            let (mut pool,mut views)=lease.split(g,&[(0,2),(20,2)]).unwrap();
            let block=[0x42;BLOCK_SIZE];
            assert_eq!(pool.write_block(3,&block),Err(BlockError::OutOfRange));
            assert_eq!(pool.write_block(20,&block),Err(BlockError::OutOfRange));
            pool.write_block(4,&block).unwrap();
            views[0].write_block(1,&block).unwrap();
            views[1].write_block(0,&block).unwrap();
            assert_eq!(views[0].write_block(2,&block),Err(BlockError::OutOfRange));
            views[1].flush().unwrap();
        }
        for n in 0..32{assert_eq!(&dev.data()[n*BLOCK_SIZE..(n+1)*BLOCK_SIZE],
            &[if matches!(n,1|4|20){0x42}else{0xa5};BLOCK_SIZE]);}
    }
}
