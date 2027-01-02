//! Classified offline primary loans. Incarnations are exact, including
//! owner, birth, policy and volume ID. SOSPXP01 remains a distinct selector.
//! No generic encrypted deletion is introduced here.
use super::*;
use super::super::super::encrypted::{self,EncryptedAllocation};
use super::update::Joint;
use block_dev::BlockError;

impl<D:BlockDevice,A:PrimaryAuthority> Primary<D,A>{
    pub fn create_encrypted(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)
        ->Result<EncryptedAllocation,CommitError>{
        self.create_role(owner,blocks,guarantee,floor,crate::EncryptedRole::Unclassified)
    }
    /// Explicit new retention incarnation. Existing allocations can
    /// never be reclassified by this operation.
    pub fn create_retained(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64)
        ->Result<EncryptedAllocation,CommitError>{
        self.create_role(owner,blocks,guarantee,floor,crate::EncryptedRole::Retention)
    }
    fn create_role(&mut self,owner:[u8;32],blocks:u64,guarantee:u64,floor:u64,role:crate::EncryptedRole)
        ->Result<EncryptedAllocation,CommitError>{
        let pin=self.pin()?;
        if owner==[0;32] || owner==pin.device{return Err(CommitError::InvalidDataWrite);}
        let birth=pin.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let mut a=clone_map(&self.active)?;
        let id=free_id(&a)?;
        a.create_volume(id,blocks).map_err(CommitError::Allocation)?;
        a.set_policy(id,crate::Policy{limit:blocks,guarantee}).map_err(CommitError::Allocation)?;
        a.mark_encrypted(id,crate::EncryptedTag{owner,birth,floor,role}).map_err(CommitError::Allocation)?;
        self.publish_inner(pin,a,&[],None,None)?;
        Ok(EncryptedAllocation{pool:pin.pool,owner,birth,volume:id,blocks,floor,guarantee})
    }
    pub fn encrypted_allocation(&self,owner:[u8;32])->Result<EncryptedAllocation,CommitError>{
        let pin=self.pin()?;
        if owner==[0;32] || owner==pin.device{return Err(CommitError::InvalidDataWrite);}
        let (&id,v)=self.active.volumes.iter().find(|(_,v)|v.encrypted.is_some_and(|t|t.owner==owner))
            .ok_or(CommitError::Corrupt)?;
        let tag=v.encrypted.ok_or(CommitError::Corrupt)?;
        Ok(EncryptedAllocation{pool:pin.pool,owner,birth:tag.birth,volume:id,blocks:v.capacity,
            floor:tag.floor,guarantee:v.policy.guarantee})
    }
    pub fn encrypted_role(&self,loc:EncryptedAllocation)->Result<crate::EncryptedRole,CommitError>{
        if self.encrypted_allocation(loc.owner)?!=loc{return Err(CommitError::Conflict);}
        self.active.volumes.get(&loc.volume).and_then(|v|v.encrypted).map(|t|t.role).ok_or(CommitError::Corrupt)
    }
    pub fn borrow_encrypted(&mut self,loc:EncryptedAllocation)->Result<PrimaryEncryptedDevice<'_,D,A>,CommitError>{
        if self.encrypted_allocation(loc.owner)?!=loc{return Err(CommitError::Conflict);}
        Ok(PrimaryEncryptedDevice{pool:self,loc,failed:false,sequence:None})
    }

    /// Reauthenticate the entire selected primary graph and require the
    /// separately provisioned map journal binding to differ from every
    /// external authority participating in reclamation. Physical NV
    /// handle/slot independence is also a provisioner responsibility.
    pub fn verify_reclaim_context(&mut self,expected:PrimaryPin,external:&[[u8;32]])
        ->Result<(),CommitError>{
        if self.pin()?!=expected{return Err(CommitError::Conflict);}
        let map=self.authority.checkpoint_binding().ok_or(CommitError::Conflict)?;
        if map==[0;32] || external.contains(&map){return Err(CommitError::Conflict);}
        for (i,binding) in external.iter().enumerate(){
            if *binding==[0;32] || external[..i].contains(binding){return Err(CommitError::Conflict);}
        }
        self.audit()?;
        if self.pin()?!=expected{return Err(CommitError::Conflict);}
        Ok(())
    }

    // Offline role migration for the exact historical incarnation.
    // The upper layer MUST authenticate an already selected RetainedRoot
    // and the independent live location and authorize the exact plan.
    // This does not create, copy, delete or change any payload mapping.
    fn legacy_retention_candidate(&self,expected:PrimaryPin,active:EncryptedAllocation,
        retained:EncryptedAllocation)->Result<Allocator,CommitError>{
        if self.pin()?!=expected || active.owner==retained.owner || active.volume==retained.volume ||
            self.encrypted_role(active)?!=crate::EncryptedRole::Unclassified ||
            self.encrypted_role(retained)?!=crate::EncryptedRole::Unclassified{
            return Err(CommitError::Conflict);
        }
        let mut candidate=clone_map(&self.active)?;
        let v=candidate.volumes.get_mut(&retained.volume).ok_or(CommitError::Corrupt)?;
        if v.used==0{return Err(CommitError::Conflict);}
        let tag=v.encrypted.as_mut().ok_or(CommitError::Corrupt)?;
        tag.role=crate::EncryptedRole::Retention;
        validate_transition(&self.active,&candidate)?;
        Ok(candidate)
    }

    /// Preview only; no mutation or authority advance. The caller must
    /// derive both incarnations from authenticated OTA and location
    /// records, not from caller-supplied volume IDs.
    pub fn preview_legacy_retention_role(&mut self,expected:PrimaryPin,active:EncryptedAllocation,
        retained:EncryptedAllocation)->Result<PrimaryPin,CommitError>{
        self.audit()?;
        let candidate=self.legacy_retention_candidate(expected,active,retained)?;
        let plan=super::update::successor_plan(&mut self.dev,&self.authority,expected,&self.active,candidate,None)?;
        if plan.pin.extents!=expected.extents || self.authority.current_primary()?!=expected{
            self.fenced=true;return Err(CommitError::Conflict);
        }
        Ok(plan.pin)
    }

    /// Trusted offline publication; no generic role setter. A durable,
    /// independently authorized migration intent must select these exact
    /// allocations and pins before the caller invokes this method.
    pub fn publish_legacy_retention_role(&mut self,expected:PrimaryPin,active:EncryptedAllocation,
        retained:EncryptedAllocation,next:PrimaryPin)->Result<(),CommitError>{
        let candidate=self.legacy_retention_candidate(expected,active,retained)?;
        if self.preview_legacy_retention_role(expected,active,retained)?!=next{
            return Err(CommitError::Conflict);
        }
        let actual=self.publish_inner(expected,candidate,&[],None,Some(next))?;
        if actual!=next || self.encrypted_role(active)?!=crate::EncryptedRole::Unclassified ||
            self.encrypted_role(retained)?!=crate::EncryptedRole::Retention{
            self.fenced=true;return Err(CommitError::Corrupt);
        }
        Ok(())
    }

    // Narrow removal path. A caller must hold all external OTA authority
    // leases and authenticate retirement, exclusion of consumers, and
    // the exact selected publication intent before calling publish.
    // Generic candidate publication cannot remove either incarnation.
    fn retention_candidate(&self,expected:PrimaryPin,active:EncryptedAllocation,retained:EncryptedAllocation)
        ->Result<(Allocator,u64),CommitError>{
        if self.pin()?!=expected || active.owner==retained.owner || active.volume==retained.volume ||
            self.encrypted_role(active)?!=crate::EncryptedRole::Unclassified ||
            self.encrypted_role(retained)?!=crate::EncryptedRole::Retention{
            return Err(CommitError::Conflict);
        }
        let mut candidate=clone_map(&self.active)?;
        let v=candidate.volumes.remove(&retained.volume).ok_or(CommitError::Corrupt)?;
        if v.used==0{return Err(CommitError::Conflict);}
        let released=v.used;
        for e in v.extents.values(){candidate.return_run(e.physical,e.blocks);}
        validate_transition(&self.active,&candidate)?;
        Ok((candidate,released))
    }
    /// Read-only deterministic successor preview, no disk write or NV
    /// advance. The count is released payload blocks, not net pool free
    /// space or a promise of physical sanitization.
    pub fn preview_retention_reclaim(&mut self,expected:PrimaryPin,active:EncryptedAllocation,retained:EncryptedAllocation)
        ->Result<(PrimaryPin,u64),CommitError>{
        self.audit()?;
        let (candidate,released)=self.retention_candidate(expected,active,retained)?;
        let plan=super::update::successor_plan(&mut self.dev,&self.authority,expected,&self.active,candidate,None)?;
        if self.authority.current_primary()?!=expected{self.fenced=true;return Err(CommitError::Conflict);}
        Ok((plan.pin,released))
    }
    /// Publish only the previously authorized exact retained successor.
    /// No generic delete, no promotion of an old unclassified volume.
    /// Trusted caller MUST have durably selected the intent containing
    /// this exact transition using an independent OTA authority.
    pub fn publish_retention_reclaim(&mut self,expected:PrimaryPin,active:EncryptedAllocation,
        retained:EncryptedAllocation,next:PrimaryPin,released:u64)->Result<(),CommitError>{
        let (candidate,count)=self.retention_candidate(expected,active,retained)?;
        if count!=released || self.preview_retention_reclaim(expected,active,retained)?!=(next,released){
            return Err(CommitError::Conflict);
        }
        let actual=self.publish_inner(expected,candidate,&[],None,Some(next))?;
        if actual!=next || self.encrypted_allocation(active.owner)?!=active ||
            self.active.volumes.contains_key(&retained.volume) ||
            self.active.volumes.values().any(|v|v.encrypted.is_some_and(|t|t.owner==retained.owner)){
            self.fenced=true;return Err(CommitError::Corrupt);
        }
        Ok(())
    }

    pub fn stage_registry(&mut self,owner:[u8;32],bytes:&[u8])->Result<RegistryAllocation,CommitError>{
        let pin=self.pin()?;
        if owner==[0;32] || owner==pin.device || bytes.is_empty(){return Err(CommitError::InvalidDataWrite);}
        let birth=pin.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?;
        let count=bytes.len().div_ceil(BLOCK_SIZE);
        let blocks=u64::try_from(count).map_err(|_|CommitError::Geometry)?;
        let mut a=clone_map(&self.active)?;
        if blocks>a.shared_free_blocks(){return Err(CommitError::Allocation(crate::Error::ReservedSpace));}
        let id=free_id(&a)?;
        a.create_volume(id,blocks).map_err(CommitError::Allocation)?;
        let mut logical=0;
        while logical<blocks{
            let run=*a.free.values().next().ok_or(CommitError::Allocation(crate::Error::NoSpace))?;
            let n=run.min(blocks-logical);
            a.allocate(id,logical,n,1).map_err(CommitError::Allocation)?;logical+=n;
        }
        a.mark_registry(id,crate::RegistryTag{owner,birth}).map_err(CommitError::Allocation)?;
        let mut pages=Vec::new();pages.try_reserve_exact(count).map_err(|_|ImageError::TooLarge)?;
        for chunk in bytes.chunks(BLOCK_SIZE){
            let mut page=[0;BLOCK_SIZE];page[..chunk.len()].copy_from_slice(chunk);pages.push(page);
        }
        let mut writes=Vec::new();writes.try_reserve_exact(count).map_err(|_|ImageError::TooLarge)?;
        for (i,page) in pages.iter().enumerate(){writes.push(NewBlock{volume:id,logical:i as u64,data:page});}
        self.publish_inner(pin,a,&writes,None,None)?;
        Ok(RegistryAllocation{pool:pin.pool,owner,birth,volume:id,blocks})
    }
    fn check_registry(&self,loc:RegistryAllocation)->Result<(),CommitError>{
        let pin=self.pin()?;
        if loc.pool!=pin.pool || loc.owner==[0;32] || loc.owner==pin.device ||
            loc.volume==pin.metadata_volume || loc.birth>pin.generation{return Err(CommitError::Conflict);}
        let v=self.active.volumes.get(&loc.volume).ok_or(CommitError::Conflict)?;
        if v.registry!=Some(crate::RegistryTag{owner:loc.owner,birth:loc.birth}) ||
            v.capacity!=loc.blocks || v.used!=loc.blocks{return Err(CommitError::Conflict);}
        Ok(())
    }
    pub fn read_registry(&mut self,loc:RegistryAllocation,len:usize)->Result<Vec<u8>,CommitError>{
        self.check_registry(loc)?;
        if len==0 || u64::try_from(len.div_ceil(BLOCK_SIZE)).ok()!=Some(loc.blocks){
            return Err(CommitError::Conflict);
        }
        let mut out=Vec::new();out.try_reserve_exact(len).map_err(|_|ImageError::TooLarge)?;
        let mut page=[0;BLOCK_SIZE];
        for i in 0..loc.blocks{
            self.read_inner(loc.volume,i,&mut page)?;
            let n=(len-out.len()).min(BLOCK_SIZE);out.extend_from_slice(&page[..n]);
            if page[n..].iter().any(|b|*b!=0){return Err(CommitError::Corrupt);}
        }
        Ok(out)
    }

    /// Same trusted offline registry reclamation contract as Dynamic:
    /// the caller holds and authenticates the independent registry
    /// selector, its exact selected allocation and contents, or proves
    /// unused genesis for keep=None. Never invoke after ambiguous NV.
    /// No encrypted or primary-metadata allocation can be removed here.
    pub fn reclaim_registries(&mut self,owner:[u8;32],keep:Option<RegistryAllocation>)
        ->Result<u64,CommitError>{
        let pin=self.pin()?;
        if owner==[0;32] || owner==pin.device{return Err(CommitError::InvalidDataWrite);}
        if let Some(loc)=keep{
            if loc.owner!=owner{return Err(CommitError::Conflict);}
            self.check_registry(loc)?;
        }
        let mut a=clone_map(&self.active)?;
        let mut dead=Vec::new();
        for (&id,v) in &a.volumes{
            if id!=pin.metadata_volume && v.registry.is_some_and(|t|t.owner==owner) &&
                !keep.is_some_and(|k|k.volume==id){
                dead.try_reserve(1).map_err(|_|ImageError::TooLarge)?;dead.push(id);
            }
        }
        if dead.is_empty(){return Ok(0);}
        let mut blocks=0u64;
        for id in dead{
            blocks=blocks.checked_add(a.used_blocks(id).map_err(CommitError::Allocation)?).ok_or(CommitError::Geometry)?;
            a.remove_registry(id).map_err(CommitError::Allocation)?;
        }
        self.publish_inner(pin,a,&[],None,None)?;
        Ok(blocks)
    }
}

