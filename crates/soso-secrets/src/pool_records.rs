//! Shared two-authority protocol for immutable pool-backed registries.
//! PoolMap authorizes ownership; Capacity/Quota authorizes the selected
//! incarnation and exact content. A committed allocation is not itself
//! a committed registry. Reclaim only after authenticated recovery of
//! the registry AND pool, never from an unauthenticated scan or a failed CAS.
extern crate alloc;
use alloc::vec::Vec;
use crate::{digest,Error,nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use soso_storage_pool::commit::{DataIo,authenticated::{AuthenticatedSession,MapAuthority,RegistryAllocation}};
use block_dev::BLOCK_SIZE;
const MAGIC:&[u8;8]=b"SOSOPR01";
const HEADER:usize=136;

#[derive(Clone,Debug,PartialEq,Eq)]
pub(crate) struct Selected{
    pub(crate) revision:u64,
    pub(crate) allocation:RegistryAllocation,
    pub(crate) len:usize,
    pub(crate) digest:[u8;32],
    pub(crate) authorization:Vec<u8>,
}
impl Selected{
    fn checkpoint(&self)->Result<Checkpoint,Error>{
        let a=self.allocation;
        if self.revision==0 || a.pool==[0;32] || a.owner==[0;32] ||
            a.birth==0 || a.volume==0 || self.len==0 || self.digest==[0;32] ||
            u64::try_from(self.len.div_ceil(BLOCK_SIZE)).ok()!=Some(a.blocks) ||
            self.authorization.len()>nv_checkpoint::MAX_PAYLOAD-HEADER{
            return Err(Error::InvalidContext);
        }
        let mut p=Vec::new();
        p.try_reserve_exact(HEADER+self.authorization.len()).map_err(|_|Error::InvalidContext)?;
        p.extend_from_slice(MAGIC);p.extend_from_slice(&a.pool);p.extend_from_slice(&a.owner);
        for n in [a.birth,a.volume,a.blocks,u64::try_from(self.len).map_err(|_|Error::InvalidContext)?]{
            p.extend_from_slice(&n.to_le_bytes());
        }
        p.extend_from_slice(&self.digest);
        p.extend_from_slice(&self.authorization);
        Ok(Checkpoint{revision:self.revision,payload:p})
    }
    fn decode(c:&Checkpoint)->Result<Self,Error>{
        let p=&c.payload;
        if p.len()<HEADER || p.len()>nv_checkpoint::MAX_PAYLOAD || &p[..8]!=MAGIC{
            return Err(Error::Authentication);
        }
        let field=|at:usize|u64::from_le_bytes(p[at..at+8].try_into().unwrap());
        let selected=Self{revision:c.revision,allocation:RegistryAllocation{
            pool:p[8..40].try_into().unwrap(),owner:p[40..72].try_into().unwrap(),
            birth:field(72),volume:field(80),blocks:field(88)},
            len:usize::try_from(field(96)).map_err(|_|Error::InvalidEnvelope)?,
            digest:p[104..136].try_into().unwrap(),authorization:p[HEADER..].to_vec()};
        if selected.checkpoint()?!=*c{return Err(Error::Authentication);}
        Ok(selected)
    }
}

/// Genesis authorizes the exact logical value and independent owner/pool,
/// not an arbitrary preselected free location. The actual locator is
/// selected under the authenticated map lease and committed by registry NV.
pub(crate) fn genesis_digest(domain:Domain,pool:[u8;32],owner:[u8;32],
    bytes:&[u8],authorization:&[u8])->[u8;32]{
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso pool registry genesis v1\0");h.update([domain as u8]);
    h.update(pool);h.update(owner);h.update(digest(bytes));h.update(digest(authorization));
    h.finalize().into()
}

pub(crate) struct Records<'a,N,S>{
    journal:nv_checkpoint::Journal<'a,N,S>,
    pool:[u8;32],
    fenced:bool,
}
impl<'a,N:NvDigest,S:Slots> Records<'a,N,S>{
    pub(crate) fn new(journal:nv_checkpoint::Journal<'a,N,S>,domain:Domain,pool:[u8;32])
        ->Result<Self,Error>{
        if !matches!(domain,Domain::Capacity|Domain::Quota) || journal.domain()!=domain ||
            pool==[0;32] || journal.binding()==pool{return Err(Error::InvalidContext);}
        Ok(Self{journal,pool,fenced:false})
    }
    pub(crate) fn genesis_digest(&self,bytes:&[u8],auth:&[u8])->[u8;32]{
        genesis_digest(self.journal.domain(),self.pool,self.journal.binding(),bytes,auth)
    }
    fn check<D:DataIo,A:MapAuthority>(&self,pool:&AuthenticatedSession<D,A>)->Result<(),Error>{
        if self.fenced || pool.pin().map_err(|_|Error::Authentication)?.binding!=self.pool{
            return Err(Error::Authentication);
        }
        Ok(())
    }
    fn recover_inner<D:DataIo,A:MapAuthority>(&mut self,pool:&mut AuthenticatedSession<D,A>)
        ->Result<(Selected,Vec<u8>),Error>{
        self.check(pool)?;
        let c=self.journal.current()?;
        let selected=Selected::decode(&c)?;
        if selected.allocation.pool!=self.pool || selected.allocation.owner!=self.journal.binding(){
            return Err(Error::Authentication);
        }
        let bytes=pool.read_registry(selected.allocation,selected.len).map_err(|_|Error::Authentication)?;
        if bytes.len()!=selected.len || digest(&bytes)!=selected.digest{return Err(Error::Authentication);}
        Ok((selected,bytes))
    }
    pub(crate) fn recover<D:DataIo,A:MapAuthority>(&mut self,pool:&mut AuthenticatedSession<D,A>)
        ->Result<(Selected,Vec<u8>),Error>{
        let result=self.recover_inner(pool);
        if result.is_err(){self.fenced=true;}
        result
    }
    fn stage<D:DataIo,A:MapAuthority>(&mut self,pool:&mut AuthenticatedSession<D,A>,
        revision:u64,bytes:&[u8],auth:&[u8])->Result<Selected,Error>{
        if bytes.is_empty() || auth.len()>nv_checkpoint::MAX_PAYLOAD-HEADER{
            return Err(Error::InvalidContext);
        }
        let mut authorization=Vec::new();
        authorization.try_reserve_exact(auth.len()).map_err(|_|Error::InvalidContext)?;
        authorization.extend_from_slice(auth);
        let allocation=pool.stage_registry(self.journal.binding(),bytes).map_err(|_|Error::Authentication)?;
        let selected=Selected{revision,allocation,len:bytes.len(),digest:digest(bytes),authorization};
        selected.checkpoint()?;
        Ok(selected)
    }
    pub(crate) fn initialize<D:DataIo,A:MapAuthority>(&mut self,pool:&mut AuthenticatedSession<D,A>,
        initial:[u8;32],authorized:[u8;32],bytes:&[u8],auth:&[u8])->Result<Selected,Error>{
        let result=(||{
            self.check(pool)?;
            if self.genesis_digest(bytes,auth)!=authorized{return Err(Error::Authentication);}
            self.journal.check_unused(initial)?;
            // Only explicit unused NV authorizes dropping abandoned
            // genesis allocations. A missing checkpoint is not enough.
            pool.reclaim_registries(self.journal.binding(),None).map_err(|_|Error::Authentication)?;
            let next=self.stage(pool,1,bytes,auth)?;
            self.journal.initialize(initial,&next.checkpoint()?)?;
            let (confirmed,actual)=self.recover_inner(pool)?;
            if confirmed!=next || actual!=bytes{return Err(Error::Authentication);}
            Ok(next)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    /// Candidate must already be semantically validated by the typed
    /// capacity/quota wrapper, including verification of the old value.
    /// No cleanup after a failed/ambiguous publication. Old and new
    /// allocations remain pinned by PoolMap until registry recovery.
    pub(crate) fn publish<D:DataIo,A:MapAuthority>(&mut self,pool:&mut AuthenticatedSession<D,A>,
        expected:&Selected,bytes:&[u8],auth:&[u8])->Result<Selected,Error>{
        let result=(||{
            let (old,_)=self.recover_inner(pool)?;
            if &old!=expected{return Err(Error::Authentication);}
            let revision=old.revision.checked_add(1).ok_or(Error::InvalidContext)?;
            // Collect only this owner's abandoned allocations after
            // confirming the current exact record. Do not free its source.
            pool.reclaim_registries(self.journal.binding(),Some(old.allocation))
                .map_err(|_|Error::Authentication)?;
            let next=self.stage(pool,revision,bytes,auth)?;
            self.journal.compare_exchange(&old.checkpoint()?,&next.checkpoint()?)?;
            let (confirmed,actual)=self.recover_inner(pool)?;
            if confirmed!=next || actual!=bytes{return Err(Error::Authentication);}
            Ok(next)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    pub(crate) fn reclaim<D:DataIo,A:MapAuthority>(&mut self,pool:&mut AuthenticatedSession<D,A>,
        expected:&Selected)->Result<u64,Error>{
        let result=(||{
            let (current,_)=self.recover_inner(pool)?;
            if &current!=expected{return Err(Error::Authentication);}
            pool.reclaim_registries(self.journal.binding(),Some(current.allocation))
                .map_err(|_|Error::Authentication)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
}
