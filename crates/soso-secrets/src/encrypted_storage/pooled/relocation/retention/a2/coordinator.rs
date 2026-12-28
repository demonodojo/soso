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

impl<N:NvDigest,S:Slots> Retention<'_,N,S>{
    fn coordinator_intent<M:NvDigest,T:Slots,R:NvDigest,U:Slots,C:NvDigest,V:Slots>(
        &self,reloc:&Relocation<'_,M,T>,receipt:&nv_checkpoint::Journal<'_,R,U>,
        coordinator:&nv_checkpoint::Journal<'_,C,V>,expected:RootPin,binding:&Binding,authorized:[u8;32])
        ->Result<Intent,Error>{
        self.check_relocation(reloc)?;
        self.config.check_root(expected)?;
        let c=coordinator.binding();let r=receipt.binding();
        let other=[self.config.binding()?,self.config.pool,self.config.request.binding,
            self.journal.binding(),reloc.journal.binding()];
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
}
