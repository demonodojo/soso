//! Explicit irreversible retirement of an OTA retention selector.
//! This is the durable first half of reclamation: historical open,
//! restore and recapture cease to be authorized after the tombstone
//! is selected. Physical reclamation requires a separate exact primary
//! successor intent and independently selected completion receipt.
//! An independent provisioner must establish that no boot/recovery
//! consumer needs this copy and approve an exact terminal decision.
//! PairVerified, absence of an EFI file, or age alone are not grants.
use super::*;
use soso_storage_pool::commit::authenticated::{MapPin,PIN_BYTES as MAP_PIN_BYTES,
    classified::PoolSelector,dynamic::primary::{PrimaryPin,PRIMARY_PIN_BYTES}};

const GRANT_MAGIC:&[u8;8]=b"SOSOTG01";
const GRANT_BYTES:usize=208;
const RETIRED_MAGIC:&[u8;8]=b"SOSORT01";
const RETIRED_BYTES:usize=8+BYTES+40+96;

/// Prepare the exact checkpoint for a SEPARATE retirement authority.
/// This pure function does not authorize or initialize NV. decision
/// binds the independently validated terminal boot/inventory policy.
/// Provisioning that authority remains outside this storage module.
pub fn prepare_grant(config:Config,retained:RetainedRoot,retention_binding:[u8;32],
    expected_live:RootPin,decision:[u8;32])->Result<Checkpoint,Error>{
    let prior=retained.checkpoint(config,retained.anchor.transaction)?;
    config.check_root(expected_live)?;
    if retention_binding==[0;32] || decision==[0;32] ||
        expected_live.generation<=retained.anchor.root.generation{
        return Err(Error::Authentication);
    }
    let mut p=Vec::new();p.try_reserve_exact(GRANT_BYTES).map_err(|_|Error::InvalidContext)?;
    p.extend_from_slice(GRANT_MAGIC);
    for field in [config.binding()?,retained.anchor.transaction,retention_binding,digest(&prior.payload),decision]{
        p.extend_from_slice(&field);
    }
    p.extend_from_slice(&expected_live.generation.to_le_bytes());p.extend_from_slice(&expected_live.digest);
    Ok(Checkpoint{revision:1,payload:p})
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RetiredRoot{
    pub retained:RetainedRoot,
    pub live:RootPin,
    pub decision:[u8;32],
    pub grant_binding:[u8;32],
    pub grant_digest:[u8;32],
}
impl RetiredRoot{
    fn checkpoint(self,config:Config,transaction:[u8;32],retention_binding:[u8;32])->Result<Checkpoint,Error>{
        let prior=self.retained.checkpoint(config,transaction)?;
        let grant=prepare_grant(config,self.retained,retention_binding,self.live,self.decision)?;
        if self.grant_binding==[0;32] || self.grant_binding==retention_binding ||
            self.grant_digest!=digest(&grant.payload){return Err(Error::Authentication);}
        let mut p=Vec::new();p.try_reserve_exact(RETIRED_BYTES).map_err(|_|Error::InvalidContext)?;
        p.extend_from_slice(RETIRED_MAGIC);p.extend_from_slice(&prior.payload);
        p.extend_from_slice(&self.live.generation.to_le_bytes());p.extend_from_slice(&self.live.digest);
        for field in [self.decision,self.grant_binding,self.grant_digest]{p.extend_from_slice(&field);}
        Ok(Checkpoint{revision:2,payload:p})
    }
    fn decode(config:Config,transaction:[u8;32],retention_binding:[u8;32],c:&Checkpoint)->Result<Self,Error>{
        let p=&c.payload;
        if c.revision!=2 || p.len()!=RETIRED_BYTES || &p[..8]!=RETIRED_MAGIC{return Err(Error::Authentication);}
        let at=8+BYTES;
        let retained=RetainedRoot::decode(config,transaction,&Checkpoint{revision:1,payload:p[8..at].to_vec()})?;
        let r=config.request;
        let record=Self{retained,live:RootPin{device:r.device,binding:r.binding,key_epoch:r.key_epoch,
            generation:u64::from_le_bytes(p[at..at+8].try_into().unwrap()),
            digest:p[at+8..at+40].try_into().unwrap()},
            decision:p[at+40..at+72].try_into().unwrap(),grant_binding:p[at+72..at+104].try_into().unwrap(),
            grant_digest:p[at+104..at+136].try_into().unwrap()};
        if record.checkpoint(config,transaction,retention_binding)?!=*c{return Err(Error::Authentication);}
        Ok(record)
    }
}

/// Read-only, authenticated identity evidence for a future reclamation
/// transaction. Fields are private; this is deliberately not a generic
/// deletion token, a persisted role tag, or proof of a completed free.
/// Reacquire and reauthenticate all authorities under exclusive leases
/// before any future mutation, rather than replaying this value.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ReclaimCandidate{
    retired:RetiredRoot,active:EncryptedAllocation,map:PoolSelector,
    retention_binding:[u8;32],location_binding:[u8;32],
}
impl ReclaimCandidate{
    pub fn retained(&self)->EncryptedAllocation{self.retired.retained.allocation}
    pub fn active(&self)->EncryptedAllocation{self.active}
    pub fn map(&self)->PoolSelector{self.map}
    pub fn retired(&self)->RetiredRoot{self.retired}
    /// Pure preview for independent authorization of an exact intent.
    /// No map mutation, deletion right or NV initialization.
    pub fn reclamation_commitment(&self,config:Config,binding:[u8;32])->Result<[u8;32],Error>{
        let intent=ReclaimIntent{candidate:*self,binding};
        Ok(digest(&intent.checkpoint(config)?.payload))
    }
}

