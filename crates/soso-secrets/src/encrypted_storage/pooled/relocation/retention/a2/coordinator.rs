//! Independent, monotonic A2 recovery journal. Its two slots and NV
//! definition are outside the restored rootfs and distinct from the
//! retention, location and restore receipt authorities. Records are
//! evidence of an offline coordinator step, never a firmware boot permit.
use super::*;

const MAGIC:&[u8;8]=b"SOSOAC01";
const SIZE:usize=256;

#[derive(Clone,Copy,Debug,PartialEq,Eq,PartialOrd,Ord)]
#[repr(u64)]
pub enum Stage{Intent=1,RootPublished=2,KernelMeasured=3,PairVerified=4}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Intent{
    transaction:[u8;32],kernel:[u8;32],receipt:[u8;32],authorization:[u8;32],
    predecessor:RootPin,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Progress{intent:Intent,stage:Stage,successor:Option<RootPin>,revision:u64}

impl Progress{
    fn initial(intent:Intent)->Self{Self{intent,stage:Stage::Intent,successor:None,revision:1}}
    fn checkpoint(self,config:Config)->Result<Checkpoint,Error>{
        let i=self.intent;
        config.check_root(i.predecessor)?;
        if [i.transaction,i.kernel,i.receipt,i.authorization].contains(&[0;32]) ||
            self.revision==0 || self.revision>self.stage as u64 ||
            (self.stage==Stage::Intent)!=(self.revision==1) ||
            (self.stage==Stage::Intent)!=self.successor.is_none(){
            return Err(Error::Authentication);
        }
        let mut p=Vec::new();p.try_reserve_exact(SIZE).map_err(|_|Error::InvalidContext)?;
        p.extend_from_slice(MAGIC);
        for b in [config.binding()?,i.transaction,i.kernel,i.receipt,i.authorization]{
            p.extend_from_slice(&b);
        }
        p.extend_from_slice(&(self.stage as u64).to_le_bytes());
        p.extend_from_slice(&i.predecessor.generation.to_le_bytes());p.extend_from_slice(&i.predecessor.digest);
        if let Some(next)=self.successor{
            config.check_root(next)?;
            if i.predecessor.generation.checked_add(1)!=Some(next.generation){return Err(Error::Authentication);}
            p.extend_from_slice(&next.generation.to_le_bytes());p.extend_from_slice(&next.digest);
        }else{p.extend_from_slice(&[0;40]);}
        Ok(Checkpoint{revision:self.revision,payload:p})
    }
    fn decode(config:Config,c:&Checkpoint)->Result<Self,Error>{
        let p=&c.payload;
        if p.len()!=SIZE || &p[..8]!=MAGIC{return Err(Error::Authentication);}
        let r=config.request;
        let field=|at:usize|u64::from_le_bytes(p[at..at+8].try_into().unwrap());
        let pin=|at:usize|RootPin{device:r.device,binding:r.binding,key_epoch:r.key_epoch,
            generation:field(at),digest:p[at+8..at+40].try_into().unwrap()};
        let stage=match field(168){
            1=>Stage::Intent,2=>Stage::RootPublished,3=>Stage::KernelMeasured,4=>Stage::PairVerified,
            _=>return Err(Error::Authentication)
        };
        let value=Self{intent:Intent{transaction:p[40..72].try_into().unwrap(),
            kernel:p[72..104].try_into().unwrap(),receipt:p[104..136].try_into().unwrap(),
            authorization:p[136..168].try_into().unwrap(),predecessor:pin(176)},
            stage,successor:if stage==Stage::Intent{None}else{Some(pin(216))},revision:c.revision};
        if value.checkpoint(config)?!=*c{return Err(Error::Authentication);}
        Ok(value)
    }

