//! Experimental immutable OTA recovery copy. Separate NV authority
//! selects the exact retained incarnation and captured root. The live
//! root authority NEVER accepts the old RootPin as its current value.
//! Offline catalog restore only; no permission to select or write EFI.
use super::*;
const MAGIC:&[u8;8]=b"SOSOOR01";
const BYTES:usize=248;
pub(super) mod receipt;
pub mod retirement;
pub mod role_migration;
pub use receipt::{RestoreReceipt,RestoreOutcome};
#[cfg(feature="a2-rollback")]
pub mod a2;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RetainedRoot{
    pub anchor:OtaAnchor,
    pub allocation:EncryptedAllocation,
}
pub(super) fn retention_owner(config:Config,anchor:OtaAnchor)->Result<[u8;32],Error>{
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso encrypted ota retention owner v1\0");
    h.update(config.binding()?);h.update(anchor.commitment()?);Ok(h.finalize().into())
}
impl RetainedRoot{
    pub(super) fn checkpoint(self,config:Config,transaction:[u8;32])->Result<Checkpoint,Error>{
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
    pub(super) fn decode(config:Config,transaction:[u8;32],c:&Checkpoint)->Result<Self,Error>{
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

// Keep the entire pool exclusively borrowed; each physical operation
// acquires exactly one classified volume loan. No simultaneous raw
// handles or writable historical view. Any I/O failure fences both.
struct RestorePool<'p,P>{
    pool:core::cell::RefCell<&'p mut P>,failed:core::cell::Cell<bool>,
}
struct RestoreDevice<'s,'p,P>{
    session:&'s RestorePool<'p,P>,allocation:EncryptedAllocation,writable:bool,
    sequence:Option<soso_storage_pool::commit::authenticated::classified::ClassifiedSequence>,
}
impl<P:EncryptedPool> RestoreDevice<'_,'_,P>{
    fn io<T>(&self,f:impl FnOnce(&mut P)->Result<T,block_dev::BlockError>)
        ->Result<T,block_dev::BlockError>{
        if self.session.failed.get(){return Err(block_dev::BlockError::Io);}
        let result=match self.session.pool.try_borrow_mut(){
            Ok(mut pool)=>f(&mut **pool),
            Err(_)=>Err(block_dev::BlockError::Io),
        };
        if result.is_err(){self.session.failed.set(true);}
        result
    }
}
impl<P:EncryptedPool> BlockDevice for RestoreDevice<'_,'_,P>{
    fn block_count(&self)->u64{self.allocation.blocks}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),block_dev::BlockError>{
        out.fill(0);
        if n>=self.block_count(){return Err(block_dev::BlockError::OutOfRange);}
        let mut sequence=self.sequence.take();
        let result=self.io(|pool|{
            if let Some(reserved)=&mut sequence{
                return pool.read_encrypted_sequence(self.allocation,reserved,n,out)
                    .map_err(|_|block_dev::BlockError::Io);
            }
            let mut dev=pool.borrow_encrypted(self.allocation).map_err(|_|block_dev::BlockError::Io)?;
            *out=read_fresh(&mut dev,n).map_err(|_|block_dev::BlockError::Io)?;
            Ok(())
        });
        if result.is_ok(){self.sequence=sequence;}
        result
    }
    fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),block_dev::BlockError>{
        self.write_block_batch(&[(n,bytes)])
    }
    fn write_block_batch(&mut self,writes:&[(u64,&Block)])->Result<(),block_dev::BlockError>{
        if !self.writable{return Err(block_dev::BlockError::Io);}
        if writes.iter().any(|(n,_)|*n>=self.block_count()){return Err(block_dev::BlockError::OutOfRange);}
        let mut sequence=self.sequence.take();
        let result=self.io(|pool|{
            if let Some(reserved)=&mut sequence{
                return pool.write_encrypted_sequence(self.allocation,reserved,writes)
                    .map_err(|_|block_dev::BlockError::Io);
            }
            let mut dev=pool.borrow_encrypted(self.allocation).map_err(|_|block_dev::BlockError::Io)?;
            dev.write_block_batch(writes)
        });
        if result.is_ok(){self.sequence=sequence;}
        result
    }
    fn begin_write_sequence(&mut self,batches:&[&[u64]])->Result<bool,block_dev::BlockError>{
        if !self.writable || self.sequence.is_some(){return Err(block_dev::BlockError::Io);}
        let sequence=self.io(|pool|pool.plan_encrypted_sequence(self.allocation,batches)
            .map_err(|_|block_dev::BlockError::Io))?;
        self.sequence=sequence;
        Ok(self.sequence.is_some())
    }
    fn finish_write_sequence(&mut self)->Result<(),block_dev::BlockError>{
        if !self.writable{return Err(block_dev::BlockError::Io);}
        let sequence=self.sequence.take();
        self.io(|pool|{
            if let Some(reserved)=sequence{
                pool.finish_encrypted_sequence(self.allocation,reserved)
                    .map_err(|_|block_dev::BlockError::Io)?;
            }
            Ok(())
        })
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{
        if !self.writable{return Ok(());}
        self.io(|pool|{
            let mut dev=pool.borrow_encrypted(self.allocation).map_err(|_|block_dev::BlockError::Io)?;
            dev.flush()
        })
    }
}

impl RetainedRoot{
    /// Authorization must come from the trusted rollback coordinator;
    /// this digest binds both exact incarnations and the live predecessor.
    pub fn restore_commitment(self,config:Config,live:RootPin)->Result<[u8;32],Error>{
        use sha2::{Digest,Sha256};
        config.check_root(live)?;
        if live.generation<=self.anchor.root.generation{return Err(Error::Authentication);}
        let checkpoint=self.checkpoint(config,self.anchor.transaction)?;
        let mut h=Sha256::new();
        h.update(b"soso ota restore successor v1\0");h.update(&checkpoint.payload);
        h.update(live.generation.to_le_bytes());h.update(live.digest);
        Ok(h.finalize().into())
    }
}

/// One explicitly provisioned independent NV index per retained OTA
/// transaction. No implicit reuse, delete, or reclaim after ambiguity.
/// An interrupted capture may be retried only after recovering unused
/// NV, the exact same live anchor, and the same classified destination.
/// Prepare the exact ciphertext copy without selecting a retention
/// journal. Caller must first prove the relevant retention authority
/// is unused and authorize the live anchor. The allocation remains
/// unselected until the caller publishes its authenticated receipt.
pub(super) fn stage_retained_copy<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
    config:Config,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
    anchor:OtaAnchor,authorized:[u8;32],copy_memory_bytes:usize)->Result<RetainedRoot,Error>{
    if reloc.config!=config{return Err(Error::Authentication);}
    reloc.verify_ota_anchor(pool,authority,key,anchor,authorized)?;
    if config.is_direct() && !matches!(pool.selector().map_err(|_|Error::Authentication)?,
        soso_storage_pool::commit::authenticated::classified::PoolSelector::Primary(_)){
        return Err(Error::Authentication);
    }
    let (_,selection)=reloc.selected()?;
    let source=selection.allocation.ok_or(Error::Authentication)?;
    config.check_allocation(source)?;
    if pool.encrypted_role(source).map_err(|_|Error::Authentication)?!=soso_storage_pool::EncryptedRole::Unclassified{
        return Err(Error::Authentication);
    }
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
        pool.create_retained(owner,source.blocks,config.guarantee,config.floor)
            .map_err(|_|Error::Authentication)?
    };
    if config.is_direct() && pool.encrypted_role(allocation).map_err(|_|Error::Authentication)?
        !=soso_storage_pool::EncryptedRole::Retention{
        return Err(Error::Authentication);
    }
    let record=RetainedRoot{anchor,allocation};
    record.checkpoint(config,anchor.transaction)?;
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
    verify_retained_copy(config,pool,key,record)?;
    reloc.verify_ota_anchor(pool,authority,key,anchor,authorized)?;
    Ok(record)
}

