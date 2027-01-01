//! Independent, one-attempt restore intent, committed before root CAS.
//! Recovery compares exact pins, not generation alone. Only an already
//! authenticated staged successor may be selected after a cut. No
//! reclamation, kernel selection or production authorization.
use super::*;

const MAGIC:&[u8;8]=b"SOSOOR02";
const SIZE:usize=8+32*4+40*2;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RestoreReceipt{
    pub retained:[u8;32],
    pub kernel:[u8;32],
    pub predecessor:RootPin,
    pub successor:RootPin,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum RestoreOutcome{NotPublished(RestoreReceipt),Published(RestoreReceipt)}

impl RestoreReceipt{
    pub(in crate::encrypted_storage::pooled::relocation) fn checkpoint(self,config:Config,authorization:[u8;32])->Result<Checkpoint,Error>{
        config.check_root(self.predecessor)?;
        config.check_root(self.successor)?;
        if self.predecessor.generation.checked_add(1)!=Some(self.successor.generation) ||
            self.retained==[0;32] || self.kernel==[0;32] || authorization==[0;32]{
            return Err(Error::Authentication);
        }
        let mut p=Vec::new();
        p.try_reserve_exact(SIZE).map_err(|_|Error::InvalidContext)?;
        p.extend_from_slice(MAGIC);
        for b in [config.binding()?,self.retained,self.kernel,authorization]{p.extend_from_slice(&b);}
        for pin in [self.predecessor,self.successor]{
            p.extend_from_slice(&pin.generation.to_le_bytes());p.extend_from_slice(&pin.digest);
        }
        Ok(Checkpoint{revision:1,payload:p})
    }
    pub(in crate::encrypted_storage::pooled::relocation) fn decode(config:Config,c:&Checkpoint,authorization:[u8;32])->Result<Self,Error>{
        let p=&c.payload;
        if p.len()!=SIZE || &p[..8]!=MAGIC{return Err(Error::Authentication);}
        let r=config.request;
        let pin=|at:usize|RootPin{device:r.device,binding:r.binding,key_epoch:r.key_epoch,
            generation:u64::from_le_bytes(p[at..at+8].try_into().unwrap()),
            digest:p[at+8..at+40].try_into().unwrap()};
        let value=Self{retained:p[40..72].try_into().unwrap(),kernel:p[72..104].try_into().unwrap(),
            predecessor:pin(136),successor:pin(176)};
        if value.checkpoint(config,authorization)?!=*c{return Err(Error::Authentication);}
        Ok(value)
    }
}
impl RetainedRoot{
    /// Exact coordinator authorization, including the separately verified
    /// retained kernel/ESP manifest digest and the provisioned receipt
    /// index. This is a commitment, not a signature or firmware check.
    pub fn recorded_restore_commitment(self,config:Config,live:RootPin,kernel:[u8;32],
        receipt_binding:[u8;32])->Result<[u8;32],Error>{
        if kernel==[0;32] || receipt_binding==[0;32]{return Err(Error::InvalidContext);}
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso ota recorded restore v1\0");
        h.update(self.restore_commitment(config,live)?);
        h.update(kernel);h.update(receipt_binding);
        Ok(h.finalize().into())
    }
}

// Storage's publication protocol has already flushed and verified the
// candidate graph when it invokes compare_exchange. Bind the exact
// successor before permitting the root authority to advance.
struct RecordingRoot<'r,'j,'n,A,N,S>{
    root:&'r mut A,journal:&'j mut nv_checkpoint::Journal<'n,N,S>,
    config:Config,expected:RootPin,retained:[u8;32],kernel:[u8;32],
    authorization:[u8;32],initial:[u8;32],attempted:bool,
}
impl<A:RootAuthority,N:NvDigest,S:Slots> RootAuthority for RecordingRoot<'_,'_,'_,A,N,S>{
    fn current(&mut self)->Result<RootPin,Error>{self.root.current()}
    fn physical_floor(&mut self,root:RootCommitment,blocks:u64)->Result<u64,Error>{
        self.root.physical_floor(root,blocks)
    }
    fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
        if self.attempted || old!=self.expected || self.root.current()?!=old{
            return Err(Error::Authentication);
        }
        self.attempted=true;
        let value=RestoreReceipt{retained:self.retained,kernel:self.kernel,predecessor:old,successor:next};
        self.journal.initialize(self.initial,&value.checkpoint(self.config,self.authorization)?)?;
        self.root.compare_exchange(old,next)
    }
}
/// Authenticate the exact staged successor of a receipt next to the live
/// predecessor graph, and optionally select it. `recheck` runs last,
/// right before the root CAS. Never generates another candidate.
pub(in crate::encrypted_storage::pooled::relocation) fn staged_successor<P:EncryptedPool,
    A:RootAuthority,M:NvDigest,T:Slots>(config:Config,reloc:&mut Relocation<'_,M,T>,pool:&mut P,
    authority:&mut A,key:&DataKey,receipt:RestoreReceipt,select:bool,
    mut recheck:impl FnMut()->Result<(),Error>)->Result<(),Error>{
    let slots=validate_floor(config.request,config.floor)?.slots();
    {
        let (mut device,mut root)=reloc.attach_pooled(pool,authority)?;
        if root.current()?!=receipt.predecessor{return Err(Error::Authentication);}
        let (previous,old_graph)={
            let mut storage=Storage::attach_current(&mut device,&mut root)?;
            let graph=storage.verify_current(key,slots)?;
            storage.enforce_floor(&mut root,&graph,None)?;
            (storage.active,graph)
        };
        {
            // This is a private read-only attachment by the
            // exact NV receipt, NOT an ordinary mount selector.
            let mut staged=Storage::attach(&mut device,receipt.successor)?;
            previous.successor(staged.active)?;
            let graph=staged.verify_current(key,slots)?;
            staged.enforce_floor(&mut root,&graph,None)?;
            if old_graph.references().iter().any(|(slot,child)|
                graph.references().get(slot).is_some_and(|new|new!=child)){
                return Err(Error::Authentication);
            }
        }
        recheck()?;
        if root.current()?!=receipt.predecessor{return Err(Error::Authentication);}
        if select{root.compare_exchange(receipt.predecessor,receipt.successor)?;}
    }
    Ok(())
}

