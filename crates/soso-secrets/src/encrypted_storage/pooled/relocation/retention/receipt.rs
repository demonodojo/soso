//! Independent, one-attempt restore intent, committed before root CAS.
//! Recovery compares exact pins, not generation alone. No retry,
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
    fn checkpoint(self,config:Config,authorization:[u8;32])->Result<Checkpoint,Error>{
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
    fn decode(config:Config,c:&Checkpoint,authorization:[u8;32])->Result<Self,Error>{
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
            let next=self.restore(reloc,pool,&mut recording,key,expected,
                record.restore_commitment(config,expected)?)?;
            let receipt=RestoreReceipt::decode(config,&journal.current()?,authorized)?;
            if receipt!=(RestoreReceipt{retained,kernel,predecessor:expected,successor:next}){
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