/// Borrow the already authenticated historical allocation read-only.
/// Internal caller must verify the selected retention receipt first.
pub(super) fn open_verified_retained<'p,P:EncryptedPool+'p>(config:Config,pool:&'p mut P,
    record:RetainedRoot)->Result<(ReadOnly<P::Device<'p>>,HistoricalRoot),Error>{
    let device=pool.borrow_encrypted(record.allocation).map_err(|_|Error::Authentication)?;
    Ok((ReadOnly{device},HistoricalRoot{pin:record.anchor.root,config}))
}

/// Verify the historical ciphertext graph, never select it as live.
pub(super) fn verify_retained_copy<P:EncryptedPool>(config:Config,pool:&mut P,key:&DataKey,record:RetainedRoot)->Result<(),Error>{
    if pool.encrypted_allocation(record.allocation.owner).map_err(|_|Error::Authentication)?!=record.allocation{
        return Err(Error::Authentication);
    }
    let geometry=validate_floor(config.request,config.floor)?;
    let mut dev=ReadOnly{device:pool.borrow_encrypted(record.allocation).map_err(|_|Error::Authentication)?};
    let mut root=HistoricalRoot{pin:record.anchor.root,config:config};
    let mut storage=Storage::attach_current(&mut dev,&mut root)?;
    if storage.geometry()!=geometry || storage.active.profile!=Profile::Catalog{return Err(Error::Authentication);}
    storage.verify_current(key,geometry.slots())?;Ok(())
}

