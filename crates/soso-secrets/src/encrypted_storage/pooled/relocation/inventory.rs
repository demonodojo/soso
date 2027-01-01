//! Experimental inventory of successive OTA transactions on one Primary
//! catalog. Separate monotonic NV selects an immutable pool registry.
//! Records are admission/history evidence only, not a boot permit,
//! retention grant or capability to delete historical allocations.
//! The caller independently authenticates terminal pair/exclusion
//! evidence and provisions fresh transaction authorities.
use super::*;
use super::retention::{Retention,RetainedRoot};
use super::super::primary_mount::Profile as MountProfile;
use crate::pool_records::Records;
use alloc::collections::BTreeSet;
use soso_storage_pool::commit::authenticated::classified::{PoolSelector,RegistryPool};

#[cfg(feature="a2-confirmation")]
pub mod confirmation;

#[cfg(feature="a2-confirmation")]
pub mod trial;

pub mod recovery;
pub mod auxiliary;

#[cfg(feature="a2-confirmation")]
pub mod preparation;

#[cfg(feature="a2-confirmation")]
pub mod admission;

#[cfg(feature="a2-confirmation")]
pub mod retirement;

const MAGIC:&[u8;8]=b"SOSOTI05";
const HEADER:usize=56;
const RETAINED_BYTES:usize=248;
const PREPARED_OFFSET:usize=376+RETAINED_BYTES;
const ARCHIVE_OFFSET:usize=PREPARED_OFFSET+144;
const RESTORED_OFFSET:usize=ARCHIVE_OFFSET+136;
const TRIAL_OFFSET:usize=RESTORED_OFFSET+72;
const HEALTH_OFFSET:usize=TRIAL_OFFSET+200;
const ENTRY:usize=HEALTH_OFFSET+64;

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
/// Exact prepared root and immutable operation evidence. The decision
/// is the prospective bound Armado record; this is not EFI publication.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Prepared{
    pub root:RootPin,
    pub sequence:u64,
    pub decision:[u8;32],
    pub point:[u8;32],
    pub exclusion:[u8;32],
}
/// Immutable encrypted rollback bundle in an independent pool registry.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Archive{
    pub allocation:soso_storage_pool::commit::authenticated::RegistryAllocation,
    pub len:u64,
    pub digest:[u8;32],
    pub predecessor:RootPin,
}
/// Digest of the deterministic terminal root journal, selected only
/// after the independent coordinator measures the restored old pair.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RestoredJournal{
    pub root:RootPin,
    pub digest:[u8;32],
}
/// Durable consumption of one trial for one measured boot session.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Trial{
    pub root:RootPin,
    pub journal:[u8;32],
    pub decision:[u8;32],
    pub pair:[u8;32],
    pub session:[u8;32],
    pub esp:[u8;32],
}
/// Independently approved health report and policy commitments.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Health{
    pub report:[u8;32],
    pub policy:[u8;32],
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Entry{
    pub transaction:Transaction,
    pub retained:Option<RetainedRoot>,
    pub prepared:Option<Prepared>,
    pub archive:Option<Archive>,
    pub restored_journal:Option<RestoredJournal>,
    pub trial:Option<Trial>,
    pub health:Option<Health>,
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
    BindRetention(RetainedRoot),
    Prepare(Prepared),
    ArchiveReversal(Archive),
    RecordRestored(RestoredJournal),
    ConsumeTrial(Trial),
    AccreditHealth(Health),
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
    fn archive_owner(&self,t:Transaction)->[u8;32]{
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso detached OTA rollback registry owner v1\0");
        h.update(self.owner);h.update(self.profile);h.update(t.anchor.transaction);
        h.finalize().into()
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
            if let Some(record)=e.retained{
                if record.anchor!=t.anchor{return Err(Error::Authentication);}
                record.checkpoint(self.config,t.anchor.transaction)?;
                revision=revision.checked_add(1).ok_or(Error::InvalidContext)?;
            }else if e.terminal.is_some() || e.prepared.is_some(){return Err(Error::Authentication);}
            if let Some(p)=e.prepared{
                self.config.check_root(p.root)?;
                if p.root.generation<=t.anchor.root.generation || p.sequence==0 ||
                    p.sequence==u64::MAX || [p.decision,p.point,p.exclusion].contains(&[0;32]){
                    return Err(Error::Authentication);
                }
                revision=revision.checked_add(1).ok_or(Error::InvalidContext)?;
            }
            if let Some(trial)=e.trial{
                let p=e.prepared.ok_or(Error::Authentication)?;
                self.config.check_root(trial.root)?;
                if trial.root.generation<p.root.generation.checked_add(3).ok_or(Error::InvalidContext)? ||
                    [trial.journal,trial.decision,trial.pair,trial.session,trial.esp].contains(&[0;32]) ||
                    !used.insert(trial.session){return Err(Error::Authentication);}
                revision=revision.checked_add(1).ok_or(Error::InvalidContext)?;
            }
            if let Some(health)=e.health{
                if e.trial.is_none() || e.archive.is_some() ||
                    [health.report,health.policy].contains(&[0;32]){return Err(Error::Authentication);}
                revision=revision.checked_add(1).ok_or(Error::InvalidContext)?;
            }
            if let Some(a)=e.archive{
                let p=e.prepared.ok_or(Error::Authentication)?;
                self.config.check_root(a.predecessor)?;
                if a.predecessor.generation<p.root.generation ||
                    (a.predecessor.generation==p.root.generation && a.predecessor!=p.root) ||
                    a.allocation.pool!=self.config.pool || a.allocation.owner!=self.archive_owner(t) ||
                    !used.insert(a.allocation.owner) || a.allocation.birth==0 || a.allocation.volume==0 ||
                    a.len<68 || a.allocation.blocks!=a.len.div_ceil(BLOCK_SIZE as u64) || a.digest==[0;32] ||
                    e.trial.is_some_and(|trial|trial.root!=a.predecessor){
                    return Err(Error::Authentication);
                }
                revision=revision.checked_add(1).ok_or(Error::InvalidContext)?;
            }
            if let Some(j)=e.restored_journal{
                let a=e.archive.ok_or(Error::Authentication)?;
                self.config.check_root(j.root)?;
                if a.predecessor.generation.checked_add(1)!=Some(j.root.generation) ||
                    j.digest==[0;32]{return Err(Error::Authentication);}
                revision=revision.checked_add(1).ok_or(Error::InvalidContext)?;
            }
            match e.terminal{
                None if i+1==h.entries.len()=>{},
                Some(end)=>{
                    self.config.check_root(end.root)?;
                    if end.evidence==[0;32] || end.root.generation<=t.anchor.root.generation ||
                        e.prepared.is_some_and(|p|end.root.generation<=p.root.generation){
                        return Err(Error::Authentication);
                    }
                    if e.archive.is_some() && (end.outcome!=Outcome::Reverted ||
                        e.restored_journal.is_none_or(|j|j.root!=end.root)){
                        return Err(Error::Authentication);
                    }
                    if e.prepared.is_some() && end.outcome==Outcome::Confirmed &&
                        (e.health.is_none() || e.trial.and_then(|t|t.root.generation.checked_add(1))!=Some(end.root.generation)){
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
            if let Some(record)=e.retained{
                b.extend_from_slice(&record.checkpoint(self.config,t.anchor.transaction)?.payload);
            }else{b.extend_from_slice(&[0;RETAINED_BYTES]);}
            if let Some(p)=e.prepared{
                b.extend_from_slice(&p.root.generation.to_le_bytes());b.extend_from_slice(&p.root.digest);
                b.extend_from_slice(&p.sequence.to_le_bytes());
                for x in [p.decision,p.point,p.exclusion]{b.extend_from_slice(&x);}
            }else{b.extend_from_slice(&[0;144]);}
            if let Some(a)=e.archive{
                b.extend_from_slice(&a.allocation.owner);
                for n in [a.allocation.birth,a.allocation.volume,a.allocation.blocks,a.len]{b.extend_from_slice(&n.to_le_bytes());}
                b.extend_from_slice(&a.digest);
                b.extend_from_slice(&a.predecessor.generation.to_le_bytes());b.extend_from_slice(&a.predecessor.digest);
            }else{b.extend_from_slice(&[0;136]);}
            if let Some(j)=e.restored_journal{
                b.extend_from_slice(&j.root.generation.to_le_bytes());b.extend_from_slice(&j.root.digest);
                b.extend_from_slice(&j.digest);
            }else{b.extend_from_slice(&[0;72]);}
            if let Some(t)=e.trial{
                b.extend_from_slice(&t.root.generation.to_le_bytes());b.extend_from_slice(&t.root.digest);
                for x in [t.journal,t.decision,t.pair,t.session,t.esp]{b.extend_from_slice(&x);}
            }else{b.extend_from_slice(&[0;200]);}
            if let Some(h)=e.health{b.extend_from_slice(&h.report);b.extend_from_slice(&h.policy);}
            else{b.extend_from_slice(&[0;64]);}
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
            let retained=if p[376..PREPARED_OFFSET].iter().all(|&x|x==0){None}else{
                Some(RetainedRoot::decode(self.config,t.anchor.transaction,
                    &Checkpoint{revision:1,payload:p[376..PREPARED_OFFSET].to_vec()})?)
            };
            let q=&p[PREPARED_OFFSET..ARCHIVE_OFFSET];
            let prepared=if q.iter().all(|&x|x==0){None}else{
                Some(Prepared{root:self.root(n(q,0),q[8..40].try_into().unwrap()),
                    sequence:n(q,40),decision:q[48..80].try_into().unwrap(),
                    point:q[80..112].try_into().unwrap(),exclusion:q[112..144].try_into().unwrap()})
            };
            let q=&p[ARCHIVE_OFFSET..RESTORED_OFFSET];
            let archive=if q.iter().all(|&x|x==0){None}else{
                Some(Archive{allocation:soso_storage_pool::commit::authenticated::RegistryAllocation{
                    pool:self.config.pool,owner:q[..32].try_into().unwrap(),birth:n(q,32),
                    volume:n(q,40),blocks:n(q,48)},len:n(q,56),digest:q[64..96].try_into().unwrap(),
                    predecessor:self.root(n(q,96),q[104..136].try_into().unwrap())})
            };
            let q=&p[RESTORED_OFFSET..TRIAL_OFFSET];
            let restored_journal=if q.iter().all(|&x|x==0){None}else{
                Some(RestoredJournal{root:self.root(n(q,0),q[8..40].try_into().unwrap()),
                    digest:q[40..72].try_into().unwrap()})
            };
            let q=&p[TRIAL_OFFSET..HEALTH_OFFSET];
            let trial=if q.iter().all(|&x|x==0){None}else{Some(Trial{
                root:self.root(n(q,0),q[8..40].try_into().unwrap()),
                journal:q[40..72].try_into().unwrap(),decision:q[72..104].try_into().unwrap(),
                pair:q[104..136].try_into().unwrap(),session:q[136..168].try_into().unwrap(),
                esp:q[168..200].try_into().unwrap()})};
            let q=&p[HEALTH_OFFSET..];
            let health=if q.iter().all(|&x|x==0){None}else{Some(Health{
                report:q[..32].try_into().unwrap(),policy:q[32..64].try_into().unwrap()})};
            entries.push(Entry{transaction:t,retained,prepared,archive,restored_journal,trial,health,terminal});
        }
        let h=History{revision:n(b,40),entries};
        if self.encode(&h)?.as_slice()!=b{return Err(Error::Authentication);}
        Ok(h)
    }
    fn successor(&self,old:&History,transition:Transition)->Result<History,Error>{
        self.check(old)?;
        let mut entries=Vec::new();
        let extra=if matches!(transition,Transition::Begin(_)){1}else{0};
        entries.try_reserve_exact(old.entries.len().checked_add(extra).ok_or(Error::InvalidContext)?)
            .map_err(|_|Error::InvalidContext)?;
        entries.extend_from_slice(&old.entries);
        match transition{
            Transition::Begin(t)=>{
                if old.pending().is_some(){return Err(Error::Authentication);}
                entries.push(Entry{transaction:t,retained:None,prepared:None,archive:None,restored_journal:None,trial:None,health:None,terminal:None});
            },
            Transition::BindRetention(record)=>{
                let e=entries.last_mut().ok_or(Error::Authentication)?;
                if e.retained.is_some() || e.terminal.is_some() ||
                    e.transaction.anchor!=record.anchor{return Err(Error::Authentication);}
                e.retained=Some(record);
            },
            Transition::Prepare(p)=>{
                let e=entries.last_mut().ok_or(Error::Authentication)?;
                if e.retained.is_none() || e.prepared.is_some() || e.terminal.is_some(){
                    return Err(Error::Authentication);
                }
                e.prepared=Some(p);
            },
            Transition::ArchiveReversal(a)=>{
                let e=entries.last_mut().ok_or(Error::Authentication)?;
                if e.prepared.is_none() || e.archive.is_some() || e.terminal.is_some(){
                    return Err(Error::Authentication);
                }
                e.archive=Some(a);
            },
            Transition::RecordRestored(j)=>{
                let e=entries.last_mut().ok_or(Error::Authentication)?;
                if e.archive.is_none() || e.restored_journal.is_some() || e.terminal.is_some(){
                    return Err(Error::Authentication);
                }
                e.restored_journal=Some(j);
            },
            Transition::ConsumeTrial(t)=>{
                let e=entries.last_mut().ok_or(Error::Authentication)?;
                if e.prepared.is_none() || e.archive.is_some() || e.trial.is_some() || e.terminal.is_some(){
                    return Err(Error::Authentication);
                }
                e.trial=Some(t);
            },
            Transition::AccreditHealth(h)=>{
                let e=entries.last_mut().ok_or(Error::Authentication)?;
                if e.trial.is_none() || e.health.is_some() || e.archive.is_some() || e.terminal.is_some(){
                    return Err(Error::Authentication);
                }
                e.health=Some(h);
            },
            Transition::Close{transaction,terminal}=>{
                let e=entries.last_mut().ok_or(Error::Authentication)?;
                if e.transaction.anchor.transaction!=transaction || e.terminal.is_some() || e.retained.is_none(){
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
        h.update(b"soso OTA inventory transition v5\0");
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
    /// Read-only candidate, admitted only for unused NV or the exact
    /// already selected empty inventory. Never preview erased history.
    pub fn preview_genesis(&mut self,pool:&mut impl RegistryPool,initial:[u8;32])
        ->Result<[u8;32],Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            self.context.check_pool(pool)?;
            let bytes=self.context.encode(&History{revision:1,entries:Vec::new()})?;
            self.records.preview_initialize(pool,initial,&bytes,&[])
        })();if result.is_err(){self.fenced=true;}result
    }
    /// Explicit separately provisioned empty inventory. This does not
    /// initialize any per-transaction index or retire the baseline.
    pub fn initialize(&mut self,pool:&mut impl RegistryPool,initial:[u8;32],authorized:[u8;32])
        ->Result<(),Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            self.context.check_pool(pool)?;
            let bytes=self.context.encode(&History{revision:1,entries:Vec::new()})?;
            self.records.resume_initialize(pool,initial,authorized,&bytes,&[])?;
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
    /// Capture only the transaction already selected in inventory.
    /// The caller independently approves the exact capture anchor.
    pub fn capture_pending<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,initial:[u8;32],transaction:[u8;32],
        authorized:[u8;32],copy_memory_bytes:usize)->Result<RetainedRoot,Error>{
        let result=(||{
            let before=self.current(pool)?;
            let e=before.pending().ok_or(Error::Authentication)?;
            self.check_retention(reloc,retention,e,transaction)?;
            if e.transaction.anchor.commitment()?!=authorized{return Err(Error::Authentication);}
            let record=if let Some(expected)=e.retained{
                self.verify_retention(reloc,pool,root,key,retention,e,expected)?
            }else{
                retention.resume_direct_capture(reloc,pool,root,key,initial,
                    e.transaction.anchor,authorized,copy_memory_bytes)?
            };
            if self.current(pool)?!=before{return Err(Error::Authentication);}
            Ok(record)
        })();if result.is_err(){self.fenced=true;}result
    }

    fn check_retention<M:NvDigest,T:Slots,R:NvDigest,U:Slots>(&self,
        reloc:&Relocation<'_,M,T>,retention:&Retention<'_,R,U>,e:&Entry,
        transaction:[u8;32])->Result<(),Error>{
        if reloc.config!=self.context.config || reloc.journal.binding()!=self.context.location_binding ||
            retention.config!=self.context.config || retention.transaction!=transaction ||
            e.transaction.anchor.transaction!=transaction ||
            retention.journal.binding()!=e.transaction.authorities[0]{
            return Err(Error::Authentication);
        }
        Ok(())
    }

    fn verify_retention<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,e:&Entry,expected:RetainedRoot)->Result<RetainedRoot,Error>{
        self.check_retention(reloc,retention,e,expected.anchor.transaction)?;
        if expected.anchor!=e.transaction.anchor || retention.recover(reloc,pool,root,key)?!=expected ||
            pool.encrypted_role(expected.allocation).map_err(|_|Error::Authentication)?
                !=soso_storage_pool::EncryptedRole::Retention{
            return Err(Error::Authentication);
        }
        Ok(expected)
    }

    /// The candidate record alone is insufficient; verify the actual
    /// selected historical copy even if the inventory CAS succeeded.
    pub fn bind_retention<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,record:RetainedRoot,plan:TransitionPlan,
        authorized:[u8;32])->Result<History,Error>{
        let result=(||{
            let h=self.current(pool)?;
            let e=h.pending().ok_or(Error::Authentication)?;
            self.verify_retention(reloc,pool,root,key,retention,e,record)?;
            self.publish_inner(reloc,pool,root,key,Transition::BindRetention(record),plan,authorized)
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Admission evidence, not permission to write root or EFI.
    pub fn verify_ready<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,transaction:[u8;32],release:[u8;32])
        ->Result<RetainedRoot,Error>{
        let result=(||{
            let h=self.current(pool)?;
            let e=h.pending().ok_or(Error::Authentication)?;
            if e.transaction.anchor.transaction!=transaction || e.transaction.release!=release{
                return Err(Error::Authentication);
            }
            let record=e.retained.ok_or(Error::Authentication)?;
            self.verify_retention(reloc,pool,root,key,retention,e,record)?;
            let anchor=e.transaction.anchor;
            reloc.verify_ota_anchor(pool,root,key,anchor,anchor.commitment()?)?;
            if self.current(pool)?!=h{return Err(Error::Authentication);}
            Ok(record)
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Reconstruct the terminal reversal from selected durable A2
    /// records, the actual installed kernel, receipt and coordinator.
    /// The caller retains independent exclusive ESP/boot leases and
    /// authenticates exclusion; neither a CRC nor a hash alone proves it.
    #[cfg(feature="a2-confirmation")]
    pub fn verified_reversal<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots,C:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,receipt:&mut nv_checkpoint::Journal<'_,Q,V>,
        coordinator:&mut nv_checkpoint::Journal<'_,C,W>,
        predecessor:RootPin,binding:&super::retention::a2::Binding,restore_approval:[u8;32],
        exclusion:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<Transition,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.entries.last().ok_or(Error::Authentication)?;
            let transaction=binding.transaction_id();
            self.check_retention(reloc,retention,e,transaction)?;
            if e.transaction.release!=binding.release_digest() ||
                receipt.binding()!=e.transaction.authorities[1] ||
                coordinator.binding()!=e.transaction.authorities[2]{
                return Err(Error::Authentication);
            }
            let prepared=e.prepared.ok_or(Error::Authentication)?;
            let archive=e.archive.ok_or(Error::Authentication)?;
            if archive.predecessor!=predecessor{return Err(Error::Authentication);}
            binding.prepared_arm(prepared.decision)?;
            preparation::archive::check_binding(&self.context,pool,key,e,binding,true)?;
            let completed=e.restored_journal.ok_or(Error::Authentication)?;
            // The caller supplies the independently authenticated
            // preparation exclusion commitment (including ESP GUID),
            // not an arbitrary new policy at terminal closure.
            if exclusion!=prepared.exclusion ||
                predecessor.generation<prepared.root.generation ||
                (predecessor.generation==prepared.root.generation && predecessor!=prepared.root){
                return Err(Error::Authentication);
            }
            let expected=e.retained.ok_or(Error::Authentication)?;
            self.verify_retention(reloc,pool,root,key,retention,e,expected)?;
            let (record,live,evidence)=retention.verify_inventory_reversal(reloc,pool,root,key,
                receipt,coordinator,predecessor,binding,restore_approval,exclusion,read_installed)?;
            let terminal=Terminal{outcome:Outcome::Reverted,root:live,evidence};
            if record!=expected || completed.root!=live || completed.digest!=digest(&binding.reversal_journal().format()) ||
                e.terminal.is_some_and(|old|old!=terminal) ||
                self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok(Transition::Close{transaction,terminal})
        })();if result.is_err(){self.fenced=true;}result
    }

    /// The same verified observation must be repeated at publication,
    /// including when the approved successor was already selected.
    #[cfg(feature="a2-confirmation")]
    pub fn close_reverted<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots,C:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,receipt:&mut nv_checkpoint::Journal<'_,Q,V>,
        coordinator:&mut nv_checkpoint::Journal<'_,C,W>,
        predecessor:RootPin,binding:&super::retention::a2::Binding,restore_approval:[u8;32],
        exclusion:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let transition=self.verified_reversal(reloc,pool,root,key,retention,receipt,coordinator,
            predecessor,binding,restore_approval,exclusion,read_installed)?;
        self.publish_inner(reloc,pool,root,key,transition,plan,authorized)
    }

    /// Only Begin is accepted without the retention authority.
    /// Terminal paths must independently verify their evidence.
    pub fn publish<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        transition:Transition,plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        if !matches!(transition,Transition::Begin(_)){return Err(Error::Authentication);}
        self.publish_inner(reloc,pool,root,key,transition,plan,authorized)
    }

    /// Only integration tests may simulate a terminal pair decision.
    #[cfg(test)]
    pub(crate) fn simulated_close<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        transition:Transition,plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        if !matches!(transition,Transition::Close{..}){return Err(Error::Authentication);}
        self.publish_inner(reloc,pool,root,key,transition,plan,authorized)
    }

    /// Verify the actual live catalog and location before publication,
    /// under the same exclusive pool lease. Terminal evidence must be
    /// authenticated by the external coordinator before approval. No
    /// operation in this module changes the root or EFI, or frees data.
    fn publish_inner<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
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
                    Transition::Begin(t) if e.transaction==t && e.terminal.is_none() && e.retained.is_none()=>t.anchor,
                    Transition::BindRetention(record) if e.retained==Some(record) && e.terminal.is_none() && e.prepared.is_none()=>record.anchor,
                    Transition::Prepare(p) if e.prepared==Some(p) && e.terminal.is_none() && e.archive.is_none()=>OtaAnchor{root:p.root,..e.transaction.anchor},
                    Transition::ArchiveReversal(a) if e.archive==Some(a) && e.terminal.is_none() && e.restored_journal.is_none()=>OtaAnchor{root:a.predecessor,..e.transaction.anchor},
                    Transition::RecordRestored(j) if e.restored_journal==Some(j) && e.terminal.is_none()=>OtaAnchor{root:j.root,..e.transaction.anchor},
                    Transition::ConsumeTrial(t) if e.trial==Some(t) && e.health.is_none() && e.archive.is_none() && e.terminal.is_none()=>OtaAnchor{root:t.root,..e.transaction.anchor},
                    Transition::AccreditHealth(h) if e.health==Some(h) && e.archive.is_none() && e.terminal.is_none()=>OtaAnchor{root:e.trial.ok_or(Error::Authentication)?.root,..e.transaction.anchor},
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
                Transition::BindRetention(record)=>record.anchor,
                Transition::Prepare(p)=>OtaAnchor{root:p.root,..old.pending().ok_or(Error::Authentication)?.transaction.anchor},
                Transition::ArchiveReversal(a)=>OtaAnchor{root:a.predecessor,..old.pending().ok_or(Error::Authentication)?.transaction.anchor},
                Transition::RecordRestored(j)=>OtaAnchor{root:j.root,..old.pending().ok_or(Error::Authentication)?.transaction.anchor},
                Transition::ConsumeTrial(t)=>OtaAnchor{root:t.root,..old.pending().ok_or(Error::Authentication)?.transaction.anchor},
                Transition::AccreditHealth(_)=>{
                    let e=old.pending().ok_or(Error::Authentication)?;
                    OtaAnchor{root:e.trial.ok_or(Error::Authentication)?.root,..e.transaction.anchor}
                },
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

