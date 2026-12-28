//! Located quota registry with hybrid-signed policy and independent NV
//! freshness. This is a new explicitly provisioned profile, not a
//! fallback for the legacy signed-anchor journal. Trusted setup binds
//! the physical device, quota keyring, arena and separate quota NV index.
//! All operations require exclusive device, NV and filesystem leases;
//! fence writers until they reload the confirmed policy.
extern crate alloc;
use alloc::vec::Vec;
use crate::{digest,Error,capacity::{RegistryArena,RegistryLocation,RegistrySlots},
    nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use sosofs::shared_policy::{SharedVolumePolicy,journal::{PolicyAnchor,journal_blocks_for_entries,
    authority::{SignedAnchor,ANCHOR_BYTES,HYBRID_SIGNATURE_BYTES}}};
use block_dev::BLOCK_SIZE;
const MAGIC:&[u8;8]=b"SOSOQL01";
const HEADER:usize=96;
const PAYLOAD_BYTES:usize=HEADER+ANCHOR_BYTES+HYBRID_SIGNATURE_BYTES;

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Selection{location:RegistryLocation,signed:SignedAnchor,len:usize}
impl Selection{
    pub fn location(&self)->RegistryLocation{self.location}
    pub fn anchor(&self)->Result<PolicyAnchor,Error>{self.signed.anchor().map_err(|_|Error::Authentication)}
    pub fn signed(&self)->&SignedAnchor{&self.signed}
}

fn encode(arena:RegistryArena,selection:&Selection)->Result<Checkpoint,Error>{
    let loc=selection.location;
    let a=selection.anchor()?;
    if arena.quota_volume()!=Some(a.volume_id) || loc.quota_volume()!=Some(a.volume_id)
        || loc.arena_binding()!=arena.binding() || a.digest==[0;32] ||
        a.slot!=((a.revision-1)&1) as u8 || selection.len<44 ||
        selection.len.div_ceil(BLOCK_SIZE) as u64>loc.blocks()/2{
        return Err(Error::InvalidContext);
    }
    let mut payload=Vec::new();
    payload.try_reserve_exact(PAYLOAD_BYTES).map_err(|_|Error::InvalidContext)?;
    payload.extend_from_slice(MAGIC);
    payload.extend_from_slice(&arena.binding());
    payload.extend_from_slice(&loc.binding());
    payload.extend_from_slice(&loc.start().to_le_bytes());
    payload.extend_from_slice(&loc.blocks().to_le_bytes());
    // HEADER includes the length field.
    payload.extend_from_slice(&u64::try_from(selection.len).map_err(|_|Error::InvalidContext)?.to_le_bytes());
    payload.extend_from_slice(selection.signed.record());
    payload.extend_from_slice(selection.signed.signature());
    Ok(Checkpoint{revision:a.revision,payload})
}

fn decode(arena:RegistryArena,checkpoint:&Checkpoint,verify:&impl Fn(&[u8],&[u8])->bool)
    ->Result<Selection,Error>{
    let p=&checkpoint.payload;
    if p.len()!=PAYLOAD_BYTES || &p[..8]!=MAGIC || p[8..40]!=arena.binding(){
        return Err(Error::Authentication);
    }
    let loc=arena.region(u64::from_le_bytes(p[72..80].try_into().unwrap()),
        u64::from_le_bytes(p[80..88].try_into().unwrap()))?;
    if p[40..72]!=loc.binding(){return Err(Error::Authentication);}
    let len=usize::try_from(u64::from_le_bytes(p[88..96].try_into().unwrap()))
        .map_err(|_|Error::InvalidEnvelope)?;
    let signed=SignedAnchor::new(p[HEADER..HEADER+ANCHOR_BYTES].try_into().unwrap(),
        p[HEADER+ANCHOR_BYTES..].to_vec()).map_err(|_|Error::Authentication)?;
    let selection=Selection{location:loc,signed,len};
    if !verify(selection.signed.record(),selection.signed.signature()) ||
        encode(arena,&selection)?!=*checkpoint{return Err(Error::Authentication);}
    Ok(selection)
}

fn check_store(selection:&Selection,store:&dyn RegistrySlots)->Result<(),Error>{
    if store.location()!=Some(selection.location) ||
        store.binding()!=selection.location.binding() ||
        store.slot_blocks()!=selection.location.blocks()/2{return Err(Error::Authentication);}
    Ok(())
}
fn policy_bytes(selection:&Selection,policy:&SharedVolumePolicy)->Result<Vec<u8>,Error>{
    let bytes=policy.encode().map_err(|_|Error::InvalidContext)?;
    let a=selection.anchor()?;
    if bytes.len()!=selection.len || digest(&bytes)!=a.digest ||
        SharedVolumePolicy::decode(&bytes,a.volume_id,a.revision).map_err(|_|Error::Authentication)?!=*policy{
        return Err(Error::Authentication);
    }
    Ok(bytes)
}
fn read(selection:&Selection,store:&mut dyn RegistrySlots)->Result<SharedVolumePolicy,Error>{
    check_store(selection,store)?;
    let a=selection.anchor()?;
    let bytes=store.read(a.slot,selection.len)?;
    if bytes.len()!=selection.len || digest(&bytes)!=a.digest{return Err(Error::Authentication);}
    SharedVolumePolicy::decode(&bytes,a.volume_id,a.revision).map_err(|_|Error::Authentication)
}
fn stage(selection:&Selection,store:&mut dyn RegistrySlots,policy:&SharedVolumePolicy)
    ->Result<(),Error>{
    check_store(selection,store)?;
    let bytes=policy_bytes(selection,policy)?;
    let a=selection.anchor()?;
    store.write(a.slot,&bytes)?;
    store.flush()?;
    if store.read(a.slot,bytes.len())?!=bytes || read(selection,store)?!=*policy{
        return Err(Error::Authentication);
    }
    Ok(())
}

pub struct QuotaRegistry<'a,N,S,V>{journal:nv_checkpoint::Journal<'a,N,S>,arena:RegistryArena,verify:V,fenced:bool}
impl<'a,N:NvDigest,S:Slots,V:Fn(&[u8],&[u8])->bool> QuotaRegistry<'a,N,S,V>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,arena:RegistryArena,verify:V)->Result<Self,Error>{
        if journal.domain()!=Domain::Quota || arena.quota_volume().is_none(){
            return Err(Error::InvalidContext);
        }
        Ok(Self{journal,arena,verify,fenced:false})
    }
    pub fn initial_region(&self,entries:usize)->Result<RegistryLocation,Error>{
        self.arena.initial_blocks(journal_blocks_for_entries(entries).map_err(|_|Error::InvalidContext)?)
    }
    pub fn current(&mut self)->Result<Selection,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=self.journal.current().and_then(|c|decode(self.arena,&c,&self.verify));
        if result.is_err(){self.fenced=true;}
        result
    }
    pub fn recover(&mut self,store:&mut dyn RegistrySlots)->Result<(Selection,SharedVolumePolicy),Error>{
        let result=(||{let selected=self.current()?;let policy=read(&selected,store)?;Ok((selected,policy))})();
        if result.is_err(){self.fenced=true;}
        result
    }
    fn candidate(&self,location:RegistryLocation,signed:SignedAnchor,policy:&SharedVolumePolicy)
        ->Result<Selection,Error>{
        if ! (self.verify)(signed.record(),signed.signature()){return Err(Error::Authentication);}
        let len=policy.encode().map_err(|_|Error::InvalidContext)?.len();
        let selection=Selection{location,signed,len};
        encode(self.arena,&selection)?;
        policy_bytes(&selection,policy)?;
        Ok(selection)
    }
    /// Explicit genesis, including independent authorization of the exact
    /// location and policy commitment; never infer unused from missing disk.
    pub fn prepare_initial(&self,location:RegistryLocation,signed:SignedAnchor,
        policy:&SharedVolumePolicy)->Result<[u8;32],Error>{
        let candidate=self.candidate(location,signed,policy)?;
        let c=encode(self.arena,&candidate)?;
        if c.revision!=1{return Err(Error::InvalidContext);}
        Ok(digest(&c.payload))
    }
    pub fn initialize(&mut self,initial:[u8;32],authorized:[u8;32],location:RegistryLocation,
        signed:SignedAnchor,policy:&SharedVolumePolicy,store:&mut dyn RegistrySlots)->Result<(),Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let next=self.candidate(location,signed,policy)?;
            let c=encode(self.arena,&next)?;
            if c.revision!=1 || digest(&c.payload)!=authorized{return Err(Error::Authentication);}
            self.journal.check_unused(initial)?;
            stage(&next,store,policy)?;
            self.journal.initialize(initial,&c)?;
            if self.recover(store)?!=(next,policy.clone()){return Err(Error::Authentication);}
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    /// Read authenticated mapping first; callers acquire the corresponding
    /// source/target lease pair. No arbitrary count ceiling.
    pub fn plan_growth(&mut self,entries:usize)->Result<(Selection,RegistryLocation),Error>{
        let source=self.current()?;
        let blocks=journal_blocks_for_entries(entries).map_err(|_|Error::InvalidContext)?;
        let target=self.arena.growth_target(source.location,blocks)?;
        Ok((source,target))
    }
    fn successor(&self,old:&Selection,location:RegistryLocation,signed:SignedAnchor,
        policy:&SharedVolumePolicy)->Result<Selection,Error>{
        let next=self.candidate(location,signed,policy)?;
        if old.anchor()?.revision.checked_add(1)!=Some(next.anchor()?.revision){
            return Err(Error::Authentication);
        }
        Ok(next)
    }
    /// Regular update, inactive slot only. The validation callback must
    /// check the actual locked filesystem (usage, owner, aliases, identity).
    pub fn publish(&mut self,expected:&Selection,store:&mut dyn RegistrySlots,
        signed:SignedAnchor,policy:&SharedVolumePolicy,
        validate:impl FnOnce(&SharedVolumePolicy)->Result<(),Error>)->Result<Selection,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let (old,_)=self.recover(store)?;
            if &old!=expected{return Err(Error::Authentication);}
            let next=self.successor(&old,old.location,signed,policy)?;
            validate(policy)?;
            let before=encode(self.arena,&old)?;let after=encode(self.arena,&next)?;
            if self.journal.current()?!=before{return Err(Error::Authentication);}
            stage(&next,store,policy)?;
            self.journal.compare_exchange(&before,&after)?;
            if self.recover(store)?!=(next.clone(),policy.clone()){return Err(Error::Authentication);}
            Ok(next)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    /// Growth and policy update in a single NV publication. The old
    /// region must survive until authenticated recovery resolves CAS.
    pub fn publish_grown(&mut self,expected:&Selection,source:&mut dyn RegistrySlots,
        target:&mut dyn RegistrySlots,signed:SignedAnchor,policy:&SharedVolumePolicy,
        validate:impl FnOnce(&SharedVolumePolicy)->Result<(),Error>)->Result<Selection,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let (old,_)=self.recover(source)?;
            if &old!=expected{return Err(Error::Authentication);}
            let location=target.location().ok_or(Error::InvalidContext)?;
            let required=journal_blocks_for_entries(policy.entries().len()).map_err(|_|Error::InvalidContext)?;
            if location!=self.arena.growth_target(old.location,required)?{
                return Err(Error::InvalidContext);
            }
            let next=self.successor(&old,location,signed,policy)?;
            validate(policy)?;
            let before=encode(self.arena,&old)?;let after=encode(self.arena,&next)?;
            if self.journal.current()?!=before{return Err(Error::Authentication);}
            stage(&next,target,policy)?;
            self.journal.compare_exchange(&before,&after)?;
            if self.recover(target)?!=(next.clone(),policy.clone()){return Err(Error::Authentication);}
            Ok(next)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
}