// Write the retained catalog as the successor of `expected`. The caller
// has authenticated the retention receipt and the live allocation. The
// root CAS is the last step, after every durability barrier: an authority
// which refuses it leaves a complete but unselected graph.
fn write_restored_catalog<P:EncryptedPool,A:RootAuthority>(config:Config,pool:&mut P,
    authority:&mut A,key:&DataKey,record:RetainedRoot,live:EncryptedAllocation,expected:RootPin)
    ->Result<RootPin,Error>{
    let geometry=validate_floor(config.request,config.floor)?;
    let session=RestorePool{pool:core::cell::RefCell::new(pool),failed:core::cell::Cell::new(false)};
    let mut src=RestoreDevice{session:&session,allocation:record.allocation,writable:false,sequence:None};
    let mut dst=RestoreDevice{session:&session,allocation:live,writable:true,sequence:None};
    let mut historical=HistoricalRoot{pin:record.anchor.root,config};
    let mut root=PooledAuthority{root:authority,request:config.request,allocation:live};
    let mut source=Storage::attach_current(&mut src,&mut historical)?;
    let mut target=Storage::attach_current(&mut dst,&mut root)?;
    target.restore_catalog_from(&mut root,key,&mut source,&mut historical,
        record.anchor.root,expected,geometry.slots(),config.floor)
}