// SOSORI01 remains byte-for-byte compatible with canonical MapPin.
// SOSORI02 selects a full SOSPXP01 pin. Neither decoder guesses a
// digest format from length, nor changes a persisted intent in place.
const INTENT_MAGIC:&[u8;8]=b"SOSORI01";
const PRIMARY_INTENT_MAGIC:&[u8;8]=b"SOSORI02";
const INTENT_FIXED:usize=208;
const INTENT_PREFIX:usize=INTENT_FIXED+MAP_PIN_BYTES;
const PRIMARY_INTENT_PREFIX:usize=INTENT_FIXED+PRIMARY_PIN_BYTES;

/// Durable precondition for reclamation, NOT a completed receipt.
/// Revision 1 selects the exact predecessor map, active allocation,
/// retired allocation, live root and independent terminal grant.
/// Future removal must bind a new map successor before releasing space.
/// This profile intentionally exposes no generic encrypted-volume delete.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ReclaimIntent{candidate:ReclaimCandidate,binding:[u8;32]}
impl ReclaimIntent{
    pub fn candidate(&self)->ReclaimCandidate{self.candidate}
    pub fn binding(&self)->[u8;32]{self.binding}
    fn checkpoint(self,config:Config)->Result<Checkpoint,Error>{
        let c=self.candidate;
        config.check_allocation(c.active)?;
        let retained=c.retained();
        if c.map.binding()!=config.pool || c.map.generation()<c.active.birth ||
            c.map.generation()<retained.birth || c.active.owner==retained.owner ||
            c.active.volume==retained.volume{
            return Err(Error::Authentication);
        }
        let identities=[config.binding()?,config.pool,config.request.binding,config.source,[0;32]];
        let authorities=[self.binding,c.retention_binding,c.location_binding,c.retired.grant_binding];
        for (i,binding) in authorities.iter().enumerate(){
            if identities.contains(binding) || authorities[..i].contains(binding){return Err(Error::Authentication);}
        }
        let tombstone=c.retired.checkpoint(config,c.retired.retained.anchor.transaction,c.retention_binding)?;
        let (magic,prefix)=match c.map{
            PoolSelector::Canonical(_)=>(INTENT_MAGIC,INTENT_PREFIX),
            PoolSelector::Primary(_)=>(PRIMARY_INTENT_MAGIC,PRIMARY_INTENT_PREFIX),
        };
        let len=prefix.checked_add(RETIRED_BYTES).ok_or(Error::InvalidContext)?;
        if len>nv_checkpoint::MAX_PAYLOAD{return Err(Error::InvalidContext);}
        let mut p=Vec::new();p.try_reserve_exact(len).map_err(|_|Error::InvalidContext)?;
        p.extend_from_slice(magic);
        for field in [self.binding,c.retention_binding,c.location_binding,c.active.pool,c.active.owner]{
            p.extend_from_slice(&field);
        }
        for field in [c.active.birth,c.active.volume,c.active.blocks,c.active.floor,c.active.guarantee]{
            p.extend_from_slice(&field.to_le_bytes());
        }
        match c.map{
            PoolSelector::Canonical(pin)=>p.extend_from_slice(&pin.encode().map_err(|_|Error::Authentication)?),
            PoolSelector::Primary(pin)=>p.extend_from_slice(&pin.encode().map_err(|_|Error::Authentication)?),
        }
        p.extend_from_slice(&tombstone.payload);
        if p.len()!=len{return Err(Error::Authentication);}
        Ok(Checkpoint{revision:1,payload:p})
    }
    fn decode(config:Config,transaction:[u8;32],binding:[u8;32],c:&Checkpoint)->Result<Self,Error>{
        let p=&c.payload;
        if c.revision!=1{return Err(Error::Authentication);}
        let (prefix,map)=if p.starts_with(INTENT_MAGIC) && p.len()==INTENT_PREFIX+RETIRED_BYTES{
            (INTENT_PREFIX,PoolSelector::Canonical(MapPin::decode(&p[INTENT_FIXED..INTENT_PREFIX])
                .map_err(|_|Error::Authentication)?))
        }else if p.starts_with(PRIMARY_INTENT_MAGIC) && p.len()==PRIMARY_INTENT_PREFIX+RETIRED_BYTES{
            (PRIMARY_INTENT_PREFIX,PoolSelector::Primary(PrimaryPin::decode(&p[INTENT_FIXED..PRIMARY_INTENT_PREFIX])
                .map_err(|_|Error::Authentication)?))
        }else{return Err(Error::Authentication);};
        if p[8..40]!=binding{return Err(Error::Authentication);}
        let field=|at:usize|u64::from_le_bytes(p[at..at+8].try_into().unwrap());
        let retention_binding=p[40..72].try_into().unwrap();
        let retired=RetiredRoot::decode(config,transaction,retention_binding,
            &Checkpoint{revision:2,payload:p[prefix..].to_vec()})?;
        let candidate=ReclaimCandidate{retired,retention_binding,location_binding:p[72..104].try_into().unwrap(),
            active:EncryptedAllocation{pool:p[104..136].try_into().unwrap(),owner:p[136..168].try_into().unwrap(),
                birth:field(168),volume:field(176),blocks:field(184),floor:field(192),guarantee:field(200)},
            map};
        let intent=Self{candidate,binding};
        if intent.checkpoint(config)?!=*c{return Err(Error::Authentication);}Ok(intent)
    }
}

