//! Exclusive device partitioning for experimental installed-pool setup.
//! All ranges are provisioned out of band and checked pairwise. The
//! caller must authenticate hardware identity and hold its global driver
//! lease; this is not GPT discovery. One error fences every sibling.
use super::*;
use alloc::vec::Vec;
use core::cell::{Cell,RefCell};
use block_dev::BlockError;

pub struct DeviceLease<'d,D>{dev:RefCell<&'d mut D>,blocks:u64,failed:Cell<bool>}
pub struct Region<'a,'d,D>{lease:&'a DeviceLease<'d,D>,start:u64,end:u64,absolute:bool}
impl<'d,D:BlockDevice> DeviceLease<'d,D>{
    pub fn new(dev:&'d mut D,expected_blocks:u64)->Result<Self,CommitError>{
        if expected_blocks==0 || dev.block_count()!=expected_blocks{return Err(CommitError::Geometry);}
        dev.invalidate_all();
        Ok(Self{dev:RefCell::new(dev),blocks:expected_blocks,failed:Cell::new(false)})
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