pub struct Retention<'a,N,S>{
    pub(super) journal:nv_checkpoint::Journal<'a,N,S>,pub(super) config:Config,pub(super) transaction:[u8;32],fenced:bool,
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
            let record=stage_retained_copy(self.config,reloc,pool,authority,key,anchor,authorized,copy_memory_bytes)?;
            let checkpoint=record.checkpoint(self.config,self.transaction)?;
            self.journal.initialize(initial,&checkpoint)?;
            if self.selected()?.0!=checkpoint{return Err(Error::Authentication);}
            Ok(record)
        })();if result.is_err(){self.fenced=true;}result
    }
    /// Initial direct-catalog retention on the already selected Primary
    /// format. A lost response from NV_Extend is resolved by reading the
    /// selected record, never recapturing or rewriting selected history.
    /// The live root must still be exactly generation one, and the
    /// independently authorized location/anchor must still be current.
    pub fn resume_initial_direct<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        initial:[u8;32],anchor:OtaAnchor,authorized:[u8;32],copy_memory_bytes:usize)
        ->Result<RetainedRoot,Error>{
        if anchor.root.generation!=1{return Err(Error::Authentication);}
        self.resume_direct_capture(reloc,pool,authority,key,initial,anchor,authorized,copy_memory_bytes)
    }

    /// The inventory must select the exact transaction intention before
    /// calling this sibling-only entry. A lost capture response recovers
    /// the authenticated allocation; an already selected copy is never
    /// rewritten. Unlike baseline genesis, later roots are permitted.
    pub(super) fn resume_direct_capture<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        initial:[u8;32],anchor:OtaAnchor,authorized:[u8;32],copy_memory_bytes:usize)
        ->Result<RetainedRoot,Error>{
        let result=(||{
            self.check_relocation(reloc)?;
            if !self.config.is_direct() ||
                anchor.transaction!=self.transaction || anchor.commitment()?!=authorized ||
                !matches!(pool.selector().map_err(|_|Error::Authentication)?,
                    soso_storage_pool::commit::authenticated::classified::PoolSelector::Primary(_)){
                return Err(Error::Authentication);
            }
            reloc.verify_ota_anchor(pool,authority,key,anchor,authorized)?;
            let selected=self.journal.current_or_unused(initial)?;
            let record=if let Some(c)=selected{
                let record=RetainedRoot::decode(self.config,self.transaction,&c)?;
                if record.anchor!=anchor || pool.encrypted_role(record.allocation)
                    .map_err(|_|Error::Authentication)?!=soso_storage_pool::EncryptedRole::Retention{
                    return Err(Error::Authentication);
                }
                if self.recover(reloc,pool,authority,key)?!=record || self.journal.current()?!=c{
                    return Err(Error::Authentication);
                }
                record
            }else{
                self.capture(reloc,pool,authority,key,initial,anchor,authorized,copy_memory_bytes)?
            };
            if record.anchor!=anchor || pool.encrypted_role(record.allocation)
                .map_err(|_|Error::Authentication)?!=soso_storage_pool::EncryptedRole::Retention{
                return Err(Error::Authentication);
            }
            reloc.verify_ota_anchor(pool,authority,key,anchor,authorized)?;
            if self.selected()?.1!=record{return Err(Error::Authentication);}
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    fn verify_copy<P:EncryptedPool>(&self,pool:&mut P,key:&DataKey,record:RetainedRoot)->Result<(),Error>{
        verify_retained_copy(self.config,pool,key,record)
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
    /// Internal catalog writer only, invoked with RecordingRoot by
    /// restore_recorded. Never expose a second unjournaled OTA entrypoint.
    /// Does not select a kernel, write EFI or reclaim retention.
    fn restore_catalog_inner<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        expected:RootPin,authorized:[u8;32])->Result<RootPin,Error>{
        let result=(||{
            let record=self.recover(reloc,pool,authority,key)?;
            let config=self.config;
            if record.restore_commitment(config,expected)?!=authorized ||
                authority.current()?!=expected{return Err(Error::Authentication);}
            let (before,selected)=self.selected()?;
            let (location,selection)=reloc.selected()?;
            let live=selection.allocation.ok_or(Error::Authentication)?;
            config.check_allocation(live)?;
            if selected!=record || live==record.allocation ||
                digest(&location.payload)!=record.anchor.location ||
                pool.encrypted_allocation(live.owner).map_err(|_|Error::Authentication)?!=live{
                return Err(Error::Authentication);
            }
            let pin=write_restored_catalog(config,pool,authority,key,record,live,expected)?;
            if self.selected()?.0!=before || reloc.selected()?.0!=location ||
                authority.current()?!=pin || expected.generation.checked_add(1)!=Some(pin.generation){
                return Err(Error::Authentication);
            }
            Ok(pin)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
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