#[cfg(test)]
mod tests{
    use super::*;
    fn context()->Context{
        Context{config:Config{source:[0;32],pool:[2;32],request:GenesisRequest{
            device:[3;16],binding:[4;32],key_epoch:1,layout:crate::block::Layout::Pairs,
            physical_blocks:64},guarantee:64,floor:0},profile:[5;32],
            owner:[6;32],device:[7;32],start:16,blocks:512,baseline:[8;32],
            location_binding:[9;32],reserved:(0..=9).map(|i|[i;32]).collect()}
    }
    fn begin(c:&Context,id:u8,generation:u64,root:u8)->Transaction{
        Transaction{anchor:OtaAnchor{transaction:[id;32],location:[10;32],root:c.root(generation,[root;32])},
            release:[11;32],authorities:core::array::from_fn(|i|[id+1+i as u8;32])}
    }
    fn empty()->History{History{revision:1,entries:Vec::new()}}
    fn retained(c:&Context,t:Transaction)->RetainedRoot{
        RetainedRoot{anchor:t.anchor,allocation:EncryptedAllocation{
            pool:c.config.pool,owner:super::super::retention::retention_owner(c.config,t.anchor).unwrap(),
            birth:t.anchor.root.generation,volume:t.anchor.root.generation+1,
            blocks:c.config.request.physical_blocks,floor:c.config.floor,guarantee:c.config.guarantee}}
    }
    #[test]
    fn prepared_record_requires_retention_and_exact_monotonic_root(){
        let c=context();let t=begin(&c,20,1,1);
        let h=c.successor(&empty(),Transition::Begin(t)).unwrap();
        let p=Prepared{root:c.root(2,[2;32]),sequence:7,decision:[40;32],
            point:[41;32],exclusion:[42;32]};
        assert!(c.successor(&h,Transition::Prepare(p)).is_err());
        let h=c.successor(&h,Transition::BindRetention(retained(&c,t))).unwrap();
        let mut wrong=p;wrong.root=t.anchor.root;
        assert!(c.successor(&h,Transition::Prepare(wrong)).is_err());
        wrong=p;wrong.exclusion=[0;32];
        assert!(c.successor(&h,Transition::Prepare(wrong)).is_err());
        let next=c.successor(&h,Transition::Prepare(p)).unwrap();
        assert_eq!(next.revision(),4);
        assert_eq!(next.pending().unwrap().prepared,Some(p));
        assert!(c.successor(&next,Transition::Prepare(p)).is_err());
        let bytes=c.encode(&next).unwrap();
        assert_eq!(c.decode(&bytes).unwrap(),next);
        let mut old=bytes.clone();old[..8].copy_from_slice(b"SOSOTI02");
        assert!(c.decode(&old).is_err());
        let end=Terminal{outcome:Outcome::Confirmed,root:p.root,evidence:[12;32]};
        assert!(c.successor(&next,Transition::Close{transaction:t.anchor.transaction,terminal:end}).is_err());
    }

