//! Experimental pooled logical OTA journals. A dedicated physical
//! OtaAuxiliary selector commits the entire logical state atomically.
//! This is NOT a raw NvDigest implementation: logical digests are
//! derived evidence, not independent TPM reads. Only a trusted
//! coordinator holding pool, inventory and selector leases may approve
//! transitions. Integration with retention/restore is a separate step.
use super::*;
use block_dev::BLOCK_SIZE;
use crate::nv_checkpoint::Checkpoint;

const MAGIC:&[u8;8]=b"SOSOAX01";
const HEADER:usize=120;
const DOMAINS:[Domain;5]=[Domain::OtaRetention,Domain::OtaRestore,
    Domain::OtaCoordinator,Domain::OtaRetire,Domain::OtaReclaim];

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Identity{
    pub transaction:[u8;32],
    pub anchor:[u8;32],
    pub release:[u8;32],
}
impl Identity{
    pub fn new(anchor:OtaAnchor,release:[u8;32])->Result<Self,Error>{
        if release==[0;32]{return Err(Error::Authentication);}
        Ok(Self{transaction:anchor.transaction,anchor:anchor.commitment()?,release})
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct LogicalPin{
    pub binding:[u8;32],
    pub digest:[u8;32],
    pub revision:u64,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Observation{
    pub pin:LogicalPin,
    pub checkpoint:Option<Checkpoint>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Change{
    Enroll(Identity),
    Advance{identity:Identity,domain:Domain,expected:LogicalPin,next:Checkpoint},
}
// Which inventory states may use the selected logical receipt. Each
// caller names its own phase: a selected reversal archive must never
// become readable through the forward or confirmation gates.
#[cfg(feature="a2-confirmation")]
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Access{Forward,Confirmation,ReversalRequest,Restore,Reverting}
#[cfg(feature="a2-confirmation")]
impl Access{
    fn admits(self,e:&super::Entry)->bool{
        match self{
            Self::Forward=>e.archive.is_none() && e.terminal.is_none(),
            Self::Confirmation=>e.archive.is_none() &&
                e.terminal.is_none_or(|t|t.outcome==Outcome::Confirmed),
            // The archive may already be selected after a lost response,
            // but no restore has begun and health was never accredited.
            Self::ReversalRequest=>e.prepared.is_some() && e.health.is_none() &&
                e.restored_journal.is_none() && e.terminal.is_none(),
            Self::Restore=>e.archive.is_some() && Self::ReversalRequest.admits(e),
            // From the restored root to the readback of its own closure.
            Self::Reverting=>e.prepared.is_some() && e.archive.is_some() && e.health.is_none() &&
                e.terminal.is_none_or(|t|t.outcome==Outcome::Reverted && e.restored_journal.is_some()),
        }
    }
    // Logical records this phase may already have selected. Its caller
    // authenticates their contents; all others must still be unused.
    fn holds(self,domain:Domain)->bool{
        matches!(self,Self::Restore|Self::Reverting) && matches!(domain,Domain::OtaRestore|Domain::OtaCoordinator)
    }
    fn follows(self,predecessor:RootPin,live:RootPin)->bool{
        live==predecessor || (matches!(self,Self::Restore|Self::Reverting) &&
            predecessor.generation.checked_add(1)==Some(live.generation))
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Plan{pub prior:[u8;32],pub next:[u8;32],pub operation:[u8;32],pub inventory:[u8;32]}

#[derive(Clone,Debug,PartialEq,Eq)]
struct Entry{
    id:Identity,
    cells:[Option<Vec<u8>>;5],
}
#[derive(Clone,Debug,PartialEq,Eq)]
struct State{revision:u64,entries:Vec<Entry>}
impl State{
    fn empty()->Self{Self{revision:1,entries:Vec::new()}}
}
struct Scope{context:Context,inventory:[u8;32]}
impl Scope{
    fn new(profile:&MountProfile,owner:[u8;32],inventory:[u8;32])->Result<Self,Error>{
        let context=Context::new(profile,owner)?;
        if context.reserved.contains(&inventory){return Err(Error::Authentication);}
        Ok(Self{context,inventory})
    }
    fn id_bytes(id:Identity)->[u8;96]{
        let mut b=[0;96];b[..32].copy_from_slice(&id.transaction);
        b[32..64].copy_from_slice(&id.anchor);b[64..].copy_from_slice(&id.release);b
    }
    fn check_id(&self,id:Identity)->Result<(),Error>{
        if self.context.reserved.contains(&id.transaction) || id.transaction==self.inventory ||
            id.anchor==[0;32] || id.release==[0;32]{return Err(Error::Authentication);}
        Ok(())
    }
    fn hash(&self,label:&[u8],parts:&[&[u8]])->[u8;32]{
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(label);h.update(self.context.profile);h.update(self.context.owner);
        h.update(self.inventory);
        for p in parts{h.update(p);}
        h.finalize().into()
    }
    fn binding(&self,id:Identity,domain:Domain)->[u8;32]{
        self.hash(b"soso logical OTA authority v1\0",&[&Self::id_bytes(id),&[domain as u8]])
    }
    fn initial(&self,id:Identity,domain:Domain)->[u8;32]{
        self.hash(b"soso logical OTA unused v1\0",&[&self.binding(id,domain)])
    }
    fn index(domain:Domain)->Result<usize,Error>{
        DOMAINS.iter().position(|d|*d==domain).ok_or(Error::InvalidContext)
    }
    fn observe(&self,e:&Entry,domain:Domain)->Result<Observation,Error>{
        let binding=self.binding(e.id,domain);
        let initial=self.initial(e.id,domain);
        if binding==[0;32] || initial==[0;32] || binding==initial{return Err(Error::Authentication);}
        let Some(raw)=&e.cells[Self::index(domain)?]else{
            return Ok(Observation{pin:LogicalPin{binding,digest:initial,revision:0},checkpoint:None});
        };
        let block:&[u8;BLOCK_SIZE]=raw.as_slice().try_into().map_err(|_|Error::InvalidEnvelope)?;
        let (previous,c)=nv_checkpoint::decode(domain,block)?;
        if (c.revision==1)!=(previous==initial){return Err(Error::Authentication);}
        let value=nv_checkpoint::extended(previous,nv_checkpoint::commitment(domain,binding,block));
        if value==initial || value==[0;32]{return Err(Error::Authentication);}
        Ok(Observation{pin:LogicalPin{binding,digest:value,revision:c.revision},checkpoint:Some(c)})
    }
    fn validate(&self,s:&State)->Result<(),Error>{
        let mut revision=1u64;
        let mut previous=None;
        let mut used=BTreeSet::new();
        used.extend(self.context.reserved.iter().copied());used.insert(self.inventory);
        for e in &s.entries{
            self.check_id(e.id)?;
            if previous.is_some_and(|p|p>=e.id.transaction) || !used.insert(e.id.transaction){
                return Err(Error::Authentication);
            }
            previous=Some(e.id.transaction);
            revision=revision.checked_add(1).ok_or(Error::InvalidContext)?;
            for d in DOMAINS{
                let pin=self.observe(e,d)?.pin;
                if !used.insert(pin.binding){return Err(Error::Authentication);}
                revision=revision.checked_add(pin.revision).ok_or(Error::InvalidContext)?;
            }
        }
        if revision!=s.revision{return Err(Error::Authentication);}
        Ok(())
    }
    fn encode(&self,s:&State)->Result<Vec<u8>,Error>{
        self.validate(s)?;
        let mut len=HEADER;
        for e in &s.entries{
            len=len.checked_add(101).ok_or(Error::InvalidContext)?;
            for b in e.cells.iter().flatten(){len=len.checked_add(b.len()).ok_or(Error::InvalidContext)?;}
        }
        let mut b=Vec::new();b.try_reserve_exact(len).map_err(|_|Error::InvalidContext)?;
        b.extend_from_slice(MAGIC);b.extend_from_slice(&self.context.profile);
        b.extend_from_slice(&self.context.owner);b.extend_from_slice(&self.inventory);
        b.extend_from_slice(&s.revision.to_le_bytes());
        b.extend_from_slice(&u64::try_from(s.entries.len()).map_err(|_|Error::InvalidContext)?.to_le_bytes());
        for e in &s.entries{
            b.extend_from_slice(&Self::id_bytes(e.id));
            for cell in &e.cells{
                b.push(u8::from(cell.is_some()));
                if let Some(raw)=cell{b.extend_from_slice(raw);}
            }
        }
        Ok(b)
    }
    fn decode(&self,b:&[u8])->Result<State,Error>{
        if b.len()<HEADER || &b[..8]!=MAGIC || b[8..40]!=self.context.profile ||
            b[40..72]!=self.context.owner || b[72..104]!=self.inventory{return Err(Error::Authentication);}
        let revision=u64::from_le_bytes(b[104..112].try_into().unwrap());
        let count=usize::try_from(u64::from_le_bytes(b[112..120].try_into().unwrap()))
            .map_err(|_|Error::InvalidEnvelope)?;
        if count>(b.len()-HEADER)/101{return Err(Error::InvalidEnvelope);}
        let mut at=HEADER;
        fn take<'a>(b:&'a [u8],at:&mut usize,n:usize)->Result<&'a [u8],Error>{
            let end=at.checked_add(n).ok_or(Error::InvalidEnvelope)?;
            let raw=b.get(*at..end).ok_or(Error::InvalidEnvelope)?;*at=end;Ok(raw)
        }
        let mut entries=Vec::new();entries.try_reserve_exact(count).map_err(|_|Error::InvalidContext)?;
        for _ in 0..count{
            let raw=take(b,&mut at,96)?;
            let id=Identity{transaction:raw[..32].try_into().unwrap(),anchor:raw[32..64].try_into().unwrap(),
                release:raw[64..96].try_into().unwrap()};
            let mut cells=core::array::from_fn(|_|None);
            for c in &mut cells{
                match take(b,&mut at,1)?[0]{
                    0=>{},
                    1=>{let raw=take(b,&mut at,BLOCK_SIZE)?;
                        let mut v=Vec::new();v.try_reserve_exact(BLOCK_SIZE).map_err(|_|Error::InvalidContext)?;
                        v.extend_from_slice(raw);*c=Some(v);},
                    _=>return Err(Error::InvalidEnvelope),
                }
            }
            entries.push(Entry{id,cells});
        }
        if at!=b.len(){return Err(Error::InvalidEnvelope);}
        let state=State{revision,entries};
        self.validate(&state)?;Ok(state)
    }
    fn entry<'a>(&self,s:&'a State,id:Identity)->Result<&'a Entry,Error>{
        let at=s.entries.binary_search_by_key(&id.transaction,|e|e.id.transaction)
            .map_err(|_|Error::Authentication)?;
        let e=&s.entries[at];if e.id!=id{return Err(Error::Authentication);}Ok(e)
    }
    fn successor(&self,s:&State,c:&Change)->Result<State,Error>{
        let mut next=s.clone();
        match c{
            Change::Enroll(id)=>{
                self.check_id(*id)?;
                let at=match next.entries.binary_search_by_key(&id.transaction,|e|e.id.transaction){
                    Ok(_)=>return Err(Error::Authentication),Err(i)=>i};
                next.entries.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                next.entries.insert(at,Entry{id:*id,cells:core::array::from_fn(|_|None)});
            },
            Change::Advance{identity,domain,expected,next:value}=>{
                let at=next.entries.binary_search_by_key(&identity.transaction,|e|e.id.transaction)
                    .map_err(|_|Error::Authentication)?;
                let e=&mut next.entries[at];
                if e.id!=*identity || self.observe(e,*domain)?.pin!=*expected ||
                    expected.revision.checked_add(1)!=Some(value.revision){return Err(Error::Authentication);}
                let block=nv_checkpoint::encode(*domain,expected.digest,value)?;
                e.cells[Self::index(*domain)?]=Some(block.to_vec());
            },
        }
        next.revision=next.revision.checked_add(1).ok_or(Error::InvalidContext)?;
        self.validate(&next)?;Ok(next)
    }
    fn operation(&self,c:&Change)->Result<[u8;32],Error>{
        match c{
            Change::Enroll(id)=>Ok(self.hash(b"soso logical OTA enroll v1\0",&[&Self::id_bytes(*id)])),
            Change::Advance{identity,domain,expected,next}=>{
                let block=nv_checkpoint::encode(*domain,expected.digest,next)?;
                Ok(self.hash(b"soso logical OTA advance v1\0",&[&Self::id_bytes(*identity),
                    &[ *domain as u8 ],&expected.binding,&expected.revision.to_le_bytes(),&block]))
            }
        }
    }
    fn approval(&self,p:Plan)->[u8;32]{
        self.hash(b"soso logical OTA approved CAS v2\0",&[&p.prior,&p.next,&p.operation,&p.inventory])
    }
    fn selected_effect(&self,s:&State,c:&Change)->Result<(),Error>{
        match c{
            Change::Enroll(id)=>{
                if self.entry(s,*id)?.cells.iter().any(Option::is_some){return Err(Error::Authentication);}
            },
            Change::Advance{identity,domain,expected,next}=>{
                let e=self.entry(s,*identity)?;
                let raw=e.cells[Self::index(*domain)?].as_ref().ok_or(Error::Authentication)?;
                if expected.binding!=self.binding(*identity,*domain) ||
                    expected.revision.checked_add(1)!=Some(next.revision) ||
                    raw.as_slice()!=nv_checkpoint::encode(*domain,expected.digest,next)?.as_slice(){
                    return Err(Error::Authentication);
                }
            },
        }
        Ok(())
    }
}

/// A dedicated physically selected registry, not a second view of
/// inventory NV. The supplied inventory binding must be independently
/// pinned. Enrollment/advance approval must originate from a trusted
/// coordinator that has verified the selected inventory and receipts.
/// These low-level methods do not interpret retention or A2 payloads.
pub struct Auxiliary<'a,N,S>{scope:Scope,records:Records<'a,N,S>,fenced:bool}
impl<'a,N:NvDigest,S:Slots> Auxiliary<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,profile:&MountProfile,
        inventory_binding:[u8;32])->Result<Self,Error>{
        let scope=Scope::new(profile,journal.binding(),inventory_binding)?;
        let records=Records::new(journal,Domain::OtaAuxiliary,scope.context.config.pool)?;
        Ok(Self{scope,records,fenced:false})
    }
    pub fn authorities(&self,id:Identity)->Result<[[u8;32];5],Error>{
        self.scope.check_id(id)?;
        Ok(core::array::from_fn(|i|self.scope.binding(id,DOMAINS[i])))
    }
    pub fn preview_genesis(&mut self,pool:&mut impl RegistryPool,initial:[u8;32])->Result<[u8;32],Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{self.scope.context.check_pool(pool)?;
            self.records.preview_initialize(pool,initial,&self.scope.encode(&State::empty())?,&[])})();
        if result.is_err(){self.fenced=true;}result
    }
    pub fn initialize(&mut self,pool:&mut impl RegistryPool,initial:[u8;32],approved:[u8;32])->Result<(),Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{self.scope.context.check_pool(pool)?;
            self.records.resume_initialize(pool,initial,approved,&self.scope.encode(&State::empty())?,&[])?;
            Ok(())})();
        if result.is_err(){self.fenced=true;}result
    }
    fn current(&mut self,pool:&mut impl RegistryPool)->Result<(crate::pool_records::Selected,State,Vec<u8>),Error>{
        if self.fenced{return Err(Error::Authentication);}
        self.scope.context.check_pool(pool)?;
        let (selected,b)=self.records.recover(pool)?;
        let state=self.scope.decode(&b)?;
        if selected.revision!=state.revision || !selected.authorization.is_empty(){return Err(Error::Authentication);}
        Ok((selected,state,b))
    }
    pub fn observe(&mut self,pool:&mut impl RegistryPool,id:Identity,domain:Domain)->Result<Observation,Error>{
        let result=(||{let (_,s,_)=self.current(pool)?;self.scope.observe(self.scope.entry(&s,id)?,domain)})();
        if result.is_err(){self.fenced=true;}result
    }
    /// Whether this exact transaction already has its logical records.
    /// The same transaction under another identity is never a plain no.
    #[cfg(feature="a2-confirmation")]
    pub(super) fn enrolled(&mut self,pool:&mut impl RegistryPool,id:Identity)->Result<bool,Error>{
        let result=(||{
            let (_,s,_)=self.current(pool)?;
            match s.entries.binary_search_by_key(&id.transaction,|e|e.id.transaction){
                Ok(at) if s.entries[at].id==id=>Ok(true),
                Ok(_)=>Err(Error::Authentication),
                Err(_)=>Ok(false),
            }
        })();if result.is_err(){self.fenced=true;}result
    }
    // Do not admit an arbitrary caller-supplied History snapshot.
    // Reopen the independently selected inventory under the same pool
    // lease. The physical selector bindings must be different.
    fn admission<I:NvDigest,V:Slots>(&self,pool:&mut impl RegistryPool,
        inventory:&mut Inventory<'_,I,V>,c:&Change)->Result<[u8;32],Error>{
        if inventory.context.owner!=self.scope.inventory ||
            inventory.context.profile!=self.scope.context.profile ||
            inventory.context.config!=self.scope.context.config{return Err(Error::Authentication);}
        let id=match c{Change::Enroll(id)=>*id,Change::Advance{identity,..}=>*identity};
        let history=inventory.current(pool)?;
        let e=history.entries().iter().find(|e|e.transaction.anchor.transaction==id.transaction)
            .ok_or(Error::Authentication)?;
        if Identity::new(e.transaction.anchor,e.transaction.release)?!=id ||
            self.authorities(id)?!=e.transaction.authorities{return Err(Error::Authentication);}
        match c{
            Change::Enroll(_)=>{
                if e.retained.is_some() || e.prepared.is_some() || e.terminal.is_some(){
                    return Err(Error::Authentication);
                }
            },
            Change::Advance{domain,..}=>{
                Scope::index(*domain)?;
                // Retirement records exist only after the closure, and
                // after it nothing else may change.
                if e.terminal.is_some()!=matches!(domain,Domain::OtaRetire|Domain::OtaReclaim){
                    return Err(Error::Authentication);
                }
            },
        }
        Ok(digest(&inventory.context.encode(&history)?))
    }

    /// Typed enrollment: five logical identities are authorized only
    /// after the exact Begin is independently selected. No additional
    /// TPM index or slot pair is created for the transaction.
    pub fn preview_enrollment<I:NvDigest,V:Slots>(&mut self,pool:&mut impl RegistryPool,
        inventory:&mut Inventory<'_,I,V>,id:Identity)->Result<(Plan,[u8;32]),Error>{
        self.preview(pool,inventory,&Change::Enroll(id))
    }
    pub fn select_enrollment<I:NvDigest,V:Slots>(&mut self,pool:&mut impl RegistryPool,
        inventory:&mut Inventory<'_,I,V>,id:Identity,plan:Plan,approved:[u8;32])->Result<(),Error>{
        self.publish(pool,inventory,&Change::Enroll(id),plan,approved)
    }

    /// Get the exact pending capture context from both authorities.
    /// No new copy can be prepared after forward progress or a terminal
    /// decision. The live root must still be the captured anchor.
    fn retention_context<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,I:NvDigest,V:Slots>(
        &mut self,inventory:&mut Inventory<'_,I,V>,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey,id:Identity)->Result<(History,Transaction,Observation),Error>{
        if self.fenced || inventory.context.owner!=self.scope.inventory ||
            inventory.context.profile!=self.scope.context.profile ||
            inventory.context.config!=self.scope.context.config ||
            reloc.config!=self.scope.context.config ||
            reloc.journal.binding()!=self.scope.context.location_binding{
            return Err(Error::Authentication);
        }
        let history=inventory.current(pool)?;
        let e=history.pending().ok_or(Error::Authentication)?;
        let t=e.transaction;
        if Identity::new(t.anchor,t.release)?!=id || self.authorities(id)?!=t.authorities ||
            e.prepared.is_some() || e.archive.is_some() || e.trial.is_some(){
            return Err(Error::Authentication);
        }
        reloc.verify_ota_anchor(pool,root,key,t.anchor,t.anchor.commitment()?)?;
        let observed=self.observe(pool,id,Domain::OtaRetention)?;
        if let Some(record)=e.retained{
            let checkpoint=observed.checkpoint.as_ref().ok_or(Error::Authentication)?;
            if RetainedRoot::decode(reloc.config,id.transaction,checkpoint)?!=record{
                return Err(Error::Authentication);
            }
        }
        Ok((history,t,observed))
    }

    fn verify_capture<P:EncryptedPool>(config:Config,pool:&mut P,key:&DataKey,
        t:Transaction,record:RetainedRoot)->Result<Checkpoint,Error>{
        if record.anchor!=t.anchor ||
            pool.encrypted_role(record.allocation).map_err(|_|Error::Authentication)?
                !=soso_storage_pool::EncryptedRole::Retention{
            return Err(Error::Authentication);
        }
        let c=record.checkpoint(config,t.anchor.transaction)?;
        super::super::retention::verify_retained_copy(config,pool,key,record)?;
        Ok(c)
    }
    /// Verify the selected logical retention receipt against the
    /// inventory and all four unused logical auxiliaries, even after
    /// the live root advances. No invented NvDigest or historical
    /// RootAuthority that can mutate the live root.
    #[cfg(feature="a2-confirmation")]
    pub(super) fn verify_forward<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,context:&Context,e:&super::Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>{
        self.verify_receipt(context,e,reloc,pool,root,key,Access::Forward)
    }

    #[cfg(feature="a2-confirmation")]
    pub(super) fn verify_confirmation<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,context:&Context,e:&super::Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>{
        self.verify_receipt(context,e,reloc,pool,root,key,Access::Confirmation)
    }

    /// Receipt gate of a reversal REQUEST only. The live root must
    /// still be the archived predecessor. It grants no restore: the
    /// logical restore and coordinator records must remain unused.
    #[cfg(feature="a2-confirmation")]
    pub(super) fn verify_reversal_request<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,context:&Context,e:&super::Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey)->Result<RetainedRoot,Error>{
        self.verify_receipt(context,e,reloc,pool,root,key,Access::ReversalRequest)
    }

    #[cfg(feature="a2-confirmation")]
    fn verify_receipt<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,context:&Context,e:&super::Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey,access:Access)->Result<RetainedRoot,Error>{
        let result=(||{
            if context.owner!=self.scope.inventory || context.profile!=self.scope.context.profile ||
                context.config!=self.scope.context.config || reloc.config!=context.config ||
                reloc.journal.binding()!=context.location_binding ||
                !access.admits(e){return Err(Error::Authentication);}
            let t=e.transaction;
            let id=Identity::new(t.anchor,t.release)?;
            if self.authorities(id)?!=t.authorities{return Err(Error::Authentication);}
            let (_,state,before)=self.current(pool)?;
            let cell=self.scope.entry(&state,id)?;
            let record=e.retained.ok_or(Error::Authentication)?;
            let c=Self::verify_capture(context.config,pool,key,t,record)?;
            if self.scope.observe(cell,Domain::OtaRetention)?.checkpoint!=Some(c){
                return Err(Error::Authentication);
            }
            for d in DOMAINS.into_iter().skip(1).filter(|d|!access.holds(*d)){
                let o=self.scope.observe(cell,d)?;
                if o.pin.revision!=0 || o.checkpoint.is_some(){return Err(Error::Authentication);}
            }
            let live=root.current()?;
            if e.terminal.is_some_and(|t|t.root!=live) ||
                e.archive.is_some_and(|a|!access.follows(a.predecessor,live)) ||
                live.generation<record.anchor.root.generation ||
                (live.generation==record.anchor.root.generation && live!=record.anchor.root){
                return Err(Error::Authentication);
            }
            let anchor=reloc.ota_anchor(pool,root,key,id.transaction,live)?;
            if anchor.location!=record.anchor.location || self.current(pool)?.2!=before ||
                root.current()?!=live{return Err(Error::Authentication);}
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Receipt gate while restoring. The live root is the archived
    /// predecessor or one generation later; only the selected logical
    /// restore receipt tells whether that successor is the right one.
    #[cfg(feature="a2-confirmation")]
    pub(super) fn verify_restore<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,context:&Context,e:&super::Entry,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey,reverting:bool)->Result<RetainedRoot,Error>{
        self.verify_receipt(context,e,reloc,pool,root,key,
            if reverting{Access::Reverting}else{Access::Restore})
    }

    /// Selected retirement grant and reclaim record of a closed entry.
    /// The restore pair must be there exactly when it was reversed. Does
    /// not open the retained copy, which may already be released.
    #[cfg(feature="a2-confirmation")]
    pub(super) fn verify_closed(&mut self,context:&Context,e:&super::Entry,pool:&mut impl RegistryPool)
        ->Result<(Option<Checkpoint>,Option<Checkpoint>),Error>{
        let result=(||{
            let t=e.transaction;
            let id=Identity::new(t.anchor,t.release)?;
            if context.owner!=self.scope.inventory || context.profile!=self.scope.context.profile ||
                context.config!=self.scope.context.config || e.terminal.is_none() ||
                self.authorities(id)?!=t.authorities{return Err(Error::Authentication);}
            let (_,state,_)=self.current(pool)?;
            let cell=self.scope.entry(&state,id)?;
            let record=e.retained.ok_or(Error::Authentication)?;
            if self.scope.observe(cell,Domain::OtaRetention)?.checkpoint!=
                Some(record.checkpoint(context.config,id.transaction)?){return Err(Error::Authentication);}
            for d in [Domain::OtaRestore,Domain::OtaCoordinator]{
                if self.scope.observe(cell,d)?.checkpoint.is_some()!=e.archive.is_some(){
                    return Err(Error::Authentication);
                }
            }
            Ok((self.scope.observe(cell,Domain::OtaRetire)?.checkpoint,
                self.scope.observe(cell,Domain::OtaReclaim)?.checkpoint))
        })();if result.is_err(){self.fenced=true;}result
    }
    #[cfg(feature="a2-confirmation")]
    pub(super) fn owner(&self)->[u8;32]{self.scope.context.owner}

    /// The change which selects `next`. If it is already selected after
    /// a lost response, rebuild the very same change from its stored
    /// predecessor, so that only the original approval matches.
    #[cfg(feature="a2-confirmation")]
    pub(super) fn advance_to(&mut self,pool:&mut impl RegistryPool,id:Identity,domain:Domain,
        next:Checkpoint)->Result<Change,Error>{
        let result=(||{
            let (_,state,_)=self.current(pool)?;
            let cell=self.scope.entry(&state,id)?;
            let o=self.scope.observe(cell,domain)?;
            let mut expected=o.pin;
            if o.checkpoint.as_ref()==Some(&next){
                let raw=cell.cells[Scope::index(domain)?].as_ref().ok_or(Error::Authentication)?;
                let block:&[u8;BLOCK_SIZE]=raw.as_slice().try_into().map_err(|_|Error::InvalidEnvelope)?;
                expected.digest=nv_checkpoint::decode(domain,block)?.0;
                expected.revision=next.revision.checked_sub(1).ok_or(Error::Authentication)?;
            }
            Ok(Change::Advance{identity:id,domain,expected,next})
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Re-read all logical auxiliaries under the selected physical
    /// checkpoint after kernel measurements as well as before writes.
    #[cfg(feature="a2-confirmation")]
    pub(super) fn verify_unused_forward(&mut self,pool:&mut impl RegistryPool,e:&super::Entry)
        ->Result<(),Error>{
        self.unused_initials(pool,e,Access::Forward).map(|_|())
    }

    #[cfg(feature="a2-confirmation")]
    pub(super) fn verify_unused_reversal_request(&mut self,pool:&mut impl RegistryPool,e:&super::Entry)
        ->Result<(),Error>{
        self.unused_initials(pool,e,Access::ReversalRequest).map(|_|())
    }

    #[cfg(feature="a2-confirmation")]
    pub(super) fn confirmation_initials(&mut self,pool:&mut impl RegistryPool,e:&super::Entry)
        ->Result<[[u8;32];4],Error>{
        self.unused_initials(pool,e,Access::Confirmation)
    }

    #[cfg(feature="a2-confirmation")]
    fn unused_initials(&mut self,pool:&mut impl RegistryPool,e:&super::Entry,access:Access)
        ->Result<[[u8;32];4],Error>{
        let result=(||{
            let t=e.transaction;
            let id=Identity::new(t.anchor,t.release)?;
            if self.authorities(id)?!=t.authorities || !access.admits(e){
                return Err(Error::Authentication);
            }
            let (_,state,_)=self.current(pool)?;
            let cell=self.scope.entry(&state,id)?;
            let record=e.retained.ok_or(Error::Authentication)?;
            if self.scope.observe(cell,Domain::OtaRetention)?.checkpoint!=
                Some(record.checkpoint(self.scope.context.config,id.transaction)?){
                return Err(Error::Authentication);
            }
            for d in DOMAINS.into_iter().skip(1){
                let o=self.scope.observe(cell,d)?;
                if o.pin.revision!=0 || o.checkpoint.is_some(){return Err(Error::Authentication);}
            }
            Ok(core::array::from_fn(|i|self.scope.initial(id,DOMAINS[i+1])))
        })();if result.is_err(){self.fenced=true;}result
    }

    fn retention_change(&self,id:Identity,c:Checkpoint)->Change{
        Change::Advance{identity:id,domain:Domain::OtaRetention,
            expected:LogicalPin{binding:self.scope.binding(id,Domain::OtaRetention),
                digest:self.scope.initial(id,Domain::OtaRetention),revision:0},next:c}
    }

    /// Prepare a real retained ciphertext graph. The exact anchor
    /// requires separate approval before allocating or copying pages.
    /// A selected logical receipt is recovered, never rewritten.
    /// A staged copy is not authority to restore or prepare the root.
    pub fn stage_retention<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,I:NvDigest,V:Slots>(
        &mut self,inventory:&mut Inventory<'_,I,V>,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey,id:Identity,authorized_anchor:[u8;32],
        copy_memory_bytes:usize)->Result<RetainedRoot,Error>{
        let result=(||{
            let (before,t,observed)=self.retention_context(inventory,reloc,pool,root,key,id)?;
            if t.anchor.commitment()?!=authorized_anchor{return Err(Error::Authentication);}
            let record=if let Some(c)=&observed.checkpoint{
                RetainedRoot::decode(reloc.config,id.transaction,c)?
            }else{
                super::super::retention::stage_retained_copy(reloc.config,reloc,pool,root,key,
                    t.anchor,authorized_anchor,copy_memory_bytes)?
            };
            Self::verify_capture(reloc.config,pool,key,t,record)?;
            reloc.verify_ota_anchor(pool,root,key,t.anchor,authorized_anchor)?;
            if inventory.current(pool)?!=before || self.observe(pool,id,Domain::OtaRetention)?!=observed{
                return Err(Error::Authentication);
            }
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Read-only candidate for the exact first logical retention
    /// receipt. Approval of the anchor is not approval of this CAS.
    pub fn preview_retention<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,I:NvDigest,V:Slots>(
        &mut self,inventory:&mut Inventory<'_,I,V>,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey,id:Identity,record:RetainedRoot)
        ->Result<(Plan,[u8;32]),Error>{
        let result=(||{
            let (before,t,observed)=self.retention_context(inventory,reloc,pool,root,key,id)?;
            let c=Self::verify_capture(reloc.config,pool,key,t,record)?;
            if observed.checkpoint.is_some(){return Err(Error::Authentication);}
            if inventory.current(pool)?!=before{return Err(Error::Authentication);}
            let change=self.retention_change(id,c);
            self.preview(pool,inventory,&change)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Select only the verified exact graph under the approved CAS.
    /// Lost response is recovered by the original plan; no new
    /// retention index, no root CAS and no EFI operation.
    pub fn select_retention<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,I:NvDigest,V:Slots>(
        &mut self,inventory:&mut Inventory<'_,I,V>,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey,id:Identity,record:RetainedRoot,plan:Plan,
        approved:[u8;32])->Result<(),Error>{
        let result=(||{
            let (before,t,observed)=self.retention_context(inventory,reloc,pool,root,key,id)?;
            let c=Self::verify_capture(reloc.config,pool,key,t,record)?;
            if observed.checkpoint.as_ref().is_some_and(|old|old!=&c){
                return Err(Error::Authentication);
            }
            let change=self.retention_change(id,c.clone());
            self.publish(pool,inventory,&change,plan,approved)?;
            if self.observe(pool,id,Domain::OtaRetention)?.checkpoint!=Some(c) ||
                inventory.current(pool)?!=before{return Err(Error::Authentication);}
            reloc.verify_ota_anchor(pool,root,key,t.anchor,t.anchor.commitment()?)?;
            Ok(())
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Bind the independently selected logical receipt into the
    /// inventory, with its own separate approval. This is equivalent
    /// to the physical retention receipt gate for this capture phase;
    /// forward application still needs a multiplex-aware verifier.
    pub fn bind_retention<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,I:NvDigest,V:Slots>(
        &mut self,inventory:&mut Inventory<'_,I,V>,reloc:&mut Relocation<'_,M,T>,
        pool:&mut P,root:&mut A,key:&DataKey,id:Identity,record:RetainedRoot,
        plan:TransitionPlan,approved:[u8;32])->Result<History,Error>{
        let result=(||{
            let (_,t,observed)=self.retention_context(inventory,reloc,pool,root,key,id)?;
            let c=Self::verify_capture(reloc.config,pool,key,t,record)?;
            if observed.checkpoint!=Some(c){return Err(Error::Authentication);}
            let h=inventory.publish_inner(reloc,pool,root,key,Transition::BindRetention(record),plan,approved)?;
            if h.pending().and_then(|e|e.retained)!=Some(record) ||
                self.observe(pool,id,Domain::OtaRetention)?.pin!=observed.pin{
                return Err(Error::Authentication);
            }
            Ok(h)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// The selected inventory supplies the identity, not the
    /// checkpoint's semantic authorization. The caller still must
    /// verify the corresponding retention or A2 receipt and approve
    /// the exact logical operation before publication.
    pub(crate) fn preview<I:NvDigest,V:Slots>(&mut self,pool:&mut impl RegistryPool,
        inventory:&mut Inventory<'_,I,V>,c:&Change)->Result<(Plan,[u8;32]),Error>{
        let result=(||{
            let inventory_pin=self.admission(pool,inventory,c)?;
            let (_,s,b)=self.current(pool)?;
            let next=self.scope.encode(&self.scope.successor(&s,c)?)?;
            let plan=Plan{prior:digest(&b),next:digest(&next),operation:self.scope.operation(c)?,inventory:inventory_pin};
            Ok((plan,self.scope.approval(plan)))
        })();if result.is_err(){self.fenced=true;}result
    }
    pub(crate) fn publish<I:NvDigest,V:Slots>(&mut self,pool:&mut impl RegistryPool,
        inventory:&mut Inventory<'_,I,V>,c:&Change,plan:Plan,approved:[u8;32])->Result<(),Error>{
        let result=(||{
            if self.scope.approval(plan)!=approved || approved==[0;32] ||
                self.scope.operation(c)?!=plan.operation{return Err(Error::Authentication);}
            if plan.prior==plan.next || self.admission(pool,inventory,c)?!=plan.inventory{
                return Err(Error::Authentication);
            }
            let (selected,s,b)=self.current(pool)?;
            if digest(&b)==plan.next{return self.scope.selected_effect(&s,c);}
            if digest(&b)!=plan.prior{return Err(Error::Authentication);}
            let next=self.scope.encode(&self.scope.successor(&s,c)?)?;
            if digest(&next)!=plan.next{return Err(Error::Authentication);}
            self.records.publish(pool,&selected,&next,&[])?;
            let (_,_,actual)=self.current(pool)?;
            if actual!=next{return Err(Error::Authentication);}
            if self.admission(pool,inventory,c)?!=plan.inventory{return Err(Error::Authentication);}
            Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }
}


#[cfg(test)]
mod tests{
    use super::*;
    fn scope()->Scope{
        Scope{context:Context{config:Config{source:[0;32],pool:[2;32],request:GenesisRequest{
            device:[3;16],binding:[4;32],key_epoch:1,layout:crate::block::Layout::Pairs,
            physical_blocks:64},guarantee:64,floor:0},profile:[5;32],
            owner:[6;32],device:[7;32],start:16,blocks:512,baseline:[8;32],
            location_binding:[9;32],reserved:(0..=9).map(|i|[i;32]).collect()},inventory:[10;32]}
    }
    fn id(n:u8)->Identity{Identity{transaction:[n;32],anchor:[11;32],release:[12;32]}}
    #[test]
    fn logical_authorities_keep_independent_monotonic_histories(){
        let c=scope();
        let mut s=State::empty();
        // Many transactions, more than one physical checkpoint page.
        // Deliberately enroll in reverse order to test canonical ordering.
        for n in (20..84).rev(){
            s=c.successor(&s,&Change::Enroll(id(n))).unwrap();
        }
        let mut bindings=BTreeSet::new();
        for e in &s.entries{
            for d in DOMAINS{
                let observed=c.observe(e,d).unwrap();
                assert!(bindings.insert(observed.pin.binding));
                assert_eq!(observed.pin.revision,0);
                assert!(observed.checkpoint.is_none());
            }
        }
        assert_eq!(bindings.len(),64*5);
        let before=s.clone();
        let expected=c.observe(c.entry(&s,id(20)).unwrap(),Domain::OtaRetention).unwrap().pin;
        let change=Change::Advance{identity:id(20),domain:Domain::OtaRetention,expected,
            next:Checkpoint{revision:1,payload:alloc::vec![0xa1;17]}};
        s=c.successor(&s,&change).unwrap();
        c.selected_effect(&s,&change).unwrap();
        assert!(c.successor(&s,&change).is_err());
        assert!(c.successor(&s,&Change::Enroll(id(20))).is_err());
        for e in &s.entries{
            for d in DOMAINS{
                let old=c.observe(c.entry(&before,e.id).unwrap(),d).unwrap();
                let new=c.observe(e,d).unwrap();
                if e.id==id(20) && d==Domain::OtaRetention{
                    assert_eq!(new.pin.revision,1);assert_ne!(new.pin.digest,old.pin.digest);
                }else{assert_eq!(new,old);}
            }
        }
        let next=c.observe(c.entry(&s,id(20)).unwrap(),Domain::OtaRetention).unwrap().pin;
        let wrong=Change::Advance{identity:id(21),domain:Domain::OtaRetention,expected:next,
            next:Checkpoint{revision:2,payload:alloc::vec![1]}};
        assert!(c.successor(&s,&wrong).is_err());
        let wrong=Change::Advance{identity:id(20),domain:Domain::OtaRestore,expected:next,
            next:Checkpoint{revision:2,payload:alloc::vec![1]}};
        assert!(c.successor(&s,&wrong).is_err());
        let mut changed=id(20);changed.release=[99;32];
        assert!(c.entry(&s,changed).is_err());
        let second=Change::Advance{identity:id(20),domain:Domain::OtaRetention,expected:next,
            next:Checkpoint{revision:2,payload:alloc::vec![2]}};
        s=c.successor(&s,&second).unwrap();
        assert!(c.selected_effect(&s,&change).is_err());
        c.selected_effect(&s,&second).unwrap();
        let bytes=c.encode(&s).unwrap();
        assert!(bytes.len()>BLOCK_SIZE);
        assert_eq!(c.decode(&bytes).unwrap(),s);
        assert!(c.decode(&bytes[..bytes.len()-1]).is_err());
        let mut wrong=bytes.clone();wrong[72]^=1;
        assert!(c.decode(&wrong).is_err());
        let mut wrong=bytes.clone();wrong[104]^=1;
        assert!(c.decode(&wrong).is_err());
        let mut wrong=bytes.clone();wrong.push(0);
        assert!(c.decode(&wrong).is_err());
        let mut wrong=bytes.clone();wrong[HEADER+96]=2;
        assert!(c.decode(&wrong).is_err());
        let mut wrong=bytes.clone();
        // The first cell is selected. Its canonical checkpoint carries
        // the logical domain, so a domain swap is not a valid encoding.
        wrong[HEADER+97+8]=Domain::OtaRestore as u8;
        assert!(c.decode(&wrong).is_err());
    }
}