// Records the successor offered at the publication point and refuses it.
// By then the whole graph is durable and verified, but not selected.
#[cfg(feature="a2-confirmation")]
struct CapturingRoot<'r,A>{root:&'r mut A,expected:RootPin,offered:Option<RootPin>}
#[cfg(feature="a2-confirmation")]
impl<A:RootAuthority> RootAuthority for CapturingRoot<'_,A>{
    fn current(&mut self)->Result<RootPin,Error>{self.root.current()}
    fn physical_floor(&mut self,root:RootCommitment,blocks:u64)->Result<u64,Error>{
        self.root.physical_floor(root,blocks)
    }
    fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
        if self.offered.is_none() && old==self.expected && self.root.current()?==old{
            self.offered=Some(next);
        }
        Err(Error::Authentication)
    }
}

/// Stage a restore whose receipt cannot be written from inside the root
/// CAS: a logical receipt needs the pool, which is lent to the catalog
/// writer at that point. The caller has authenticated the retained copy
/// and an unused receipt. Select the returned receipt first, and only
/// then the root. An unselected graph may be staged again.
#[cfg(feature="a2-confirmation")]
pub(in crate::encrypted_storage::pooled::relocation) fn stage_recorded_restore<P:EncryptedPool,
    A:RootAuthority,M:NvDigest,T:Slots>(config:Config,record:RetainedRoot,reloc:&mut Relocation<'_,M,T>,
    pool:&mut P,authority:&mut A,key:&DataKey,expected:RootPin,kernel:[u8;32])
    ->Result<RestoreReceipt,Error>{
    config.check_root(expected)?;
    if authority.current()?!=expected || expected.generation<=record.anchor.root.generation{
        return Err(Error::Authentication);
    }
    let (location,selection)=reloc.selected()?;
    let live=selection.allocation.ok_or(Error::Authentication)?;
    config.check_allocation(live)?;
    if live==record.allocation || digest(&location.payload)!=record.anchor.location ||
        pool.encrypted_allocation(live.owner).map_err(|_|Error::Authentication)?!=live{
        return Err(Error::Authentication);
    }
    let mut capture=CapturingRoot{root:&mut *authority,expected,offered:None};
    let outcome=write_restored_catalog(config,pool,&mut capture,key,record,live,expected);
    // The refused CAS always surfaces as an error. Any earlier failure
    // leaves nothing captured.
    let successor=match (outcome,capture.offered){
        (Err(_),Some(next))=>next,
        (Err(e),None)=>return Err(e),
        (Ok(_),_)=>return Err(Error::Authentication),
    };
    let receipt=RestoreReceipt{retained:digest(&record.checkpoint(config,record.anchor.transaction)?.payload),
        kernel,predecessor:expected,successor};
    staged_successor(config,reloc,pool,authority,key,receipt,false,||Ok(()))?;
    if reloc.selected()?.0!=location || authority.current()?!=expected{return Err(Error::Authentication);}
    Ok(receipt)
}