    #[test]
    fn trial_consumption_and_health_are_monotonic_and_exclude_reversal(){
        use recovery::{route,Action};
        let c=context();let t=begin(&c,20,1,1);
        assert_eq!(route(&empty(),t.anchor.root).unwrap(),Action::VerifyBaseline);
        let h=c.successor(&empty(),Transition::Begin(t)).unwrap();
        assert_eq!(route(&h,t.anchor.root).unwrap(),Action::ResumePreparation);
        let h=c.successor(&h,Transition::BindRetention(retained(&c,t))).unwrap();
        let p=Prepared{root:c.root(2,[2;32]),sequence:7,decision:[40;32],
            point:[41;32],exclusion:[42;32]};
        let h=c.successor(&h,Transition::Prepare(p)).unwrap();
        let trial=Trial{root:c.root(7,[7;32]),journal:[50;32],decision:[51;32],
            pair:[52;32],session:[53;32],esp:[54;32]};
        let health=Health{report:[55;32],policy:[56;32]};
        let terminal=Terminal{outcome:Outcome::Confirmed,root:c.root(8,[8;32]),evidence:[57;32]};
        assert_eq!(route(&h,trial.root).unwrap(),Action::ReconcileForward);
        assert!(route(&h,t.anchor.root).is_err());
        let close=Transition::Close{transaction:t.anchor.transaction,terminal};
        assert!(c.successor(&h,Transition::AccreditHealth(health)).is_err());
        assert!(c.successor(&h,close).is_err());
        let mut wrong=trial;wrong.root=p.root;
        assert!(c.successor(&h,Transition::ConsumeTrial(wrong)).is_err());
        wrong=trial;wrong.session=t.authorities[0];
        assert!(c.successor(&h,Transition::ConsumeTrial(wrong)).is_err());
        let h=c.successor(&h,Transition::ConsumeTrial(trial)).unwrap();
        assert_eq!(h.revision(),5);
        assert_eq!(route(&h,trial.root).unwrap(),Action::RequestReversal);
        assert!(route(&h,terminal.root).is_err());
        assert!(route(&h,c.root(7,[99;32])).is_err());
        assert!(c.successor(&h,Transition::ConsumeTrial(trial)).is_err());
        assert!(c.successor(&h,close).is_err());
        let archive=Archive{allocation:soso_storage_pool::commit::authenticated::RegistryAllocation{
            pool:c.config.pool,owner:c.archive_owner(t),birth:4,volume:9,blocks:2},
            len:BLOCK_SIZE as u64+1,digest:[58;32],predecessor:trial.root};
        let reversing=c.successor(&h,Transition::ArchiveReversal(archive)).unwrap();
        assert!(c.successor(&reversing,Transition::AccreditHealth(health)).is_err());
        assert_eq!(route(&reversing,trial.root).unwrap(),Action::ResumeReversal);
        assert_eq!(route(&reversing,terminal.root).unwrap(),Action::VerifyRestoredSuccessor);
        assert!(route(&reversing,c.root(9,[9;32])).is_err());
        let restored=RestoredJournal{root:terminal.root,digest:[59;32]};
        let reversed=c.successor(&reversing,Transition::RecordRestored(restored)).unwrap();
        assert_eq!(route(&reversed,restored.root).unwrap(),Action::CompleteReversal);
        assert!(route(&reversed,trial.root).is_err());
        assert!(route(&reversed,c.root(8,[99;32])).is_err());
        let h=c.successor(&h,Transition::AccreditHealth(health)).unwrap();
        assert_eq!(h.revision(),6);
        assert_eq!(route(&h,trial.root).unwrap(),Action::CompleteHealthyJournal);
        assert_eq!(route(&h,terminal.root).unwrap(),Action::VerifyHealthySuccessor);
        assert!(route(&h,c.root(9,[9;32])).is_err());
        assert!(c.successor(&h,Transition::AccreditHealth(health)).is_err());
        assert!(c.successor(&h,Transition::ArchiveReversal(archive)).is_err());
        let h=c.successor(&h,close).unwrap();
        assert_eq!(h.revision(),7);
        assert_eq!(route(&h,terminal.root).unwrap(),Action::VerifyClosed(Outcome::Confirmed));
        assert_eq!(route(&h,c.root(9,[9;32])).unwrap(),Action::VerifyClosed(Outcome::Confirmed));
        assert!(route(&h,trial.root).is_err());
        let bytes=c.encode(&h).unwrap();assert_eq!(c.decode(&bytes).unwrap(),h);
        let mut bad=bytes.clone();bad[..8].copy_from_slice(b"SOSOTI04");
        assert!(c.decode(&bad).is_err());
        let mut bad=bytes.clone();bad[HEADER+HEALTH_OFFSET..HEADER+ENTRY].fill(0);
        assert!(c.decode(&bad).is_err());
    }