const PUBLICATION_MAGIC:&[u8;8]=b"SOSORP01";
const COMPLETION_MAGIC:&[u8;8]=b"SOSORC01";
const PUBLICATION_HEADER:usize=16+PRIMARY_PIN_BYTES;
const PUBLICATION_BYTES:usize=PUBLICATION_HEADER+PRIMARY_INTENT_PREFIX+RETIRED_BYTES;

/// Exact pre-authorized primary-map transition. The predecessor
/// intent is embedded byte for byte. Released counts payload blocks
/// returned to the allocator, not a net free-space delta or erasure.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ReclaimPublication{intent:ReclaimIntent,next:PrimaryPin,released:u64}
impl ReclaimPublication{
    pub fn intent(&self)->ReclaimIntent{self.intent}
    pub fn successor(&self)->PrimaryPin{self.next}
    pub fn released_blocks(&self)->u64{self.released}
    fn external_bindings(&self)->[[u8;32];4]{
        let c=self.intent.candidate;
        [self.intent.binding,c.retention_binding,c.location_binding,c.retired.grant_binding]
    }
    fn prior(&self)->Result<PrimaryPin,Error>{
        match self.intent.candidate.map{
            PoolSelector::Primary(pin)=>Ok(pin),
            _=>Err(Error::Authentication),
        }
    }
    fn checkpoint(self,config:Config,completed:bool)->Result<Checkpoint,Error>{
        let prior=self.prior()?;
        prior.successor(self.next).map_err(|_|Error::Authentication)?;
        if prior.volumes.checked_sub(1)!=Some(self.next.volumes) ||
            self.released==0 || self.released>self.intent.candidate.retained().blocks{
            return Err(Error::Authentication);
        }
        let intent=self.intent.checkpoint(config)?;
        if !intent.payload.starts_with(PRIMARY_INTENT_MAGIC) || PUBLICATION_BYTES>nv_checkpoint::MAX_PAYLOAD{
            return Err(Error::InvalidContext);
        }
        let mut p=Vec::new();p.try_reserve_exact(PUBLICATION_BYTES).map_err(|_|Error::InvalidContext)?;
        p.extend_from_slice(if completed{COMPLETION_MAGIC}else{PUBLICATION_MAGIC});
        p.extend_from_slice(&self.released.to_le_bytes());
        p.extend_from_slice(&self.next.encode().map_err(|_|Error::Authentication)?);
        p.extend_from_slice(&intent.payload);
        if p.len()!=PUBLICATION_BYTES{return Err(Error::Authentication);}
        Ok(Checkpoint{revision:if completed{3}else{2},payload:p})
    }
    pub fn commitment(&self,config:Config)->Result<[u8;32],Error>{
        Ok(digest(&self.checkpoint(config,false)?.payload))
    }
    pub(super) fn decode(config:Config,transaction:[u8;32],binding:[u8;32],c:&Checkpoint)
        ->Result<(Self,bool),Error>{
        let p=&c.payload;
        let completed=match c.revision{2=>false,3=>true,_=>return Err(Error::Authentication)};
        if p.len()!=PUBLICATION_BYTES ||
            !p.starts_with(if completed{COMPLETION_MAGIC}else{PUBLICATION_MAGIC}){
            return Err(Error::Authentication);
        }
        let record=Self{
            intent:ReclaimIntent::decode(config,transaction,binding,
                &Checkpoint{revision:1,payload:p[PUBLICATION_HEADER..].to_vec()})?,
            next:PrimaryPin::decode(&p[16..PUBLICATION_HEADER]).map_err(|_|Error::Authentication)?,
            released:u64::from_le_bytes(p[8..16].try_into().unwrap()),
        };
        if record.checkpoint(config,completed)?!=*c{return Err(Error::Authentication);}
        Ok((record,completed))
    }
}

