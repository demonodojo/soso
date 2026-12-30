//! Experimental inventory of successive OTA transactions on one Primary
//! catalog. Separate monotonic NV selects an immutable pool registry.
//! Records are admission/history evidence only, not a boot permit,
//! retention grant or capability to delete historical allocations.
//! The caller independently authenticates terminal pair/exclusion
//! evidence and provisions fresh transaction authorities.
use super::*;
use super::super::primary_mount::Profile as MountProfile;
use crate::pool_records::Records;
use alloc::collections::BTreeSet;
use soso_storage_pool::commit::authenticated::classified::{PoolSelector,RegistryPool};

const MAGIC:&[u8;8]=b"SOSOTI01";
const HEADER:usize=56;
const ENTRY:usize=376;

/// Ordered independent bindings for retention, restore receipt,
/// rollback coordinator, retirement grant and reclaim receipt.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Transaction{
    pub anchor:OtaAnchor,
    pub release:[u8;32],
    pub authorities:[[u8;32];5],
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u64)]
pub enum Outcome{Confirmed=1,Reverted=2}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Terminal{
    pub outcome:Outcome,
    pub root:RootPin,
    /// Commitment to externally authenticated terminal pair evidence
    /// and exclusion policy. This module does not interpret EFI state.
    pub evidence:[u8;32],
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Entry{
    pub transaction:Transaction,
    pub terminal:Option<Terminal>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct History{
    revision:u64,
    entries:Vec<Entry>,
}
impl History{
    pub fn revision(&self)->u64{self.revision}
    pub fn entries(&self)->&[Entry]{&self.entries}
    pub fn pending(&self)->Option<&Entry>{self.entries.last().filter(|e|e.terminal.is_none())}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Transition{
    Begin(Transaction),
    Close{transaction:[u8;32],terminal:Terminal},
}

/// Persist these exact digests before attempting publication. The
/// approval is obtained independently; a digest returned by preview
/// is only a signing candidate.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TransitionPlan{
    pub prior:[u8;32],
    pub next:[u8;32],
}

struct Context{
    config:Config,
    profile:[u8;32],
    owner:[u8;32],
    device:[u8;32],
    start:u64,
    blocks:u64,
    baseline:[u8;32],
    location_binding:[u8;32],
    reserved:Vec<[u8;32]>,
}
impl Context{
    fn new(profile:&MountProfile,owner:[u8;32])->Result<Self,Error>{
        if !profile.config.is_direct(){return Err(Error::InvalidContext);}
        let pin=profile.commitment()?;
        let mut reserved=alloc::vec![[0;32],pin,profile.device,profile.config.pool,
            profile.config.binding()?,profile.config.request.binding,profile.transaction];
        for p in &profile.authorities{reserved.push(p.definition.binding()?);}
        if reserved.contains(&owner){return Err(Error::Authentication);}
        reserved.push(owner);
        Ok(Self{config:profile.config,profile:pin,owner,device:profile.device,
            start:profile.geometry.data_start(),blocks:profile.geometry.data_blocks(),
            baseline:profile.transaction,location_binding:profile.authorities[2].definition.binding()?,reserved})
    }
    fn check_pool(&self,pool:&impl RegistryPool)->Result<(),Error>{
        let PoolSelector::Primary(pin)=pool.selector().map_err(|_|Error::Authentication)?
            else{return Err(Error::Authentication);};
        if pin.device!=self.device || pin.pool!=self.config.pool ||
            pin.start!=self.start || pin.blocks!=self.blocks{return Err(Error::Authentication);}
        Ok(())
    }
    fn root(&self,generation:u64,digest:[u8;32])->RootPin{
        let r=self.config.request;
        RootPin{device:r.device,binding:r.binding,key_epoch:r.key_epoch,generation,digest}
    }
    fn check(&self,h:&History)->Result<(),Error>{
        let mut used=BTreeSet::new();
        used.extend(self.reserved.iter().copied());
        let mut previous:Option<RootPin>=None;
        let mut location=None;
        let mut revision=1u64;
        for (i,e) in h.entries.iter().enumerate(){
            let t=e.transaction;
            self.config.check_root(t.anchor.root)?;
            t.anchor.commitment()?;
            if t.release==[0;32] || t.anchor.transaction==self.baseline ||
                !used.insert(t.anchor.transaction) ||
                t.authorities.iter().any(|id|!used.insert(*id)) ||
                location.is_some_and(|id|id!=t.anchor.location){
                return Err(Error::Authentication);
            }
            location=Some(t.anchor.location);
            if let Some(old)=previous{
                if t.anchor.root.generation<old.generation ||
                    (t.anchor.root.generation==old.generation && t.anchor.root!=old){
                    return Err(Error::Authentication);
                }
            }
            revision=revision.checked_add(1).ok_or(Error::InvalidContext)?;
            match e.terminal{
                None if i+1==h.entries.len()=>{},
                Some(end)=>{
                    self.config.check_root(end.root)?;
                    if end.evidence==[0;32] || end.root.generation<=t.anchor.root.generation{
                        return Err(Error::Authentication);
                    }
                    previous=Some(end.root);
                    revision=revision.checked_add(1).ok_or(Error::InvalidContext)?;
                },
                _=>return Err(Error::Authentication),
            }
        }
        if revision!=h.revision{return Err(Error::Authentication);}
        Ok(())
    }
    fn encode(&self,h:&History)->Result<Vec<u8>,Error>{
        self.check(h)?;
        let len=h.entries.len().checked_mul(ENTRY).and_then(|n|n.checked_add(HEADER))
            .ok_or(Error::InvalidContext)?;
        let mut b=Vec::new();b.try_reserve_exact(len).map_err(|_|Error::InvalidContext)?;
        b.extend_from_slice(MAGIC);b.extend_from_slice(&self.profile);
        b.extend_from_slice(&h.revision.to_le_bytes());
        b.extend_from_slice(&u64::try_from(h.entries.len()).map_err(|_|Error::InvalidContext)?.to_le_bytes());
        for e in &h.entries{
            let t=e.transaction;
            for x in [t.anchor.transaction,t.anchor.location,t.release]{b.extend_from_slice(&x);}
            b.extend_from_slice(&t.anchor.root.generation.to_le_bytes());
            b.extend_from_slice(&t.anchor.root.digest);
            for x in t.authorities{b.extend_from_slice(&x);}
            if let Some(end)=e.terminal{
                b.extend_from_slice(&(end.outcome as u64).to_le_bytes());
                b.extend_from_slice(&end.root.generation.to_le_bytes());
                b.extend_from_slice(&end.root.digest);b.extend_from_slice(&end.evidence);
            }else{b.extend_from_slice(&[0;80]);}
        }
        if b.len()!=len{return Err(Error::InvalidContext);}
        Ok(b)
    }
    fn decode(&self,b:&[u8])->Result<History,Error>{
        if b.len()<HEADER || &b[..8]!=MAGIC || b[8..40]!=self.profile{return Err(Error::Authentication);}
        let n=|p:&[u8],i:usize|u64::from_le_bytes(p[i..i+8].try_into().unwrap());
        let count=usize::try_from(n(b,48)).map_err(|_|Error::Authentication)?;
        if count.checked_mul(ENTRY).and_then(|n|n.checked_add(HEADER))!=Some(b.len()){
            return Err(Error::Authentication);
        }
        let mut entries=Vec::new();entries.try_reserve_exact(count).map_err(|_|Error::InvalidContext)?;
        for p in b[HEADER..].chunks_exact(ENTRY){
            let t=Transaction{anchor:OtaAnchor{transaction:p[..32].try_into().unwrap(),
                location:p[32..64].try_into().unwrap(),
                root:self.root(n(p,96),p[104..136].try_into().unwrap())},
                release:p[64..96].try_into().unwrap(),
                authorities:core::array::from_fn(|i|p[136+32*i..168+32*i].try_into().unwrap())};
            let terminal=match n(p,296){
                0=>None,
                tag @ (1|2)=>Some(Terminal{outcome:if tag==1{Outcome::Confirmed}else{Outcome::Reverted},
                    root:self.root(n(p,304),p[312..344].try_into().unwrap()),
                    evidence:p[344..376].try_into().unwrap()}),
                _=>return Err(Error::Authentication),
            };
            entries.push(Entry{transaction:t,terminal});
        }
        let h=History{revision:n(b,40),entries};
        if self.encode(&h)?.as_slice()!=b{return Err(Error::Authentication);}
        Ok(h)
    }
    fn successor(&self,old:&History,transition:Transition)->Result<History,Error>{
        self.check(old)?;
        let mut entries=Vec::new();
        let extra=usize::from(matches!(transition,Transition::Begin(_)));
        entries.try_reserve_exact(old.entries.len().checked_add(extra).ok_or(Error::InvalidContext)?)
            .map_err(|_|Error::InvalidContext)?;
        entries.extend_from_slice(&old.entries);
        match transition{
            Transition::Begin(t)=>{
                if old.pending().is_some(){return Err(Error::Authentication);}
                entries.push(Entry{transaction:t,terminal:None});
            },
            Transition::Close{transaction,terminal}=>{
                let e=entries.last_mut().ok_or(Error::Authentication)?;
                if e.transaction.anchor.transaction!=transaction || e.terminal.is_some(){
                    return Err(Error::Authentication);
                }
                e.terminal=Some(terminal);
            },
        }
        let next=History{revision:old.revision.checked_add(1).ok_or(Error::InvalidContext)?,entries};
        self.check(&next)?;
        Ok(next)
    }
    fn authorization(&self,plan:TransitionPlan)->[u8;32]{
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso OTA inventory transition v1\0");
        h.update(self.owner);h.update(self.profile);h.update(plan.prior);h.update(plan.next);
        h.finalize().into()
    }
}

pub struct Inventory<'a,N,S>{records:Records<'a,N,S>,context:Context,fenced:bool}
impl<'a,N:NvDigest,S:Slots> Inventory<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,profile:&MountProfile)->Result<Self,Error>{
        let context=Context::new(profile,journal.binding())?;
        let records=Records::new(journal,Domain::OtaInventory,context.config.pool)?;
        Ok(Self{records,context,fenced:false})
    }
    pub fn genesis_commitment(&self)->Result<[u8;32],Error>{
        let bytes=self.context.encode(&History{revision:1,entries:Vec::new()})?;
        Ok(self.records.genesis_digest(&bytes,&[]))
    }
    /// Explicit separately provisioned empty inventory. This does not
    /// initialize any per-transaction index or retire the baseline.
    pub fn initialize(&mut self,pool:&mut impl RegistryPool,initial:[u8;32],authorized:[u8;32])
        ->Result<(),Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            self.context.check_pool(pool)?;
            let bytes=self.context.encode(&History{revision:1,entries:Vec::new()})?;
            self.records.initialize(pool,initial,authorized,&bytes,&[])?;
            Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }
    pub fn current(&mut self,pool:&mut impl RegistryPool)->Result<History,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            self.context.check_pool(pool)?;
            let (selected,b)=self.records.recover(pool)?;
            let h=self.context.decode(&b)?;
            if selected.revision!=h.revision || !selected.authorization.is_empty(){
                return Err(Error::Authentication);
            }
            Ok(h)
        })();if result.is_err(){self.fenced=true;}result
    }
    /// Preview only; the candidate digest must be approved independently.
    pub fn preview(&mut self,pool:&mut impl RegistryPool,transition:Transition)
        ->Result<(TransitionPlan,[u8;32]),Error>{
        let old=self.current(pool)?;
        let next=self.context.successor(&old,transition)?;
        let plan=TransitionPlan{prior:digest(&self.context.encode(&old)?),
            next:digest(&self.context.encode(&next)?)};
        Ok((plan,self.context.authorization(plan)))
    }
    /// Verify the actual live catalog and location before publication,
    /// under the same exclusive pool lease. Terminal evidence must be
    /// authenticated by the external coordinator before approval. No
    /// operation in this module changes the root or EFI, or frees data.
    pub fn publish<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        transition:Transition,plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            self.context.check_pool(pool)?;
            if reloc.config!=self.context.config ||
                reloc.journal.binding()!=self.context.location_binding{return Err(Error::Authentication);}
            let (selected,bytes)=self.records.recover(pool)?;
            let old=self.context.decode(&bytes)?;
            if selected.revision!=old.revision || !selected.authorization.is_empty(){
                return Err(Error::Authentication);
            }
            if plan.prior==plan.next || self.context.authorization(plan)!=authorized{
                return Err(Error::Authentication);
            }
            let actual_digest=digest(&bytes);
            // After a lost NV response, the exact approved successor
            // may already be selected. Verify its last entry and actual
            // live anchor, without staging or reclaiming another record.
            if actual_digest==plan.next{
                let e=old.entries.last().ok_or(Error::Authentication)?;
                let anchor=match transition{
                    Transition::Begin(t) if e.transaction==t && e.terminal.is_none()=>t.anchor,
                    Transition::Close{transaction,terminal} if e.transaction.anchor.transaction==transaction &&
                        e.terminal==Some(terminal)=>OtaAnchor{root:terminal.root,..e.transaction.anchor},
                    _=>return Err(Error::Authentication),
                };
                reloc.verify_ota_anchor(pool,root,key,anchor,anchor.commitment()?)?;
                if self.current(pool)?!=old{return Err(Error::Authentication);}
                return Ok(old);
            }
            if actual_digest!=plan.prior{return Err(Error::Authentication);}
            let next=self.context.successor(&old,transition)?;
            let encoded=self.context.encode(&next)?;
            if digest(&encoded)!=plan.next{return Err(Error::Authentication);}
            let anchor=match transition{
                Transition::Begin(t)=>t.anchor,
                Transition::Close{terminal,..}=>{
                    let t=old.pending().ok_or(Error::Authentication)?.transaction;
                    OtaAnchor{root:terminal.root,..t.anchor}
                },
            };
            reloc.verify_ota_anchor(pool,root,key,anchor,anchor.commitment()?)?;
            let actual=self.records.publish(pool,&selected,&encoded,&[])?;
            if actual.revision!=next.revision{return Err(Error::Authentication);}
            reloc.verify_ota_anchor(pool,root,key,anchor,anchor.commitment()?)?;
            if self.current(pool)?!=next{return Err(Error::Authentication);}
            Ok(next)
        })();if result.is_err(){self.fenced=true;}result
    }
}