    #[test]
    fn detached_archive_and_restored_journal_are_monotonic_and_canonical(){
        let c=context();let t=begin(&c,20,1,1);
        let h=c.successor(&empty(),Transition::Begin(t)).unwrap();
        let h=c.successor(&h,Transition::BindRetention(retained(&c,t))).unwrap();
        let p=Prepared{root:c.root(2,[2;32]),sequence:7,decision:[40;32],
            point:[41;32],exclusion:[42;32]};
        let a=Archive{allocation:soso_storage_pool::commit::authenticated::RegistryAllocation{
            pool:c.config.pool,owner:c.archive_owner(t),birth:4,volume:9,blocks:2},
            len:BLOCK_SIZE as u64+1,digest:[50;32],predecessor:c.root(4,[4;32])};
        let j=RestoredJournal{root:c.root(5,[5;32]),digest:[51;32]};
        assert!(c.successor(&h,Transition::ArchiveReversal(a)).is_err());
        let h=c.successor(&h,Transition::Prepare(p)).unwrap();
        assert!(c.successor(&h,Transition::RecordRestored(j)).is_err());
        let mut bad=a;bad.allocation.owner=[99;32];
        assert!(c.successor(&h,Transition::ArchiveReversal(bad)).is_err());
        bad=a;bad.len=1;
        assert!(c.successor(&h,Transition::ArchiveReversal(bad)).is_err());
        bad=a;bad.predecessor=c.root(2,[9;32]);
        assert!(c.successor(&h,Transition::ArchiveReversal(bad)).is_err());
        let h=c.successor(&h,Transition::ArchiveReversal(a)).unwrap();
        assert_eq!(h.revision(),5);
        assert!(c.successor(&h,Transition::ArchiveReversal(a)).is_err());
        let end=Terminal{outcome:Outcome::Reverted,root:j.root,evidence:[52;32]};
        assert!(c.successor(&h,Transition::Close{transaction:t.anchor.transaction,terminal:end}).is_err());
        let mut bad=j;bad.root=c.root(6,[6;32]);
        assert!(c.successor(&h,Transition::RecordRestored(bad)).is_err());
        let h=c.successor(&h,Transition::RecordRestored(j)).unwrap();
        assert_eq!(h.revision(),6);
        assert!(c.successor(&h,Transition::RecordRestored(j)).is_err());
        let confirmed=Terminal{outcome:Outcome::Confirmed,..end};
        assert!(c.successor(&h,Transition::Close{transaction:t.anchor.transaction,terminal:confirmed}).is_err());
        let h=c.successor(&h,Transition::Close{transaction:t.anchor.transaction,terminal:end}).unwrap();
        assert_eq!(h.revision(),7);
        let bytes=c.encode(&h).unwrap();assert_eq!(c.decode(&bytes).unwrap(),h);
        let mut bad=bytes.clone();bad[..8].copy_from_slice(b"SOSOTI03");
        assert!(c.decode(&bad).is_err());
        let mut bad=bytes.clone();bad[HEADER+RESTORED_OFFSET..HEADER+ENTRY].fill(0);
        assert!(c.decode(&bad).is_err());
        let next=begin(&c,60,5,5);
        let next=c.successor(&h,Transition::Begin(next)).unwrap();
        assert_eq!(next.entries()[0].archive,Some(a));
        assert_eq!(next.entries()[0].restored_journal,Some(j));
    }

