//! Experimental immutable OTA recovery copy. Separate NV authority
//! selects the exact retained incarnation and captured root. The live
//! root authority NEVER accepts the old RootPin as its current value.
//! This is not a rollback executor, nor permission to write EFI.
use super::*;
const MAGIC:&[u8;8]=b"SOSOOR01";
const BYTES:usize=248;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RetainedRoot{
    pub anchor:OtaAnchor,
    pub allocation:EncryptedAllocation,
}
fn retention_owner(config:Config,anchor:OtaAnchor)->Result<[u8;32],Error>{
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso encrypted ota retention owner v1\0");
    h.update(config.binding()?);h.update(anchor.commitment()?);Ok(h.finalize().into())
}
impl RetainedRoot{
    fn checkpoint(self,config:Config,transaction:[u8;32])->Result<Checkpoint,Error>{
        config.check_root(self.anchor.root)?;
        self.anchor.commitment()?;
        let a=self.allocation;
        if transaction==[0;32] || self.anchor.transaction!=transaction ||
            a.pool!=config.pool || a.owner!=retention_owner(config,self.anchor)? ||
            a.owner==config.relocation_owner()? || a.birth==0 || a.volume==0 ||
            a.blocks!=config.request.physical_blocks || a.floor!=config.floor || a.guarantee!=config.guarantee{
            return Err(Error::Authentication);
        }
        let mut p=alloc::vec![0;BYTES];p[..8].copy_from_slice(MAGIC);
        p[8..40].copy_from_slice(&config.binding()?);
        p[40..72].copy_from_slice(&transaction);p[72..104].copy_from_slice(&self.anchor.location);
        p[104..112].copy_from_slice(&self.anchor.root.generation.to_le_bytes());
        p[112..144].copy_from_slice(&self.anchor.root.digest);
        p[144..176].copy_from_slice(&a.pool);p[176..208].copy_from_slice(&a.owner);
        for (i,n) in [a.birth,a.volume,a.blocks,a.floor,a.guarantee].into_iter().enumerate(){
            p[208+i*8..216+i*8].copy_from_slice(&n.to_le_bytes());
        }
        Ok(Checkpoint{revision:1,payload:p})
    }
    fn decode(config:Config,transaction:[u8;32],c:&Checkpoint)->Result<Self,Error>{
        let p=&c.payload;
        if p.len()!=BYTES || &p[..8]!=MAGIC{return Err(Error::Authentication);}
        let field=|at:usize|u64::from_le_bytes(p[at..at+8].try_into().unwrap());
        let r=config.request;
        let record=Self{anchor:OtaAnchor{transaction:p[40..72].try_into().unwrap(),
            location:p[72..104].try_into().unwrap(),
            root:RootPin{device:r.device,binding:r.binding,key_epoch:r.key_epoch,
                generation:field(104),digest:p[112..144].try_into().unwrap()}},
            allocation:EncryptedAllocation{pool:p[144..176].try_into().unwrap(),
                owner:p[176..208].try_into().unwrap(),birth:field(208),volume:field(216),
                blocks:field(224),floor:field(232),guarantee:field(240)}};
        if record.checkpoint(config,transaction)?!=*c{return Err(Error::Authentication);}
        Ok(record)
    }
}