    // Only the coordinator calls this after re-authenticating durable
    // storage and measuring the kernel. A complete recovery may jump a
    // stage if it finds stronger evidence after a power cut; never regress.
    fn observe(self,observed:Recovery)->Result<Self,Error>{
        let (stage,root)=match observed{
            Recovery::RootNotPublished=>{
                return if self.stage==Stage::Intent{Ok(self)}else{Err(Error::Authentication)};
            },
            Recovery::RestoreKernel{root}=>(Stage::RootPublished,root),
            Recovery::FinishJournal{root}=>(Stage::KernelMeasured,root),
            Recovery::OldPairVerified{root}=>(Stage::PairVerified,root),
        };
        if stage<self.stage || self.successor.is_some_and(|p|p!=root) ||
            self.intent.predecessor.generation.checked_add(1)!=Some(root.generation){
            return Err(Error::Authentication);
        }
        if stage==self.stage{return Ok(self);}
        Ok(Self{stage,successor:Some(root),revision:self.revision.checked_add(1)
            .ok_or(Error::InvalidContext)?,..self})
    }
}

// The external boot/recovery administrator supplies a commitment to
// its durable terminal decision and exclusion of every consumer. This
// is not derived from PairVerified, and is not an EFI or boot permit.
// Bind that evidence to the exact selected coordinator, grant authority
// and retention/location authorities, so it cannot be transplanted.
fn retirement_decision(config:Config,progress:Progress,coordinator:[u8;32],
    retention:[u8;32],location:[u8;32],grant:[u8;32],exclusion:[u8;32])
    ->Result<[u8;32],Error>{
    let identities=[coordinator,retention,location,grant,progress.intent.receipt];
    let reserved=[config.binding()?,config.pool,config.request.binding,config.source,[0;32]];
    if progress.stage!=Stage::PairVerified || exclusion==[0;32] ||
        identities.iter().enumerate().any(|(i,id)|
            reserved.contains(id) || identities[..i].contains(id)){
        return Err(Error::Authentication);
    }
    let checkpoint=progress.checkpoint(config)?;
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso A2 coordinated retention retirement v1\0");
    h.update(checkpoint.revision.to_le_bytes());
    h.update(digest(&checkpoint.payload));
    for id in identities{h.update(id);}
    h.update(exclusion);
    Ok(h.finalize().into())
}

impl<N:NvDigest,S:Slots> Retention<'_,N,S>{
    fn coordinator_intent<M:NvDigest,T:Slots,R:NvDigest,U:Slots,C:NvDigest,V:Slots>(
        &self,reloc:&Relocation<'_,M,T>,receipt:&nv_checkpoint::Journal<'_,R,U>,
        coordinator:&nv_checkpoint::Journal<'_,C,V>,expected:RootPin,binding:&Binding,authorized:[u8;32])
        ->Result<Intent,Error>{
        self.check_relocation(reloc)?;
        self.config.check_root(expected)?;
        let c=coordinator.binding();let r=receipt.binding();
        let other=[self.config.binding()?,self.config.pool,self.config.request.binding,
            self.journal.binding(),reloc.journal.binding(),self.config.source,[0;32]];
        if coordinator.domain()!=Domain::OtaCoordinator || receipt.domain()!=Domain::OtaRestore ||
            c==r || other.contains(&c) || other.contains(&r) ||
            binding.id.0!=self.transaction || authorized==[0;32]{
            return Err(Error::Authentication);
        }
        Ok(Intent{transaction:self.transaction,kernel:binding.commitment,receipt:r,
            authorization:authorized,predecessor:expected})
    }

    /// Persist the exact independently authorized rollback intention
    /// before touching the destination catalog. All leases are exclusive;
    /// the caller provisions two distinct NV definitions and external
    /// slot ranges. Failure is ambiguous: reopen, never initialize again
    /// just because a slot is absent.
    pub fn begin_a2_coordinated<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots,C:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        receipt:&mut nv_checkpoint::Journal<'_,R,U>,receipt_initial:[u8;32],
        coordinator:&mut nv_checkpoint::Journal<'_,C,V>,initial:[u8;32],
        expected:RootPin,binding:&Binding,authorized:[u8;32])->Result<(),Error>{
        let result=(||{
            let intent=self.coordinator_intent(reloc,receipt,coordinator,expected,binding,authorized)?;
            if binding.state!=TxnState::Revirtiendo || authority.current()?!=expected{
                return Err(Error::Authentication);
            }
            let retained=self.recover(reloc,pool,authority,key)?;
            if binding.authorize(retained,self.config,expected,receipt.binding())?!=authorized{
                return Err(Error::Authentication);
            }
            receipt.check_unused(receipt_initial)?;
            let checkpoint=Progress::initial(intent).checkpoint(self.config)?;
            coordinator.initialize(initial,&checkpoint)?;
            if coordinator.current()?!=checkpoint || authority.current()?!=expected{return Err(Error::Authentication);}
            Ok(())
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Restore only after the external journal selects the exact intent.
    /// Root CAS still requires the separate one-attempt receipt. A cut
    /// after root publication but before coordinator CAS leaves Intent;
    /// recover_a2_coordinated re-observes the exact receipt and live graph.
    pub fn restore_a2_coordinated<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots,C:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        receipt:&mut nv_checkpoint::Journal<'_,R,U>,receipt_initial:[u8;32],
        coordinator:&mut nv_checkpoint::Journal<'_,C,V>,
        expected:RootPin,binding:&Binding,authorized:[u8;32])->Result<RestoreReceipt,Error>{
        let result=(||{
            let intent=self.coordinator_intent(reloc,receipt,coordinator,expected,binding,authorized)?;
            let before=coordinator.current()?;
            let progress=Progress::decode(self.config,&before)?;
            if progress!=Progress::initial(intent){return Err(Error::Authentication);}
            let restored=self.restore_a2(reloc,pool,authority,key,receipt,receipt_initial,expected,binding,authorized)?;
            let next=progress.observe(Recovery::RestoreKernel{root:restored.successor})?.checkpoint(self.config)?;
            coordinator.compare_exchange(&before,&next)?;
            if coordinator.current()?!=next || authority.current()?!=restored.successor{return Err(Error::Authentication);}
            Ok(restored)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Reauthenticate retained and live graphs and the actual A2 kernel
    /// evidence before advancing the external journal. PairVerified is
    /// NOT permission to boot, reclaim retention or publish terminal EFI.
    /// Missing receipt is an error, not proof of an unattempted restore;
    /// use independently pinned unused NV and a durable Intent to start.
    pub fn recover_a2_coordinated<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots,C:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        receipt:&mut nv_checkpoint::Journal<'_,R,U>,coordinator:&mut nv_checkpoint::Journal<'_,C,V>,
        expected:RootPin,binding:&Binding,authorized:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<(Stage,Recovery),Error>{
        let result=(||{
            let intent=self.coordinator_intent(reloc,receipt,coordinator,expected,binding,authorized)?;
            let before=coordinator.current()?;
            let progress=Progress::decode(self.config,&before)?;
            if progress.intent!=intent{return Err(Error::Authentication);}
            let observed=self.recover_a2(reloc,pool,authority,key,receipt,expected,binding,authorized,read_installed)?;
            let next=progress.observe(observed)?;
            let checkpoint=next.checkpoint(self.config)?;
            if next!=progress{coordinator.compare_exchange(&before,&checkpoint)?;}
            if coordinator.current()?!=checkpoint || authority.current()?!=next.successor.unwrap_or(expected){
                return Err(Error::Authentication);
            }
            Ok((next.stage,observed))
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
    // Fresh terminal evidence is required before retirement; this is a
    // read-only check, not an implicit advancement of the coordinator.
    // The independent grant must have been provisioned under an
    // exclusive offline maintenance lease covering all boot consumers.
    fn terminal_retirement<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,C:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        receipt:&mut nv_checkpoint::Journal<'_,R,U>,coordinator:&mut nv_checkpoint::Journal<'_,C,V>,
        expected:RootPin,binding:&Binding,authorized:[u8;32],grant_binding:[u8;32],
        exclusion:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(Checkpoint,RootPin,[u8;32],RetainedRoot),Error>{
        let intent=self.coordinator_intent(reloc,receipt,coordinator,expected,binding,authorized)?;
        let before=coordinator.current()?;
        let progress=Progress::decode(self.config,&before)?;
        if progress.intent!=intent || binding.state!=TxnState::Revertido ||
            binding.phase!=Phase::Restored{return Err(Error::Authentication);}
        let decision=retirement_decision(self.config,progress,coordinator.binding(),
            self.journal.binding(),reloc.journal.binding(),grant_binding,exclusion)?;
        let live=progress.successor.ok_or(Error::Authentication)?;
        let old_receipt=receipt.current()?;
        if self.recover_a2(reloc,pool,authority,key,receipt,expected,binding,authorized,read_installed)?
            !=(Recovery::OldPairVerified{root:live}){
            return Err(Error::Authentication);
        }
        let retained=self.selected()?.1;
        if coordinator.current()?!=before || receipt.current()?!=old_receipt ||
            authority.current()?!=live{return Err(Error::Authentication);}
        Ok((before,live,decision,retained))
    }

    /// Build the exact grant for a separately authorized OtaRetire NV
    /// definition. No initialization, retirement or map write occurs.
    /// exclusion must commit the durable boot/inventory terminal policy
    /// and the administrator's exclusion of all historical consumers.
    /// The caller must not authorize it solely from the observed pair.
    pub fn preview_a2_retirement_grant<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,C:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        receipt:&mut nv_checkpoint::Journal<'_,R,U>,coordinator:&mut nv_checkpoint::Journal<'_,C,V>,
        expected:RootPin,binding:&Binding,authorized:[u8;32],grant_binding:[u8;32],
        exclusion:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<Checkpoint,Error>{
        let result=(||{
            let (_,live,decision,retained)=self.terminal_retirement(reloc,pool,authority,key,
                receipt,coordinator,expected,binding,authorized,grant_binding,exclusion,read_installed)?;
            retirement::prepare_grant(self.config,retained,self.journal.binding(),live,decision)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Select a tombstone only with a fresh terminal A2 observation and
    /// the exact independently selected grant. No physical release here.
    /// Keep exclusive offline leases until the later reclaim receipt.
    /// On a cut after tombstone CAS reopen and authenticate the tombstone
    /// using the same grant; do not re-open the historical catalog.
    pub fn retire_a2_coordinated<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,C:NvDigest,V:Slots,G:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        receipt:&mut nv_checkpoint::Journal<'_,R,U>,coordinator:&mut nv_checkpoint::Journal<'_,C,V>,
        grant:&mut nv_checkpoint::Journal<'_,G,W>,expected:RootPin,binding:&Binding,
        authorized:[u8;32],exclusion:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<retirement::RetiredRoot,Error>{
        let result=(||{
            if grant.domain()!=Domain::OtaRetire{return Err(Error::Authentication);}
            let (before,live,decision,retained)=self.terminal_retirement(reloc,pool,authority,key,
                receipt,coordinator,expected,binding,authorized,grant.binding(),exclusion,read_installed)?;
            let approved=retirement::prepare_grant(self.config,retained,self.journal.binding(),live,decision)?;
            let receipt_before=receipt.current()?;
            if grant.current()?!=approved || coordinator.current()?!=before{
                return Err(Error::Authentication);
            }
            let retired=self.retire(reloc,pool,authority,key,grant,live,decision)?;
            if retired.retained!=retained || coordinator.current()?!=before ||
                receipt.current()?!=receipt_before || authority.current()?!=live ||
                grant.current()?!=approved{return Err(Error::Authentication);}
            Ok(retired)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    // Authenticate the terminal pair after the retention tombstone.
    // The historical root allocation may already have been reclaimed;
    // validate the original restore receipt from the authenticated
    // tombstone instead of trying to reopen that historical volume.
    fn retired_a2_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,C:NvDigest,V:Slots,G:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        receipt:&mut nv_checkpoint::Journal<'_,R,U>,coordinator:&mut nv_checkpoint::Journal<'_,C,V>,
        grant:&mut nv_checkpoint::Journal<'_,G,W>,expected:RootPin,binding:&Binding,
        authorized:[u8;32],exclusion:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(Checkpoint,Checkpoint,retirement::RetiredRoot),Error>{
        let intent=self.coordinator_intent(reloc,receipt,coordinator,expected,binding,authorized)?;
        let before=coordinator.current()?;
        let progress=Progress::decode(self.config,&before)?;
        if progress.intent!=intent || binding.state!=TxnState::Revertido ||
            binding.phase!=Phase::Restored{return Err(Error::Authentication);}
        let live=progress.successor.ok_or(Error::Authentication)?;
        let decision=retirement_decision(self.config,progress,coordinator.binding(),
            self.journal.binding(),reloc.journal.binding(),grant.binding(),exclusion)?;
        let retired=self.retired(grant)?;
        if retired.live!=live || retired.decision!=decision || authority.current()?!=live ||
            binding.authorize(retired.retained,self.config,expected,receipt.binding())?!=authorized{
            return Err(Error::Authentication);
        }
        let receipt_before=receipt.current()?;
        let actual=RestoreReceipt::decode(self.config,&receipt_before,authorized)?;
        let retained_digest=digest(&retired.retained.checkpoint(self.config,self.transaction)?.payload);
        if actual!=(RestoreReceipt{retained:retained_digest,kernel:binding.commitment,
            predecessor:expected,successor:live}){return Err(Error::Authentication);}
        verify_image(&binding.kernel,read_installed)?;
        let (location,_)=reloc.selected()?;
        if digest(&location.payload)!=retired.retained.anchor.location{return Err(Error::Authentication);}
        {
            let (mut device,mut root)=reloc.attach_pooled(pool,authority)?;
            let mut storage=Storage::attach_current(&mut device,&mut root)?;
            storage.verify_current(key,validate_floor(self.config.request,self.config.floor)?.slots())?;
        }
        if coordinator.current()?!=before || receipt.current()?!=receipt_before ||
            self.retired(grant)?!=retired || authority.current()?!=live ||
            reloc.selected()?.0!=location{return Err(Error::Authentication);}
        Ok((before,receipt_before,retired))
    }

    /// Recover after a tombstone CAS or a physical reclaim CAS, without
    /// trying to open a retired historical root. Authenticate the
    /// original coordinated rollback, live root and installed kernel.
    pub fn recover_a2_retirement<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,C:NvDigest,V:Slots,G:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        receipt:&mut nv_checkpoint::Journal<'_,R,U>,coordinator:&mut nv_checkpoint::Journal<'_,C,V>,
        grant:&mut nv_checkpoint::Journal<'_,G,W>,expected:RootPin,binding:&Binding,
        authorized:[u8;32],exclusion:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<retirement::RetiredRoot,Error>{
        let result=self.retired_a2_evidence(reloc,pool,authority,key,receipt,coordinator,
            grant,expected,binding,authorized,exclusion,read_installed).map(|(_,_,r)|r);
        if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Offline recovery of the exact selected rev2 reclaim publication.
    /// Require coordinated terminal evidence before any physical release
    /// and recheck all coordinator/receipt evidence after completion.
    /// Caller holds exclusive physical leases and durable exclusion of
    /// boot consumers and unrelated publications until receipt rev3.
    /// This does not initialize the grant or either reclaim intent.
    pub fn finish_a2_reclaim<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,C:NvDigest,V:Slots,G:NvDigest,W:Slots,Q:NvDigest,X:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        receipt:&mut nv_checkpoint::Journal<'_,R,U>,coordinator:&mut nv_checkpoint::Journal<'_,C,V>,
        grant:&mut nv_checkpoint::Journal<'_,G,W>,reclaim:&mut nv_checkpoint::Journal<'_,Q,X>,
        expected:RootPin,binding:&Binding,authorized:[u8;32],exclusion:[u8;32],
        mut read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<retirement::ReclaimPublication,Error>{
        let result=(||{
            use soso_storage_pool::commit::authenticated::classified::PoolSelector;
            if reclaim.domain()!=Domain::OtaReclaim{return Err(Error::Authentication);}
            let external=[self.journal.binding(),reloc.journal.binding(),receipt.binding(),
                coordinator.binding(),grant.binding(),reclaim.binding()];
            let reserved=[self.config.binding()?,self.config.pool,self.config.request.binding,
                self.config.source,[0;32]];
            if external.iter().enumerate().any(|(i,id)|
                reserved.contains(id) || external[..i].contains(id)){return Err(Error::Authentication);}
            let evidence=self.retired_a2_evidence(reloc,pool,authority,key,receipt,coordinator,
                grant,expected,binding,authorized,exclusion,&mut read_installed)?;
            let before=reclaim.current()?;
            let (planned,_)=retirement::ReclaimPublication::decode(
                self.config,self.transaction,reclaim.binding(),&before)?;
            if planned.intent().candidate().retired()!=evidence.2{return Err(Error::Authentication);}
            let PoolSelector::Primary(selected)=pool.selector().map_err(|_|Error::Authentication)?
                else{return Err(Error::Authentication);};
            pool.verify_reclaim_context(selected,&external).map_err(|_|Error::Authentication)?;
            if reclaim.current()?!=before || coordinator.current()?!=evidence.0 ||
                receipt.current()?!=evidence.1{return Err(Error::Authentication);}
            let completed=self.finish_reclaim_publication(reloc,pool,authority,key,grant,reclaim)?;
            if completed!=planned{return Err(Error::Authentication);}
            pool.verify_reclaim_context(completed.successor(),&external).map_err(|_|Error::Authentication)?;
            if self.retired_a2_evidence(reloc,pool,authority,key,receipt,coordinator,
                grant,expected,binding,authorized,exclusion,&mut read_installed)?!=evidence{
                return Err(Error::Authentication);
            }
            Ok(completed)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

}


#[cfg(test)]
mod tests{
    use super::*;
    use block_dev::MemBlockDevice;
    use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;
    struct Nv{value:[u8;32],cut:u8}
    impl WireNvDigest for Nv{
        fn read_authenticated(&mut self)->Result<[u8;32],sosofs::FsError>{Ok(self.value)}
        fn extend_once(&mut self,old:[u8;32],commitment:[u8;32])->Result<[u8;32],sosofs::FsError>{
            if old!=self.value || self.cut==1{return Err(sosofs::FsError::Io);}
            let mut input=[0;64];input[..32].copy_from_slice(&old);
            input[32..].copy_from_slice(&commitment);self.value=digest(&input);
            if self.cut==2{return Err(sosofs::FsError::Io);}
            Ok(self.value)
        }
    }
    impl NvDigest for Nv{
        fn domain(&self)->Domain{Domain::OtaCoordinator}
        fn binding(&self)->[u8;32]{[21;32]}
    }
    #[test]
    fn coordinated_retirement_requires_exact_terminal_pair_and_distinct_authorities(){
        let config=Config{source:[1;32],pool:[2;32],request:GenesisRequest{
            device:[3;16],binding:[4;32],key_epoch:1,layout:Layout::Pairs,physical_blocks:64},
            guarantee:64,floor:0};
        let old=RootPin{device:[3;16],binding:[4;32],key_epoch:1,generation:7,digest:[5;32]};
        let next=RootPin{generation:8,digest:[6;32],..old};
        let intent=Progress::initial(Intent{transaction:[8;32],kernel:[9;32],receipt:[10;32],
            authorization:[12;32],predecessor:old});
        let published=intent.observe(Recovery::RestoreKernel{root:next}).unwrap();
        let measured=published.observe(Recovery::FinishJournal{root:next}).unwrap();
        let pair=measured.observe(Recovery::OldPairVerified{root:next}).unwrap();
        let commit=|p,c,r,l,g,e|retirement_decision(config,p,c,r,l,g,e);
        let c=[21;32];let r=[22;32];let l=[23;32];let g=[24;32];let e=[25;32];
        for p in [intent,published,measured]{
            assert!(commit(p,c,r,l,g,e).is_err());
        }
        let decision=commit(pair,c,r,l,g,e).unwrap();
        assert_ne!(decision,[0;32]);
        assert!(commit(pair,c,r,l,g,[0;32]).is_err());
        assert_ne!(decision,commit(pair,c,r,l,g,[26;32]).unwrap());
        for other in [c,r,l,[10;32],config.source,config.pool,config.request.binding,
            config.binding().unwrap(),[0;32]]{
            assert!(commit(pair,c,r,l,other,e).is_err());
        }
        assert_ne!(decision,commit(pair,[27;32],r,l,g,e).unwrap());
        assert_ne!(decision,commit(pair,c,[27;32],l,g,e).unwrap());
        assert_ne!(decision,commit(pair,c,r,[27;32],g,e).unwrap());
        assert_ne!(decision,commit(pair,c,r,l,[27;32],e).unwrap());
        // Even equal generation and different digest, or another valid
        // monotonic journal history, cannot reuse the same grant.
        let foreign=RootPin{digest:[11;32],..next};
        let changed=intent.observe(Recovery::OldPairVerified{root:foreign}).unwrap();
        assert_ne!(decision,commit(changed,c,r,l,g,e).unwrap());
        let jumped=intent.observe(Recovery::OldPairVerified{root:next}).unwrap();
        assert_ne!(decision,commit(jumped,c,r,l,g,e).unwrap());
        let different=Progress::initial(Intent{kernel:[28;32],..intent.intent})
            .observe(Recovery::OldPairVerified{root:next}).unwrap();
        assert_ne!(decision,commit(different,c,r,l,g,e).unwrap());
    }

    #[test]
    fn coordinator_nv_cut_preserves_intent_or_exact_published_successor(){
        let config=Config{source:[1;32],pool:[2;32],request:GenesisRequest{
            device:[3;16],binding:[4;32],key_epoch:1,layout:Layout::Pairs,physical_blocks:64},
            guarantee:64,floor:0};
        let old=RootPin{device:[3;16],binding:[4;32],key_epoch:1,generation:7,digest:[5;32]};
        let next=RootPin{generation:8,digest:[6;32],..old};
        let foreign=RootPin{digest:[11;32],..next};
        let intent=Progress::initial(Intent{transaction:[8;32],kernel:[9;32],receipt:[10;32],
            authorization:[12;32],predecessor:old});
        let published=intent.observe(Recovery::RestoreKernel{root:next}).unwrap();
        let initial=[7;32];
        assert_eq!(intent.observe(Recovery::RootNotPublished).unwrap(),intent);
        assert!(published.observe(Recovery::RootNotPublished).is_err());
        assert!(published.observe(Recovery::OldPairVerified{root:foreign}).is_err());
        let pair=published.observe(Recovery::OldPairVerified{root:next}).unwrap();
        assert_eq!(pair.stage,Stage::PairVerified);
        assert!(pair.observe(Recovery::FinishJournal{root:next}).is_err());
        for cut in [0,1,2]{
            let mut nv=Nv{value:initial,cut:0};let mut disk=MemBlockDevice::new(2);
            let first=intent.checkpoint(config).unwrap();
            let second=published.checkpoint(config).unwrap();
            {
                let mut slots=nv_checkpoint::BlockSlots::new(&mut disk).unwrap();
                let mut j=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::OtaCoordinator,[21;32]).unwrap();
                j.initialize(initial,&first).unwrap();
            }
            nv.cut=cut;
            {
                let mut slots=nv_checkpoint::BlockSlots::new(&mut disk).unwrap();
                let mut j=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::OtaCoordinator,[21;32]).unwrap();
                assert_eq!(j.compare_exchange(&first,&second).is_ok(),cut==0);
            }
            nv.cut=0;
            let mut slots=nv_checkpoint::BlockSlots::new(&mut disk).unwrap();
            let mut j=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::OtaCoordinator,[21;32]).unwrap();
            let current=j.current().unwrap();
            let recovered=Progress::decode(config,&current).unwrap();
            assert_eq!(recovered,if cut==1{intent}else{published});
            // After reopening, the exact observed complete pair can
            // monotonically advance even if the previous CAS was torn.
            let final_progress=recovered.observe(Recovery::OldPairVerified{root:next}).unwrap();
            let final_checkpoint=final_progress.checkpoint(config).unwrap();
            j.compare_exchange(&current,&final_checkpoint).unwrap();
            assert_eq!(Progress::decode(config,&j.current().unwrap()).unwrap(),final_progress);
        }
    }
}