    #[test]
    fn inventory_sequences_confirm_and_revert_without_reusing_authorities(){
        let c=context();let h=empty();
        let a=begin(&c,20,1,1);
        let b=begin(&c,30,3,3);
        let h=c.successor(&h,Transition::Begin(a)).unwrap();
        assert_eq!(h.revision(),2);assert_eq!(h.pending().unwrap().transaction,a);
        assert!(c.successor(&h,Transition::Begin(b)).is_err());
        let end=Terminal{outcome:Outcome::Confirmed,root:c.root(3,[3;32]),evidence:[12;32]};
        assert!(c.successor(&h,Transition::Close{transaction:b.anchor.transaction,terminal:end}).is_err());
        assert!(c.successor(&h,Transition::Close{transaction:a.anchor.transaction,terminal:end}).is_err());
        let h=c.successor(&h,Transition::BindRetention(retained(&c,a))).unwrap();
        let h=c.successor(&h,Transition::Close{transaction:a.anchor.transaction,terminal:end}).unwrap();
        assert!(h.pending().is_none());assert_eq!(h.revision(),4);
        assert!(c.successor(&h,Transition::Begin(a)).is_err());
        let mut bad=b;bad.authorities[0]=a.authorities[2];
        assert!(c.successor(&h,Transition::Begin(bad)).is_err());
        bad=b;bad.authorities[0]=c.location_binding;
        assert!(c.successor(&h,Transition::Begin(bad)).is_err());
        bad=b;bad.anchor.root=c.root(2,[2;32]);
        assert!(c.successor(&h,Transition::Begin(bad)).is_err());
        bad=b;bad.anchor.root=c.root(3,[9;32]);
        assert!(c.successor(&h,Transition::Begin(bad)).is_err());
        bad=b;bad.anchor.location=[99;32];
        assert!(c.successor(&h,Transition::Begin(bad)).is_err());
        let next=c.successor(&h,Transition::Begin(b)).unwrap();
        let next=c.successor(&next,Transition::BindRetention(retained(&c,b))).unwrap();
        let end=Terminal{outcome:Outcome::Reverted,root:c.root(5,[5;32]),evidence:[13;32]};
        let final_h=c.successor(&next,Transition::Close{transaction:b.anchor.transaction,terminal:end}).unwrap();
        assert_eq!(final_h.revision(),7);assert_eq!(final_h.entries.len(),2);
        let bytes=c.encode(&final_h).unwrap();
        assert_eq!(c.decode(&bytes).unwrap(),final_h);
        assert!(c.decode(&bytes[..bytes.len()-1]).is_err());
        for pos in [0,8,40,48,HEADER+296]{
            let mut changed=bytes.clone();changed[pos]^=0x80;
            assert!(c.decode(&changed).is_err());
        }
        let p=TransitionPlan{prior:digest(&c.encode(&h).unwrap()),next:digest(&c.encode(&next).unwrap())};
        let q=TransitionPlan{prior:p.next,next:digest(&bytes)};
        assert_ne!(c.authorization(p),c.authorization(q));
        let mut other=context();other.owner=[99;32];
        assert_ne!(c.authorization(p),other.authorization(p));
    }