/// Read-only historical view. Even trusted catalog code cannot write
/// through this device or compare_exchange the live root backwards.
pub struct ReadOnly<D>{device:D}
impl<D:BlockDevice> BlockDevice for ReadOnly<D>{
    fn block_count(&self)->u64{self.device.block_count()}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),block_dev::BlockError>{
        out.fill(0);if n>=self.block_count(){return Err(block_dev::BlockError::OutOfRange);}
        self.device.invalidate_block(n);
        if self.device.read_block(n,out).is_err() || self.device.last_read_cached(){
            out.fill(0);return Err(block_dev::BlockError::Io);
        }Ok(())
    }
    fn write_block(&mut self,_:u64,_:&Block)->Result<(),block_dev::BlockError>{Err(block_dev::BlockError::Io)}
    fn flush(&mut self)->Result<(),block_dev::BlockError>{Ok(())}
}
pub struct HistoricalRoot{pin:RootPin,config:Config}
impl RootAuthority for HistoricalRoot{
    fn current(&mut self)->Result<RootPin,Error>{Ok(self.pin)}
    fn compare_exchange(&mut self,_:RootPin,_:RootPin)->Result<(),Error>{Err(Error::Authentication)}
    fn physical_floor(&mut self,root:RootCommitment,blocks:u64)->Result<u64,Error>{
        let r=self.config.request;
        if root.device!=self.pin.device || root.binding!=self.pin.binding ||
            root.key_epoch!=self.pin.key_epoch || root.generation!=self.pin.generation ||
            root.layout!=r.layout || root.profile!=Profile::Catalog ||
            blocks!=r.physical_blocks || root.geometry!=Geometry::with_layout(blocks,r.layout)?.slots(){
            return Err(Error::Authentication);
        }
        Ok(self.config.floor)
    }
}

