//! Explicit irreversible retirement of an OTA retention selector.
//! This is the durable first half of reclamation: historical open,
//! restore and recapture cease to be authorized after the tombstone
//! is selected. No physical blocks are released by this module.
//! An independent provisioner must establish that no boot/recovery
//! consumer needs this copy and approve an exact terminal decision.
//! PairVerified, absence of an EFI file, or age alone are not grants.
use super::*;
use soso_storage_pool::commit::authenticated::MapPin;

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
    retired:RetiredRoot,active:EncryptedAllocation,map:MapPin,
    retention_binding:[u8;32],location_binding:[u8;32],
}
impl ReclaimCandidate{
    pub fn retained(&self)->EncryptedAllocation{self.retired.retained.allocation}
    pub fn active(&self)->EncryptedAllocation{self.active}
    pub fn map(&self)->MapPin{self.map}
    pub fn retired(&self)->RetiredRoot{self.retired}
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
            let map=pool.pin().map_err(|_|Error::Authentication)?;
            if map.binding!=self.config.pool || digest(&location.payload)!=retired.retained.anchor.location ||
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
                authority.current()?!=retired.live || pool.pin().map_err(|_|Error::Authentication)?!=map{
                return Err(Error::Authentication);
            }
            Ok(ReclaimCandidate{retired,active,map,retention_binding:self.journal.binding(),
                location_binding:reloc.journal.binding()})
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Read the selected tombstone after a fresh open and reauthenticate
    /// the independent grant. This returns evidence, not a deletion
    /// capability. The original allocation remains physically retained.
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