impl<N:NvDigest,S:Slots> Retention<'_,N,S>{
    fn check_receipt<M:NvDigest,T:Slots,R:NvDigest,U:Slots>(&self,
        reloc:&Relocation<'_,M,T>,journal:&nv_checkpoint::Journal<'_,R,U>)->Result<(),Error>{
        self.check_relocation(reloc)?;
        let b=journal.binding();
        if journal.domain()!=Domain::OtaRestore || b==self.journal.binding() ||
            b==reloc.journal.binding() || b==self.config.pool ||
            b==self.config.binding()? || b==self.config.request.binding{
            return Err(Error::Authentication);
        }
        Ok(())
    }
    /// One explicitly authorized attempt, offline. The receipt must be
    /// independently provisioned and unused. If any result is ambiguous,
    /// reopen all affected authorities and use recover_recorded; never
    /// infer success from a generation increment or repeat the CAS.
    pub fn restore_recorded<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        journal:&mut nv_checkpoint::Journal<'_,R,U>,initial:[u8;32],expected:RootPin,
        kernel:[u8;32],authorized:[u8;32])->Result<RestoreReceipt,Error>{
        let result=(||{
            self.check_receipt(reloc,journal)?;
            let record=self.recover(reloc,pool,authority,key)?;
            let config=self.config;
            if record.recorded_restore_commitment(config,expected,kernel,journal.binding())?!=authorized ||
                authority.current()?!=expected{return Err(Error::Authentication);}
            journal.check_unused(initial)?;
            let retained=digest(&record.checkpoint(config,self.transaction)?.payload);
            let mut recording=RecordingRoot{root:&mut *authority,journal:&mut *journal,config,expected,
                retained,kernel,authorization:authorized,initial,attempted:false};
            let next=self.restore_catalog_inner(reloc,pool,&mut recording,key,expected,
                record.restore_commitment(config,expected)?)?;
            let receipt=RestoreReceipt::decode(config,&journal.current()?,authorized)?;
            if receipt!=(RestoreReceipt{retained,kernel,predecessor:expected,successor:next}){
                return Err(Error::Authentication);
            }
            Ok(receipt)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
    /// Resume the SINGLE authorized attempt if its receipt already
    /// selected the successor but the root CAS was not acknowledged.
    /// The receipt was published only after the root/graph durability
    /// barriers and validation. Authenticate that exact staged graph
    /// under the exclusive pool lease; never generate another candidate.
    pub fn resume_recorded<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        journal:&mut nv_checkpoint::Journal<'_,R,U>,expected:RootPin,kernel:[u8;32],
        authorized:[u8;32])->Result<RestoreReceipt,Error>{
        let result=(||{
            let outcome=self.recover_recorded(reloc,pool,authority,key,journal,expected,kernel,authorized)?;
            let receipt=match outcome{
                RestoreOutcome::Published(r)=>return Ok(r),
                RestoreOutcome::NotPublished(r)=>r,
            };
            let checkpoint=journal.current()?;
            staged_successor(self.config,reloc,pool,authority,key,receipt,true,
                ||if journal.current()?==checkpoint{Ok(())}else{Err(Error::Authentication)})?;
            if self.recover_recorded(reloc,pool,authority,key,journal,expected,kernel,authorized)?
                !=RestoreOutcome::Published(receipt) || journal.current()?!=checkpoint{
                return Err(Error::Authentication);
            }
            Ok(receipt)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Exact receipt and live graph recovery, without writes. A missing
    /// receipt is not a negative result: the caller must separately
    /// establish unused NV if staging failed before receipt publication.
    /// A later unrelated root is rejected rather than called success.
    pub fn recover_recorded<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        journal:&mut nv_checkpoint::Journal<'_,R,U>,expected:RootPin,kernel:[u8;32],
        authorized:[u8;32])->Result<RestoreOutcome,Error>{
        let result=(||{
            self.check_receipt(reloc,journal)?;
            let record=self.recover(reloc,pool,authority,key)?;
            let config=self.config;
            if record.recorded_restore_commitment(config,expected,kernel,journal.binding())?!=authorized{
                return Err(Error::Authentication);
            }
            let checkpoint=journal.current()?;
            let receipt=RestoreReceipt::decode(config,&checkpoint,authorized)?;
            if receipt.retained!=digest(&record.checkpoint(config,self.transaction)?.payload) ||
                receipt.kernel!=kernel || receipt.predecessor!=expected{return Err(Error::Authentication);}
            let current=authority.current()?;
            let outcome=if current==receipt.successor{RestoreOutcome::Published(receipt)}
                else if current==receipt.predecessor{RestoreOutcome::NotPublished(receipt)}
                else{return Err(Error::Authentication);};
            {
                let (mut device,mut root)=reloc.attach_pooled(pool,authority)?;
                let mut storage=Storage::attach_current(&mut device,&mut root)?;
                storage.verify_current(key,validate_floor(config.request,config.floor)?.slots())?;
            }
            if journal.current()?!=checkpoint || authority.current()?!=current{return Err(Error::Authentication);}
            Ok(outcome)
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
            input[32..].copy_from_slice(&commitment);
            self.value=digest(&input);
            if self.cut==2{return Err(sosofs::FsError::Io);}
            Ok(self.value)
        }
    }
    impl NvDigest for Nv{
        fn domain(&self)->Domain{Domain::OtaRestore}
        fn binding(&self)->[u8;32]{[21;32]}
    }
    struct Root{pin:RootPin,cas:u64}
    impl RootAuthority for Root{
        fn current(&mut self)->Result<RootPin,Error>{Ok(self.pin)}
        fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
            if old!=self.pin{return Err(Error::Authentication);}
            self.cas+=1;self.pin=next;Ok(())
        }
    }
    #[test]
    fn receipt_nv_cut_never_permits_unrecorded_root_cas(){
        let config=Config{source:[1;32],pool:[2;32],request:GenesisRequest{
            device:[3;16],binding:[4;32],key_epoch:1,layout:Layout::Pairs,physical_blocks:64},
            guarantee:64,floor:0};
        let old=RootPin{device:[3;16],binding:[4;32],key_epoch:1,generation:7,digest:[5;32]};
        let next=RootPin{generation:8,digest:[6;32],..old};
        let initial=[7;32];let authorization=[8;32];
        for cut in [0,1,2]{
            let mut nv=Nv{value:initial,cut};
            let mut disk=MemBlockDevice::new(2);
            let mut root=Root{pin:old,cas:0};
            {
                let mut slots=nv_checkpoint::BlockSlots::new(&mut disk).unwrap();
                let mut journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::OtaRestore,[21;32]).unwrap();
                let mut recording=RecordingRoot{root:&mut root,journal:&mut journal,
                    config,expected:old,retained:[9;32],kernel:[10;32],authorization,initial,attempted:false};
                assert_eq!(recording.compare_exchange(old,next).is_ok(),cut==0);
                assert!(recording.compare_exchange(old,next).is_err());
            }
            assert_eq!(root.cas,u64::from(cut==0));
            assert_eq!(root.pin,if cut==0{next}else{old});
            nv.cut=0;
            let mut slots=nv_checkpoint::BlockSlots::new(&mut disk).unwrap();
            let mut journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::OtaRestore,[21;32]).unwrap();
            let c=journal.current_or_unused(initial).unwrap();
            if cut==1{assert!(c.is_none());}else{
                let c=c.unwrap();
                let receipt=RestoreReceipt::decode(config,&c,authorization).unwrap();
                assert_eq!(receipt.predecessor,old);assert_eq!(receipt.successor,next);
                assert_eq!(receipt.kernel,[10;32]);
                assert!(RestoreReceipt::decode(config,&c,[11;32]).is_err());
            }
        }
    }
}
