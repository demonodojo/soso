//! Exclusive block view of a classified encrypted allocation. The upper
//! encrypted storage protocol still authenticates every record and its
//! root independently. No raw device access, implicit reprovisioning or
//! reclamation. Fixed logical geometry; sparse physical allocation.
use super::*;
use block_dev::{Block,BlockDevice,BlockError};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct EncryptedAllocation{pub pool:[u8;32],pub owner:[u8;32],pub birth:u64,pub volume:VolumeId,pub blocks:u64,pub floor:u64,pub guarantee:u64}

impl<D:DataIo,A:MapAuthority> AuthenticatedSession<D,A>{
    pub fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)->Result<EncryptedAllocation,CommitError>{
        let pin=self.pin()?;let birth=pin.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let mut a=self.candidate()?;
        let mut id=1u64;for &used in a.volumes.keys(){if used>id{break;}if used==id{id=id.checked_add(1).ok_or(CommitError::Allocation(crate::Error::NoSpace))?;}}
        a.create_volume(id,blocks).map_err(CommitError::Allocation)?;
        a.set_policy(id,crate::Policy{limit:blocks,guarantee}).map_err(CommitError::Allocation)?;
        a.mark_encrypted(id,crate::EncryptedTag{owner,birth,floor}).map_err(CommitError::Allocation)?;
        self.apply_inner(pin,a,&[])?;
        Ok(EncryptedAllocation{pool:pin.binding,owner,birth,volume:id,blocks,floor,guarantee})
    }
    pub fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>{
        let pin=self.pin()?;
        let (&id,v)=self.session.active.allocator.volumes.iter().find(|(_,v)|v.encrypted.is_some_and(|t|t.owner==owner)).ok_or(CommitError::Corrupt)?;
        Ok(EncryptedAllocation{pool:pin.binding,owner,birth:v.encrypted.ok_or(CommitError::Corrupt)?.birth,volume:id,blocks:v.capacity,floor:v.encrypted.ok_or(CommitError::Corrupt)?.floor,guarantee:v.policy.guarantee})
    }
    pub fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<EncryptedDevice<'_,D,A>,CommitError>{
        if self.encrypted_allocation(loc.owner)?!=loc{return Err(CommitError::Conflict);}
        Ok(EncryptedDevice{pool:self,loc,failed:false})
    }
}

pub struct EncryptedDevice<'a,D:DataIo,A:MapAuthority>{pool:&'a mut AuthenticatedSession<D,A>,loc:EncryptedAllocation,failed:bool}
impl<D:DataIo,A:MapAuthority> EncryptedDevice<'_,D,A>{
    fn ready(&self)->Result<(),CommitError>{
        if self.failed || self.pool.encrypted_allocation(self.loc.owner)?!=self.loc{return Err(CommitError::Poisoned);}Ok(())
    }
    fn write(&mut self,n:u64,bytes:&Block)->Result<(),CommitError>{
        self.ready()?;let pin=self.pool.pin()?;let mut a=self.pool.candidate()?;
        let old=a.translate(self.loc.volume,n).map_err(CommitError::Allocation)?;
        if old.is_some(){
            // Allocate a replacement from the old free map before release.
            if a.shared_free_blocks()==0{return Err(CommitError::Allocation(crate::Error::NoSpace));}
            let physical=*a.free.keys().next().ok_or(CommitError::Allocation(crate::Error::NoSpace))?;
            a.release_range(self.loc.volume,n,1).map_err(CommitError::Allocation)?;
            a.restore_extent(self.loc.volume,crate::Extent{logical:n,physical,blocks:1}).map_err(CommitError::Allocation)?;
        }else{a.allocate(self.loc.volume,n,1,1).map_err(CommitError::Allocation)?;}
        self.pool.apply_inner(pin,a,&[NewBlock{volume:self.loc.volume,logical:n,data:bytes}])?;Ok(())
    }
}
impl<D:DataIo,A:MapAuthority> BlockDevice for EncryptedDevice<'_,D,A>{
    fn block_count(&self)->u64{self.loc.blocks}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{
        out.fill(0);if n>=self.loc.blocks{return Err(BlockError::OutOfRange);}
        let result=self.ready().and_then(|_|self.pool.session.read(self.loc.volume,n,out));
        if result.is_err(){out.fill(0);self.failed=true;}result.map_err(|_|BlockError::Io)
    }
    fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{
        if n>=self.loc.blocks{return Err(BlockError::OutOfRange);}
        let result=self.write(n,bytes);if result.is_err(){self.failed=true;}result.map_err(|_|BlockError::Io)
    }
    fn flush(&mut self)->Result<(),BlockError>{self.ready().map_err(|_|BlockError::Io)}
}