impl<N:NvDigest,S:Slots> Retention<'_,N,S>{
    fn check_grant<R:NvDigest,U:Slots>(&self,grant:&nv_checkpoint::Journal<'_,R,U>)->Result<(),Error>{
        if self.fenced || grant.domain()!=Domain::OtaRetire ||
            [self.journal.binding(),self.config.binding()?,self.config.pool,
                self.config.request.binding,self.config.source,[0;32]].contains(&grant.binding()){
            return Err(Error::Authentication);
        }
        Ok(())
    }

    /// Retire the exact retained incarnation, only while the independently
    /// approved successor catalog is current and both graphs verify.
    /// The caller holds all exclusive leases and an independent durable
    /// decision excluding every boot/recovery consumer of this copy.
    /// Once the tombstone commits, old retention records cannot open.
    /// Ambiguous errors require reopen, never a repeated CAS.
    pub fn retire<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        grant:&mut nv_checkpoint::Journal<'_,R,U>,expected_live:RootPin,decision:[u8;32])
        ->Result<RetiredRoot,Error>{
        let result=(||{
            self.check_relocation(reloc)?;self.check_grant(grant)?;
            if grant.binding()==reloc.journal.binding() || authority.current()?!=expected_live{
                return Err(Error::Authentication);
            }
            let (before,retained)=self.selected()?;
            let approved=prepare_grant(self.config,retained,self.journal.binding(),expected_live,decision)?;
            if grant.current()?!=approved{return Err(Error::Authentication);}
            if self.recover(reloc,pool,authority,key)?!=retained{return Err(Error::Authentication);}
            let (location,selection)=reloc.selected()?;
            let live=selection.allocation.ok_or(Error::Authentication)?;
            self.config.check_allocation(live)?;
            if live==retained.allocation || live.owner==retained.allocation.owner ||
                live.volume==retained.allocation.volume ||
                digest(&location.payload)!=retained.anchor.location{return Err(Error::Authentication);}
            {
                let (mut device,mut root)=reloc.attach_pooled(pool,authority)?;
                let mut storage=Storage::attach_current(&mut device,&mut root)?;
                let geometry=validate_floor(self.config.request,self.config.floor)?;
                storage.verify_current(key,geometry.slots())?;
            }
            let record=RetiredRoot{retained,live:expected_live,decision,grant_binding:grant.binding(),
                grant_digest:digest(&approved.payload)};
            let next=record.checkpoint(self.config,self.transaction,self.journal.binding())?;
            if self.selected()?.0!=before || reloc.selected()?.0!=location ||
                authority.current()?!=expected_live || grant.current()?!=approved{
                return Err(Error::Authentication);
            }
            self.journal.compare_exchange(&before,&next)?;
            if self.journal.current()?!=next || grant.current()?!=approved ||
                reloc.selected()?.0!=location || authority.current()?!=expected_live{
                return Err(Error::Authentication);
            }
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Resolve the distinct active and retained incarnations from their
    /// respective selected authorities, never from a caller-selected
    /// volume ID. The retirement owner is domain-separated and checked
    /// by RetiredRoot::decode; the actual classified map must agree with
    /// both complete allocations (owner, birth, volume, policy).
    /// The current grant binds an exact live generation, not later ones.
    /// No map, root, allocation or NV state is mutated.
    pub fn inspect_reclamation<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        grant:&mut nv_checkpoint::Journal<'_,R,U>)->Result<ReclaimCandidate,Error>{
        let result=(||{
            self.check_relocation(reloc)?;self.check_grant(grant)?;
            if grant.binding()==reloc.journal.binding(){return Err(Error::Authentication);}
            let retired=self.retired(grant)?;
            if authority.current()?!=retired.live{return Err(Error::Authentication);}
            let (location,selection)=reloc.selected()?;
            let active=selection.allocation.ok_or(Error::Authentication)?;
            self.config.check_allocation(active)?;
            let retained=retired.retained.allocation;
            let map=pool.selector().map_err(|_|Error::Authentication)?;
            if map.binding()!=self.config.pool || digest(&location.payload)!=retired.retained.anchor.location ||
                active.volume==retained.volume || active.owner==retained.owner ||
                pool.encrypted_allocation(active.owner).map_err(|_|Error::Authentication)?!=active ||
                pool.encrypted_allocation(retained.owner).map_err(|_|Error::Authentication)?!=retained{
                return Err(Error::Authentication);
            }
            {
                let (mut device,mut root)=reloc.attach_pooled(pool,authority)?;
                let mut storage=Storage::attach_current(&mut device,&mut root)?;
                let geometry=validate_floor(self.config.request,self.config.floor)?;
                storage.verify_current(key,geometry.slots())?;
            }
            self.verify_copy(pool,key,retired.retained)?;
            if self.retired(grant)?!=retired || reloc.selected()?.0!=location ||
                authority.current()?!=retired.live || pool.selector().map_err(|_|Error::Authentication)?!=map{
                return Err(Error::Authentication);
            }
            Ok(ReclaimCandidate{retired,active,map,retention_binding:self.journal.binding(),
                location_binding:reloc.journal.binding()})
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Persist the exact authenticated predecessor on a SEPARATELY
    /// provisioned NV journal. The authorized digest must have been
    /// independently approved after candidate inspection. No physical
    /// free, root advance or map change occurs in this operation.
    pub fn record_reclaim_intent<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        grant:&mut nv_checkpoint::Journal<'_,R,U>,journal:&mut nv_checkpoint::Journal<'_,Q,V>,
        initial:[u8;32],authorized:[u8;32])->Result<ReclaimIntent,Error>{
        let result=(||{
            if journal.domain()!=Domain::OtaReclaim{return Err(Error::Authentication);}
            let candidate=self.inspect_reclamation(reloc,pool,authority,key,grant)?;
            let intent=ReclaimIntent{candidate,binding:journal.binding()};
            let checkpoint=intent.checkpoint(self.config)?;
            if digest(&checkpoint.payload)!=authorized{return Err(Error::Authentication);}
            journal.check_unused(initial)?;
            if self.inspect_reclamation(reloc,pool,authority,key,grant)?!=candidate{
                return Err(Error::Authentication);
            }
            journal.initialize(initial,&checkpoint)?;
            if journal.current()?!=checkpoint ||
                self.inspect_reclamation(reloc,pool,authority,key,grant)?!=candidate{
                return Err(Error::Authentication);
            }
            Ok(intent)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Reopen an intent after an ambiguous initialization. It is valid
    /// only for the exact still-selected map and both authenticated
    /// allocations. A later map or live-root advance is NOT authorization
    /// to replay this intent against a different incarnation.
    pub fn recover_reclaim_intent<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        grant:&mut nv_checkpoint::Journal<'_,R,U>,journal:&mut nv_checkpoint::Journal<'_,Q,V>)
        ->Result<ReclaimIntent,Error>{
        let result=(||{
            if journal.domain()!=Domain::OtaReclaim{return Err(Error::Authentication);}
            let checkpoint=journal.current()?;
            let intent=ReclaimIntent::decode(self.config,self.transaction,journal.binding(),&checkpoint)?;
            if self.inspect_reclamation(reloc,pool,authority,key,grant)?!=intent.candidate ||
                journal.current()?!=checkpoint{return Err(Error::Authentication);}
            Ok(intent)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Reauthenticate the revision-1 intent, both catalogs and roles,
    /// then compute the exact successor without any physical writes.
    /// No legacy or unclassified retained allocation can be reclaimed.
    pub fn preview_reclaim_publication<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        grant:&mut nv_checkpoint::Journal<'_,R,U>,journal:&mut nv_checkpoint::Journal<'_,Q,V>)
        ->Result<ReclaimPublication,Error>{
        let result=(||{
            let intent=self.recover_reclaim_intent(reloc,pool,authority,key,grant,journal)?;
            let c=intent.candidate;
            let PoolSelector::Primary(prior)=c.map else{return Err(Error::Authentication);};
            let (next,released)=pool.preview_retention_reclaim(prior,c.active,c.retained())
                .map_err(|_|Error::Authentication)?;
            let record=ReclaimPublication{intent,next,released};
            record.checkpoint(self.config,false)?;
            pool.verify_reclaim_context(prior,&record.external_bindings()).map_err(|_|Error::Authentication)?;
            if self.recover_reclaim_intent(reloc,pool,authority,key,grant,journal)?!=intent{
                return Err(Error::Authentication);
            }
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// The external coordinator approves the preview's exact commitment.
    /// Revision 2 must be selected BEFORE a pool-map CAS can free blocks.
    /// After an ambiguous error reopen every authority; no retry here.
    pub fn record_reclaim_publication<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        grant:&mut nv_checkpoint::Journal<'_,R,U>,journal:&mut nv_checkpoint::Journal<'_,Q,V>,
        authorized:[u8;32])->Result<ReclaimPublication,Error>{
        let result=(||{
            let record=self.preview_reclaim_publication(reloc,pool,authority,key,grant,journal)?;
            if record.commitment(self.config)?!=authorized{return Err(Error::Authentication);}
            let old=record.intent.checkpoint(self.config)?;
            let next=record.checkpoint(self.config,false)?;
            if journal.current()?!=old{return Err(Error::Authentication);}
            journal.compare_exchange(&old,&next)?;
            if journal.current()?!=next || pool.selector().map_err(|_|Error::Authentication)?!=record.intent.candidate.map{
                return Err(Error::Authentication);
            }
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    // After publication the retained graph is deliberately unavailable.
    // Instead authenticate the exact successor, verify absence of the
    // old ID AND owner, and authenticate the unchanged live catalog and
    // external decision again. Never infer success from ENOENT alone.
    fn verify_reclaimed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        grant:&mut nv_checkpoint::Journal<'_,R,U>,record:ReclaimPublication)->Result<(),Error>{
        self.check_relocation(reloc)?;self.check_grant(grant)?;
        let c=record.intent.candidate;let retained=c.retained();
        pool.verify_reclaim_context(record.next,&record.external_bindings()).map_err(|_|Error::Authentication)?;
        if self.journal.binding()!=c.retention_binding || reloc.journal.binding()!=c.location_binding ||
            self.retired(grant)?!=c.retired || authority.current()?!=c.retired.live ||
            pool.selector().map_err(|_|Error::Authentication)?!=PoolSelector::Primary(record.next){
            return Err(Error::Authentication);
        }
        let (location,selection)=reloc.selected()?;
        if selection.allocation!=Some(c.active) || digest(&location.payload)!=c.retired.retained.anchor.location ||
            pool.encrypted_allocation(c.active.owner).map_err(|_|Error::Authentication)?!=c.active ||
            pool.snapshot().map_err(|_|Error::Authentication)?.volumes.iter().any(|v|
                v.id==retained.volume || v.encrypted.is_some_and(|t|t.owner==retained.owner)){
            return Err(Error::Authentication);
        }
        {
            let (mut device,mut root)=reloc.attach_pooled(pool,authority)?;
            let mut storage=Storage::attach_current(&mut device,&mut root)?;
            storage.verify_current(key,validate_floor(self.config.request,self.config.floor)?.slots())?;
        }
        pool.verify_reclaim_context(record.next,&record.external_bindings()).map_err(|_|Error::Authentication)?;
        if self.retired(grant)?!=c.retired || reloc.selected()?.0!=location ||
            authority.current()?!=c.retired.live ||
            pool.selector().map_err(|_|Error::Authentication)?!=PoolSelector::Primary(record.next){
            return Err(Error::Authentication);
        }
        Ok(())
    }

    /// Finish/recover the exact revision-2 publication, or confirm an
    /// already completed revision-3 receipt. Caller holds exclusive
    /// leases and MUST exclude unrelated map/root changes until the
    /// receipt is durable. A third map/root is never accepted. This
    /// returns an authenticated receipt, not permission to erase media.
    pub fn finish_reclaim_publication<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        grant:&mut nv_checkpoint::Journal<'_,R,U>,journal:&mut nv_checkpoint::Journal<'_,Q,V>)
        ->Result<ReclaimPublication,Error>{
        let result=(||{
            if journal.domain()!=Domain::OtaReclaim{return Err(Error::Authentication);}
            let before=journal.current()?;
            let (record,completed)=ReclaimPublication::decode(self.config,self.transaction,journal.binding(),&before)?;
            let c=record.intent.candidate;
            let prior=record.prior()?;
            let selected=pool.selector().map_err(|_|Error::Authentication)?;
            if !completed && selected==c.map{
                pool.verify_reclaim_context(prior,&record.external_bindings()).map_err(|_|Error::Authentication)?;
                if self.inspect_reclamation(reloc,pool,authority,key,grant)?!=c ||
                    pool.preview_retention_reclaim(prior,c.active,c.retained()).map_err(|_|Error::Authentication)?
                        !=(record.next,record.released) ||
                    journal.current()?!=before{
                    return Err(Error::Authentication);
                }
                pool.publish_retention_reclaim(prior,c.active,c.retained(),record.next,record.released)
                    .map_err(|_|Error::Authentication)?;
            }else if selected!=PoolSelector::Primary(record.next){
                return Err(Error::Authentication);
            }
            self.verify_reclaimed(reloc,pool,authority,key,grant,record)?;
            if journal.current()?!=before{return Err(Error::Authentication);}
            let receipt=record.checkpoint(self.config,true)?;
            if !completed{journal.compare_exchange(&before,&receipt)?;}
            if journal.current()?!=receipt{return Err(Error::Authentication);}
            self.verify_reclaimed(reloc,pool,authority,key,grant,record)?;
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Recover historical evidence of a completed reclamation without
    /// reopening its predecessor map or mutating the pool. The durable
    /// receipt attests the exact CAS that was verified at completion;
    /// it says nothing about current free space, subsequent allocations,
    /// or the current live root. It never authorizes another deletion.
    pub fn completed_reclaim_receipt<R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,grant:&mut nv_checkpoint::Journal<'_,R,U>,
        journal:&mut nv_checkpoint::Journal<'_,Q,V>)->Result<ReclaimPublication,Error>{
        let result=(||{
            self.check_grant(grant)?;
            if journal.domain()!=Domain::OtaReclaim{return Err(Error::Authentication);}
            let before=journal.current()?;
            let (record,completed)=ReclaimPublication::decode(self.config,self.transaction,journal.binding(),&before)?;
            let c=record.intent.candidate;
            if !completed || c.retention_binding!=self.journal.binding() ||
                self.retired(grant)?!=c.retired || journal.current()?!=before{
                return Err(Error::Authentication);
            }
            Ok(record)
        })();if result.is_err(){self.fenced=true;}result
    }

    // Admit consumers only before the independent retirement grant is
    // selected or after the exact completed reclaim receipt. A grant
    // without an intent also closes admission: do not leave a window
    // between retirement authorization and reclaim journal revision 1.
    // Unused means the independently provisioned initial NV digest,
    // never a missing, blank or unreadable disk slot.
    fn reclaim_consumer_gate<R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,grant:&mut nv_checkpoint::Journal<'_,R,U>,grant_initial:[u8;32],
        reclaim:&mut nv_checkpoint::Journal<'_,Q,V>,reclaim_initial:[u8;32])
        ->Result<(Option<Checkpoint>,Option<Checkpoint>),Error>{
        self.check_grant(grant)?;
        if reclaim.domain()!=Domain::OtaReclaim ||
            [grant.binding(),self.journal.binding(),self.config.binding()?,self.config.pool,
                self.config.request.binding,self.config.source,[0;32]].contains(&reclaim.binding()){
            return Err(Error::Authentication);
        }
        let retention=self.journal.current()?;
        let g=grant.current_or_unused(grant_initial)?;
        let q=reclaim.current_or_unused(reclaim_initial)?;
        match (&g,&q){
            (None,None)=>{
                // A tombstone is never compatible with unused grant and
                // reclaim authorities. Do not let a substituted fresh
                // pair of NV definitions re-open consumer admission.
                RetainedRoot::decode(self.config,self.transaction,&retention)?;
            },
            (Some(_),Some(c)) if c.revision==3=>{
                self.completed_reclaim_receipt(grant,reclaim)?;
            },
            _=>return Err(Error::Authentication),
        }
        if self.journal.current()?!=retention ||
            grant.current_or_unused(grant_initial)?!=g ||
            reclaim.current_or_unused(reclaim_initial)?!=q{return Err(Error::Authentication);}
        Ok((g,q))
    }

    /// Experimental primary-only writable mount admission for a
    /// configured retirement transaction with a selected retention copy.
    /// A missing retention record is not an unstarted transaction.
    /// Keep the map, root, location,
    /// retention, grant and reclaim leases for the entire returned
    /// device/root borrow. Neither grant selection alone nor a rev1/2
    /// reclaim record permits a new consumer. A verified historical rev3
    /// receipt permits later root/map generations; the current live
    /// graph is independently authenticated before returning.
    ///
    /// The caller must enforce this entry at ALL relevant boot/mount
    /// paths and supply the trusted initial NV digests and physical
    /// identities. This API does not exclude external firmware or
    /// already-running consumers; do not enable installed mounts yet.
    pub fn open_primary_reclaim_guarded<'p,P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &'p mut self,reloc:&'p mut Relocation<'_,M,T>,pool:&'p mut P,authority:&'p mut A,
        key:&DataKey,grant:&'p mut nv_checkpoint::Journal<'_,R,U>,grant_initial:[u8;32],
        reclaim:&'p mut nv_checkpoint::Journal<'_,Q,V>,reclaim_initial:[u8;32])
        ->Result<(P::Device<'p>,PooledAuthority<'p,A>),Error>{
        let prepared=(||{
            self.check_relocation(reloc)?;
            let external=[self.journal.binding(),reloc.journal.binding(),grant.binding(),reclaim.binding()];
            let reserved=[self.config.binding()?,self.config.pool,self.config.request.binding,
                self.config.source,[0;32]];
            if external.iter().enumerate().any(|(i,id)|
                reserved.contains(id) || external[..i].contains(id)){return Err(Error::Authentication);}
            let before=self.reclaim_consumer_gate(grant,grant_initial,reclaim,reclaim_initial)?;
            let PoolSelector::Primary(map)=pool.selector().map_err(|_|Error::Authentication)?
                else{return Err(Error::Authentication);};
            if map.pool!=self.config.pool{return Err(Error::Authentication);}
            pool.verify_reclaim_context(map,&external).map_err(|_|Error::Authentication)?;
            let (location,_)=reloc.selected()?;
            let geometry=validate_floor(self.config.request,self.config.floor)?;
            Ok((before,location,geometry))
        })();
        let (before,location,geometry)=match prepared{
            Ok(v)=>v,Err(e)=>{self.fenced=true;reloc.fenced=true;return Err(e);}
        };
        // Borrow the caller-owned devices directly, not through an
        // escaping closure capture. Any later error drops both handles.
        let (mut device,mut root)=match reloc.attach_pooled(pool,authority){
            Ok(v)=>v,Err(e)=>{self.fenced=true;reloc.fenced=true;return Err(e);}
        };
        let verified=(||{
            {
                let mut storage=Storage::attach_current(&mut device,&mut root)?;
                if storage.geometry()!=geometry || storage.active.profile!=Profile::Catalog{
                    return Err(Error::Authentication);
                }
                storage.verify_current(key,geometry.slots())?;
            }
            if self.reclaim_consumer_gate(grant,grant_initial,reclaim,reclaim_initial)?!=before ||
                reloc.selected()?.0!=location{return Err(Error::Authentication);}
            Ok(())
        })();
        if let Err(e)=verified{self.fenced=true;reloc.fenced=true;return Err(e);}
        Ok((device,root))
    }

    /// Read the selected tombstone after a fresh open and reauthenticate
    /// the independent grant. This returns evidence, not a deletion
    /// capability. Physical retention is determined separately by the
    /// exact selected map and, if reclaimed, its independent receipt.
    pub fn retired<R:NvDigest,U:Slots>(&mut self,grant:&mut nv_checkpoint::Journal<'_,R,U>)
        ->Result<RetiredRoot,Error>{
        let result=(||{
            self.check_grant(grant)?;
            let before=self.journal.current()?;
            let record=RetiredRoot::decode(self.config,self.transaction,self.journal.binding(),&before)?;
            let approved=prepare_grant(self.config,record.retained,self.journal.binding(),record.live,record.decision)?;
            if record.grant_binding!=grant.binding() || grant.current()?!=approved ||
                self.journal.current()?!=before{return Err(Error::Authentication);}
            Ok(record)
        })();if result.is_err(){self.fenced=true;}result
    }
}