/// One explicitly provisioned independent NV index per retained OTA
/// transaction. No implicit reuse, delete, or reclaim after ambiguity.
/// An interrupted capture may be retried only after recovering unused
/// NV, the exact same live anchor, and the same classified destination.
pub struct Retention<'a,N,S>{
    journal:nv_checkpoint::Journal<'a,N,S>,config:Config,transaction:[u8;32],fenced:bool,
}
impl<'a,N:NvDigest,S:Slots> Retention<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,config:Config,transaction:[u8;32])->Result<Self,Error>{
        if transaction==[0;32] || journal.domain()!=Domain::OtaRetention ||
            journal.binding()==config.binding()? || journal.binding()==config.pool{
            return Err(Error::InvalidContext);
        }
        Ok(Self{journal,config,transaction,fenced:false})
    }
    fn check_relocation<M:NvDigest,T:Slots>(&self,reloc:&Relocation<'_,M,T>)->Result<(),Error>{
        if self.fenced || reloc.config!=self.config || self.journal.binding()==reloc.journal.binding(){
            return Err(Error::Authentication);
        }Ok(())
    }
    fn selected(&mut self)->Result<(Checkpoint,RetainedRoot),Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{let c=self.journal.current()?;
            let record=RetainedRoot::decode(self.config,self.transaction,&c)?;Ok((c,record))})();
        if result.is_err(){self.fenced=true;}result
    }
    /// Capture while the live pooled anchor is still exactly current.
    /// The caller supplies its trusted transaction authorization and
    /// independent unused retention NV. Copies are ciphertext only;
    /// each batch alternates exclusive source and destination borrows.
    pub fn capture<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        initial:[u8;32],anchor:OtaAnchor,authorized:[u8;32],copy_memory_bytes:usize)
        ->Result<RetainedRoot,Error>{
        let result=(||{
            self.check_relocation(reloc)?;
            if anchor.transaction!=self.transaction || anchor.commitment()?!=authorized{
                return Err(Error::Authentication);
            }
            self.journal.check_unused(initial)?;
            reloc.verify_ota_anchor(pool,authority,key,anchor,authorized)?;
            let config=self.config;
            let (_,selection)=reloc.selected()?;
            let source=selection.allocation.ok_or(Error::Authentication)?;
            config.check_allocation(source)?;
            let owner=retention_owner(config,anchor)?;
            let limit=(copy_memory_bytes/(core::mem::size_of::<(u64,Block)>()+
                core::mem::size_of::<(u64,&Block)>())).min(usize::try_from(source.blocks).unwrap_or(usize::MAX));
            if limit==0{return Err(Error::InvalidContext);}
            let mut pages:Vec<(u64,Block)>=Vec::new();
            pages.try_reserve_exact(limit).map_err(|_|Error::InvalidContext)?;
            let snapshot=pool.snapshot().map_err(|_|Error::Authentication)?;
            let allocation=if snapshot.volumes.iter().any(|v|v.encrypted.is_some_and(|t|t.owner==owner)){
                pool.encrypted_allocation(owner).map_err(|_|Error::Authentication)?
            }else{
                pool.create_encrypted(owner,source.blocks,config.guarantee,config.floor)
                    .map_err(|_|Error::Authentication)?
            };
            let record=RetainedRoot{anchor,allocation};
            let checkpoint=record.checkpoint(config,self.transaction)?;
            if allocation==source || pool.encrypted_allocation(source.owner).map_err(|_|Error::Authentication)?!=source{
                return Err(Error::Authentication);
            }
            let mut n=0u64;
            while n<source.blocks{
                pages.clear();
                {
                    let mut dev=pool.borrow_encrypted(source).map_err(|_|Error::Authentication)?;
                    while n<source.blocks && pages.len()<limit{
                        pages.push((n,read_fresh(&mut dev,n)?));n+=1;
                    }
                }
                {
                    let mut dev=pool.borrow_encrypted(allocation).map_err(|_|Error::Authentication)?;
                    let mut writes=Vec::new();writes.try_reserve_exact(pages.len()).map_err(|_|Error::InvalidContext)?;
                    for (n,bytes) in &pages{
                        if read_fresh(&mut dev,*n)?!=*bytes{writes.push((*n,bytes));}
                    }
                    if !writes.is_empty(){dev.write_block_batch(&writes).map_err(|_|Error::Authentication)?;}
                    dev.flush().map_err(|_|Error::Authentication)?;
                    for (n,bytes) in &pages{
                        if read_fresh(&mut dev,*n)?!=*bytes{return Err(Error::Authentication);}
                    }
                }
            }
            self.verify_copy(pool,key,record)?;
            reloc.verify_ota_anchor(pool,authority,key,anchor,authorized)?;
            self.journal.initialize(initial,&checkpoint)?;
            if self.selected()?.0!=checkpoint{return Err(Error::Authentication);}
            Ok(record)
        })();if result.is_err(){self.fenced=true;}result
    }
    fn verify_copy<P:EncryptedPool>(&self,pool:&mut P,key:&DataKey,record:RetainedRoot)->Result<(),Error>{
        if pool.encrypted_allocation(record.allocation.owner).map_err(|_|Error::Authentication)?!=record.allocation{
            return Err(Error::Authentication);
        }
        let geometry=validate_floor(self.config.request,self.config.floor)?;
        let mut dev=ReadOnly{device:pool.borrow_encrypted(record.allocation).map_err(|_|Error::Authentication)?};
        let mut root=HistoricalRoot{pin:record.anchor.root,config:self.config};
        let mut storage=Storage::attach_current(&mut dev,&mut root)?;
        if storage.geometry()!=geometry || storage.active.profile!=Profile::Catalog{return Err(Error::Authentication);}
        storage.verify_current(key,geometry.slots())?;Ok(())
    }
    /// Recover exact retained incarnation under independent NV, even
    /// after the live root has advanced. Never treat it as the live root.
    pub fn recover<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey)
        ->Result<RetainedRoot,Error>{
        let result=(||{
            self.check_relocation(reloc)?;
            let (before,record)=self.selected()?;
            let (location,selection)=reloc.selected()?;
            let live=authority.current()?;
            self.config.check_root(live)?;
            if selection.allocation.is_none() || digest(&location.payload)!=record.anchor.location ||
                live.generation<record.anchor.root.generation ||
                (live.generation==record.anchor.root.generation && live!=record.anchor.root){
                return Err(Error::Authentication);
            }
            self.verify_copy(pool,key,record)?;
            if self.selected()?.0!=before || reloc.selected()?.0!=location || authority.current()?!=live{
                return Err(Error::Authentication);
            }
            Ok(record)
        })();if result.is_err(){self.fenced=true;}result
    }
    /// Return a verified historical read-only device and authority for
    /// future restore-as-new-generation code. No write permission.
    pub fn open<'p,P:EncryptedPool+'p,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&'p mut P,authority:&mut A,key:&DataKey)
        ->Result<(ReadOnly<P::Device<'p>>,HistoricalRoot),Error>{
        let record=self.recover(reloc,pool,authority,key)?;
        let device=pool.borrow_encrypted(record.allocation).map_err(|_|Error::Authentication)?;
        Ok((ReadOnly{device},HistoricalRoot{pin:record.anchor.root,config:self.config}))
    }
}
