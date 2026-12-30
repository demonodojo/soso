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
        a.mark_encrypted(id,crate::EncryptedTag{owner,birth,floor,role:crate::EncryptedRole::Unclassified}).map_err(CommitError::Allocation)?;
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


/// Prepare all replacements from the candidate's ORIGINAL free map,
/// after charging newly allocated holes against quota and guarantees.
/// Never recycle a block released by this very batch, even when its
/// old logical owner was also overwritten. All errors precede I/O.
pub(super) fn prepare_batch(a:&mut Allocator,id:VolumeId,writes:&[(u64,&Block)])
    ->Result<(),CommitError>{
    let mut logical=Vec::new();
    logical.try_reserve_exact(writes.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
    logical.extend(writes.iter().map(|(n,_)|*n));
    prepare_addresses(a,id,logical)
}
pub(super) fn prepare_addresses(a:&mut Allocator,id:VolumeId,mut logical:Vec<u64>)
    ->Result<(),CommitError>{
    logical.sort_unstable();
    if logical.windows(2).any(|p|p[0]==p[1]){return Err(CommitError::InvalidDataWrite);}
    let mut replacements=Vec::new();
    replacements.try_reserve_exact(logical.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
    for n in logical{
        if a.translate(id,n).map_err(CommitError::Allocation)?.is_some(){
            replacements.push(n);
        }else{
            a.allocate(id,n,1,1).map_err(CommitError::Allocation)?;
        }
    }
    let count=u64::try_from(replacements.len()).map_err(|_|CommitError::InvalidDataWrite)?;
    // A replacement may transiently borrow its OWN unused guarantee,
    // because the old mapping will be retired by the same atomic map
    // publication. It cannot consume another volume's guarantee.
    // The exclusive candidate is never visible mid-transaction.
    let own=a.usage(id).map_err(CommitError::Allocation)?;
    let available=a.shared_free_blocks().checked_add(own.policy.guarantee.saturating_sub(own.used))
        .ok_or(CommitError::Allocation(crate::Error::InvalidPolicy))?;
    if count>available{return Err(CommitError::Allocation(crate::Error::ReservedSpace));}
    let mut targets=Vec::new();
    targets.try_reserve_exact(replacements.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
    for (&start,&len) in &a.free{
        let needed=count-targets.len() as u64;
        for offset in 0..len.min(needed){targets.push(start+offset);}
        if targets.len()==replacements.len(){break;}
    }
    if targets.len()!=replacements.len(){return Err(CommitError::Allocation(crate::Error::NoSpace));}
    for (n,physical) in replacements.into_iter().zip(targets){
        a.release_range(id,n,1).map_err(CommitError::Allocation)?;
        a.restore_extent(id,crate::Extent{logical:n,physical,blocks:1}).map_err(CommitError::Allocation)?;
    }
    Ok(())
}

pub struct EncryptedDevice<'a,D:DataIo,A:MapAuthority>{pool:&'a mut AuthenticatedSession<D,A>,loc:EncryptedAllocation,failed:bool}
impl<D:DataIo,A:MapAuthority> EncryptedDevice<'_,D,A>{
    fn ready(&self)->Result<(),CommitError>{
        if self.failed || self.pool.encrypted_allocation(self.loc.owner)?!=self.loc{return Err(CommitError::Poisoned);}Ok(())
    }
    fn write_batch(&mut self,writes:&[(u64,&Block)])->Result<(),CommitError>{
        self.ready()?;
        if writes.is_empty(){return Ok(());}
        let pin=self.pool.pin()?;let mut a=self.pool.candidate()?;
        prepare_batch(&mut a,self.loc.volume,writes)?;
        let mut blocks=Vec::new();
        blocks.try_reserve_exact(writes.len()).map_err(|_|CommitError::Allocation(crate::Error::NoSpace))?;
        for &(n,data) in writes{blocks.push(NewBlock{volume:self.loc.volume,logical:n,data});}
        self.pool.apply_inner(pin,a,&blocks)?;Ok(())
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
        self.write_block_batch(&[(n,bytes)])
    }
    fn write_block_batch(&mut self,writes:&[(u64,&Block)])->Result<(),BlockError>{
        if writes.iter().any(|(n,_)|*n>=self.loc.blocks){return Err(BlockError::OutOfRange);}
        let result=self.write_batch(writes);if result.is_err(){self.failed=true;}result.map_err(|_|BlockError::Io)
    }
    fn flush(&mut self)->Result<(),BlockError>{self.ready().map_err(|_|BlockError::Io)}
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn encrypted_batch_can_borrow_only_its_own_unused_guarantee(){
        let mut a=Allocator::new(0,12).unwrap();
        a.create_volume(1,8).unwrap();a.create_volume(2,4).unwrap();
        a.set_policy(1,crate::Policy{limit:8,guarantee:8}).unwrap();
        a.set_policy(2,crate::Policy{limit:4,guarantee:4}).unwrap();
        a.allocate(1,0,4,1).unwrap();
        let old=Allocator::restore(0,12,&a.snapshot()).unwrap();
        assert_eq!(a.shared_free_blocks(),0);
        let before=a.translate(1,0).unwrap();
        // One new hole and two replacements; all can use the unused
        // guarantee of volume 1, but volume 2 remains fully reserved.
        prepare_batch(&mut a,1,&[(0,&[1;DATA_BLOCK_BYTES]),(1,&[2;DATA_BLOCK_BYTES]),
            (4,&[3;DATA_BLOCK_BYTES])]).unwrap();
        assert_ne!(a.translate(1,0).unwrap(),before);
        assert_eq!(a.usage(1).unwrap().used,5);
        assert_eq!(a.reserved_free_blocks(),7);
        assert_eq!(a.shared_free_blocks(),0);
        validate_transition(&old,&a).unwrap();
        let mut b=Allocator::restore(0,12,&a.snapshot()).unwrap();
        // Three remaining guaranteed blocks belong to volume 1, not
        // volume 2; the latter cannot spend them as CoW headroom.
        b.allocate(2,0,4,1).unwrap();
        assert_eq!(b.shared_free_blocks(),0);
        assert_eq!(prepare_batch(&mut b,2,&[(0,&[4;DATA_BLOCK_BYTES])]),
            Err(CommitError::Allocation(crate::Error::ReservedSpace)));
    }
}