// Simulate all map successors without touching physical storage. Only
// metadata pages still reachable in the simulated selected generation
// are retained; actual payload is irrelevant to address-only admission.
struct DryDisk<'a,D>{dev:&'a mut D,pages:Vec<(u64,Block)>,cached:bool}
impl<D:BlockDevice> DryDisk<'_,D>{
    fn install(&mut self,plan:&mut Plan)->Result<(),CommitError>{
        let v=plan.candidate.volumes.get(&plan.pin.metadata_volume).ok_or(CommitError::Corrupt)?;
        self.pages.retain(|(address,_)|{
            let p=plan.pin.start+*address;
            v.extents.values().any(|e|p>=e.physical && p-e.physical<e.blocks)
        });
        self.pages.try_reserve(plan.pages.len()).map_err(|_|ImageError::TooLarge)?;
        for (address,page) in plan.pages.drain(..){
            match self.pages.binary_search_by_key(&address,|p|p.0){
                Ok(_)=>return Err(CommitError::Corrupt),
                Err(i)=>self.pages.insert(i,(address,page)),
            }
        }
        Ok(())
    }
}
impl<D:BlockDevice> BlockDevice for DryDisk<'_,D>{
    fn block_count(&self)->u64{self.dev.block_count()}
    fn read_block(&mut self,address:u64,out:&mut Block)->Result<(),BlockError>{
        self.cached=false;
        if let Ok(i)=self.pages.binary_search_by_key(&address,|p|p.0){
            *out=self.pages[i].1;return Ok(());
        }
        self.dev.read_block(address,out)?;
        self.cached=self.dev.last_read_cached();Ok(())
    }
    fn write_block(&mut self,_:u64,_:&Block)->Result<(),BlockError>{Err(BlockError::Io)}
    fn flush(&mut self)->Result<(),BlockError>{Err(BlockError::Io)}
    fn invalidate_block(&mut self,address:u64){self.dev.invalidate_block(address);}
    fn last_read_cached(&self)->bool{self.cached}
}
struct Batch{addresses:Vec<u64>,prior:PrimaryPin,next:PrimaryPin}
enum Sequence{
    /// The normal case: one map transition, and so one advance of the
    /// authority, selects every batch when the sequence is finished.
    Joint(Joint),
    /// One transition per batch. For a pool so full that the batches only
    /// fit one after another, each reusing what the previous one retired,
    /// and for sequences that write the same address more than once.
    Batched{pending:Vec<Batch>,final_pin:PrimaryPin},
}
/// Opaque exact admission across short classified loans. It cannot be
/// cloned or replayed after a failed batch; no physical write occurs
/// during planning.
pub(crate) struct PrimarySequence{allocation:EncryptedAllocation,state:Option<Sequence>}
impl<D:BlockDevice,A:PrimaryAuthority> Primary<D,A>{
    pub(crate) fn plan_encrypted_sequence(&mut self,loc:EncryptedAllocation,batches:&[&[u64]])
        ->Result<PrimarySequence,CommitError>{
        let mut dev=self.borrow_encrypted(loc)?;
        if let Err(e)=dev.admit(batches){
            if matches!(e,CommitError::Io|CommitError::Corrupt|CommitError::Conflict|CommitError::Poisoned){
                dev.pool.fenced=true;
            }
            return Err(e);
        }
        Ok(PrimarySequence{allocation:loc,state:dev.sequence.take()})
    }
    pub(crate) fn write_encrypted_sequence(&mut self,loc:EncryptedAllocation,token:&mut PrimarySequence,
        writes:&[(u64,&Block)])->Result<(),CommitError>{
        let state=token.state.take().ok_or(CommitError::Conflict)?;
        if loc!=token.allocation{return Err(CommitError::Conflict);}
        let mut dev=self.borrow_encrypted(loc)?;
        dev.sequence=Some(state);
        dev.write_batch(writes)?;
        token.state=dev.sequence.take();Ok(())
    }
    pub(crate) fn read_encrypted_sequence(&mut self,loc:EncryptedAllocation,token:&mut PrimarySequence,
        n:u64,out:&mut Block)->Result<(),CommitError>{
        out.fill(0);
        let state=token.state.take().ok_or(CommitError::Conflict)?;
        if loc!=token.allocation{return Err(CommitError::Conflict);}
        let mut dev=self.borrow_encrypted(loc)?;
        dev.sequence=Some(state);
        dev.read(n,out)?;
        token.state=dev.sequence.take();Ok(())
    }
    pub(crate) fn finish_encrypted_sequence(&mut self,loc:EncryptedAllocation,mut token:PrimarySequence)
        ->Result<(),CommitError>{
        let state=token.state.take().ok_or(CommitError::Conflict)?;
        if loc!=token.allocation{return Err(CommitError::Conflict);}
        let mut dev=self.borrow_encrypted(loc)?;
        dev.sequence=Some(state);dev.finish()
    }
}
pub struct PrimaryEncryptedDevice<'a,D:BlockDevice,A:PrimaryAuthority>{
    pool:&'a mut Primary<D,A>,loc:EncryptedAllocation,failed:bool,sequence:Option<Sequence>,
}
impl<D:BlockDevice,A:PrimaryAuthority> PrimaryEncryptedDevice<'_,D,A>{
    fn ready(&self)->Result<(),CommitError>{
        if self.failed || self.pool.encrypted_allocation(self.loc.owner)?!=self.loc{return Err(CommitError::Poisoned);}
        Ok(())
    }
    fn admit(&mut self,batches:&[&[u64]])->Result<(),CommitError>{
        self.ready()?;
        if self.sequence.is_some(){return Err(CommitError::Conflict);}
        self.pool.audit()?;
        let initial=self.pool.pin()?;
        if batches.iter().flat_map(|b|b.iter()).any(|&n|n>=self.loc.blocks){
            return Err(CommitError::InvalidDataWrite);
        }
        let sequence=match self.plan_joint(initial,batches)?{
            Some(joint)=>Sequence::Joint(joint),
            None=>self.plan_batches(initial,batches)?,
        };
        if self.pool.authority.current_primary()?!=initial{
            self.pool.fenced=true;return Err(CommitError::Conflict);
        }
        self.sequence=Some(sequence);Ok(())
    }
    // None when the batches need one transition each, or nothing at all.
    fn plan_joint(&mut self,initial:PrimaryPin,batches:&[&[u64]])->Result<Option<Joint>,CommitError>{
        let full=|e:&CommitError|matches!(e,
            CommitError::Allocation(crate::Error::NoSpace|crate::Error::ReservedSpace));
        let mut pending=Vec::new();pending.try_reserve_exact(batches.len()).map_err(|_|ImageError::TooLarge)?;
        let mut logical=Vec::new();
        for batch in batches.iter().rev().filter(|b|!b.is_empty()){
            let mut addresses=Vec::new();addresses.try_reserve_exact(batch.len()).map_err(|_|ImageError::TooLarge)?;
            addresses.extend_from_slice(batch);pending.push(addresses);
            logical.try_reserve(batch.len()).map_err(|_|ImageError::TooLarge)?;
            logical.extend_from_slice(batch);
        }
        logical.sort_unstable();
        if logical.is_empty() || logical.windows(2).any(|p|p[0]==p[1]){return Ok(None);}
        let mut a=clone_map(&self.pool.active)?;
        match encrypted::prepare_addresses(&mut a,self.loc.volume,logical){
            Err(e) if full(&e)=>return Ok(None),
            other=>other?,
        }
        validate_transition(&self.pool.active,&a)?;
        let pool=&mut *self.pool;
        let plan=match super::update::successor_plan(&mut pool.dev,&pool.authority,initial,&pool.active,a,
            Some(self.loc.volume)){
            Err(e) if full(&e)=>return Ok(None),
            other=>other?,
        };
        Ok(Some(Joint{pending,prior:initial,plan,staged:Vec::new()}))
    }
    fn plan_batches(&mut self,initial:PrimaryPin,batches:&[&[u64]])->Result<Sequence,CommitError>{
        let mut prior=initial;
        let mut active=clone_map(&self.pool.active)?;
        let mut pending=Vec::new();pending.try_reserve_exact(batches.len()).map_err(|_|ImageError::TooLarge)?;
        {
            let mut dry=DryDisk{dev:&mut self.pool.dev,pages:Vec::new(),cached:false};
            for &batch in batches{
                if batch.is_empty(){continue;}
                let mut addresses=Vec::new();addresses.try_reserve_exact(batch.len()).map_err(|_|ImageError::TooLarge)?;
                addresses.extend_from_slice(batch);
                let mut logical=Vec::new();logical.try_reserve_exact(batch.len()).map_err(|_|ImageError::TooLarge)?;
                logical.extend_from_slice(batch);
                let mut a=clone_map(&active)?;
                encrypted::prepare_addresses(&mut a,self.loc.volume,logical)?;
                validate_transition(&active,&a)?;
                let mut plan=super::update::successor_plan(&mut dry,&self.pool.authority,prior,&active,a,Some(self.loc.volume))?;
                dry.install(&mut plan)?;
                pending.push(Batch{addresses,prior,next:plan.pin});
                prior=plan.pin;active=plan.candidate;
            }
        }
        pending.reverse();Ok(Sequence::Batched{pending,final_pin:prior})
    }
    fn read(&mut self,n:u64,out:&mut Block)->Result<(),CommitError>{
        self.ready()?;
        match &self.sequence{
            Some(Sequence::Joint(joint))=>self.pool.read_staged(joint,self.loc.volume,n,out),
            _=>self.pool.read_inner(self.loc.volume,n,out),
        }
    }
    fn write_batch(&mut self,writes:&[(u64,&Block)])->Result<(),CommitError>{
        self.ready()?;
        if writes.is_empty(){return Ok(());}
        if let Some(Sequence::Joint(joint))=&mut self.sequence{
            return self.pool.stage_batch(joint,self.loc.volume,writes);
        }
        let prior=self.pool.pin()?;
        let admitted=if let Some(Sequence::Batched{pending,..})=&self.sequence{
            let batch=pending.last().ok_or(CommitError::Conflict)?;
            if batch.prior!=prior || !batch.addresses.iter().copied().eq(writes.iter().map(|(n,_)|*n)){
                return Err(CommitError::Conflict);
            }
            Some(batch.next)
        }else{None};
        let mut a=clone_map(&self.pool.active)?;
        encrypted::prepare_batch(&mut a,self.loc.volume,writes)?;
        let mut blocks=Vec::new();blocks.try_reserve_exact(writes.len()).map_err(|_|ImageError::TooLarge)?;
        for &(logical,data) in writes{blocks.push(NewBlock{volume:self.loc.volume,logical,data});}
        self.pool.publish_inner(prior,a,&blocks,Some(self.loc.volume),admitted)?;
        if let Some(Sequence::Batched{pending,..})=&mut self.sequence{pending.pop();}
        Ok(())
    }
    fn finish(&mut self)->Result<(),CommitError>{
        self.ready()?;
        match self.sequence.take(){
            None=>{},
            Some(Sequence::Joint(joint))=>{self.pool.publish_joint(joint)?;},
            Some(Sequence::Batched{pending,final_pin})=>{
                if !pending.is_empty() || self.pool.pin()?!=final_pin ||
                    self.pool.authority.current_primary()?!=final_pin{return Err(CommitError::Conflict);}
            },
        }
        Ok(())
    }
}
impl<D:BlockDevice,A:PrimaryAuthority> BlockDevice for PrimaryEncryptedDevice<'_,D,A>{
    fn block_count(&self)->u64{self.loc.blocks}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{
        out.fill(0);if n>=self.loc.blocks{return Err(BlockError::OutOfRange);}
        let r=self.read(n,out);
        if r.is_err(){self.failed=true;out.fill(0);}r.map_err(|_|BlockError::Io)
    }
    fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{self.write_block_batch(&[(n,bytes)])}
    fn write_block_batch(&mut self,writes:&[(u64,&Block)])->Result<(),BlockError>{
        if writes.iter().any(|(n,_)|*n>=self.loc.blocks){return Err(BlockError::OutOfRange);}
        let r=self.write_batch(writes);if r.is_err(){self.failed=true;}r.map_err(|_|BlockError::Io)
    }
    // A write outside a sequence is durable when it returns. Within a
    // joint one nothing is selected, and so nothing can be lost, before
    // finish_write_sequence flushes and reads back all of it.
    fn flush(&mut self)->Result<(),BlockError>{self.ready().map_err(|_|BlockError::Io)}
    fn begin_write_sequence(&mut self,batches:&[&[u64]])->Result<bool,BlockError>{
        let r=self.admit(batches);
        if matches!(r,Err(CommitError::Io|CommitError::Corrupt|CommitError::Conflict|CommitError::Poisoned)){
            self.failed=true;self.pool.fenced=true;
        }
        r.map(|_|true).map_err(|_|BlockError::Io)
    }
    fn finish_write_sequence(&mut self)->Result<(),BlockError>{
        let r=self.finish();if r.is_err(){self.failed=true;}r.map_err(|_|BlockError::Io)
    }
}