    #[test]
    fn inventory_encoding_scales_past_one_nv_slot_and_rejects_noncanonical_pending(){
        let c=context();
        let mut h=empty();
        // This is a storage/codec test, not a practical TPM index quota.
        for i in 0..24u64{
            let id=|n:u64|{
                let mut d=[0x55;32];d[..8].copy_from_slice(&n.to_le_bytes());d
            };
            let transaction=Transaction{anchor:OtaAnchor{transaction:id(6*i+1),
                location:[10;32],root:c.root(i+1,[1;32])},release:[11;32],
                authorities:core::array::from_fn(|j|id(6*i+2+j as u64))};
            h=c.successor(&h,Transition::Begin(transaction)).unwrap();
            h=c.successor(&h,Transition::BindRetention(retained(&c,transaction))).unwrap();
            let terminal=Terminal{outcome:Outcome::Confirmed,root:c.root(i+2,[1;32]),evidence:[12;32]};
            h=c.successor(&h,Transition::Close{transaction:transaction.anchor.transaction,terminal}).unwrap();
        }
        let bytes=c.encode(&h).unwrap();
        assert!(bytes.len()>nv_checkpoint::MAX_PAYLOAD);
        assert_eq!(c.decode(&bytes).unwrap(),h);
        assert_eq!(h.revision(),73);
        h.entries[0].terminal=None;
        assert!(c.encode(&h).is_err());
    }
}
