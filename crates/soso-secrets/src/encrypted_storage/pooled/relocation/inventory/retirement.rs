//! Retirement of a closed transaction's retained copy through the single
//! auxiliary selector, and release of its blocks.
//!
//! Order: grant, intent, pool-map CAS, receipt. The grant alone already
//! stops every historical use of the copy, because all of them require
//! the two logical retirement records to be unused.
//!
//! The physical protocol in `retention::retirement` names the exact map
//! before and after the release. That is impossible here: the selector
//! stores its records in the same pool, so selecting one moves the map.
//! These records name both allocations and the exact block count instead.
//! Release is recognised by the absence of the retained OWNER, unique to
//! one anchor. A volume number proves nothing: the pool reuses it, and the
//! receipt itself may take the one just freed.
//!
//! The live root may be later than the closed one. No root or EFI write.
//! The encrypted archive of a reversal goes last. Restoring needs both the
//! archive and the copy, so the selected receipt already makes it useless
//! and no further record is needed: its registry owner is also unique.
use super::*;
use super::auxiliary::{Auxiliary,Change,Identity,Plan};

const GRANT_MAGIC:&[u8;8]=b"SOSOLG01";
const INTENT_MAGIC:&[u8;8]=b"SOSOLI01";
const RECEIPT_MAGIC:&[u8;8]=b"SOSOLC01";
const GRANT_BYTES:usize=8+8*32;
const RECLAIM_BYTES:usize=8+2*32+2*72+8;

/// Next logical record to select.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Step{
    /// Give up the retained copy of a closed transaction.
    Grant,
    /// Name the exact allocation to release and its block count.
    Intent,
    /// Record the release, once the pool no longer holds the copy.
    Receipt,
}
/// What the selected records and the pool say, for cold recovery.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Retirement{
    Unstarted,
    Granted,
    Planned{blocks:u64},
    Released{blocks:u64},
    Completed{blocks:u64},
}

fn payload(magic:&[u8;8],len:usize,parts:&[&[u8]])->Result<Vec<u8>,Error>{
    let mut p=Vec::new();p.try_reserve_exact(len).map_err(|_|Error::InvalidContext)?;
    p.extend_from_slice(magic);
    for part in parts{p.extend_from_slice(part);}
    if p.len()!=len || len>nv_checkpoint::MAX_PAYLOAD{return Err(Error::InvalidContext);}
    Ok(p)
}
fn terminal_digest(t:Terminal)->[u8;32]{
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso logical OTA retired terminal v1\0");
    h.update((t.outcome as u64).to_le_bytes());
    h.update(t.root.generation.to_le_bytes());h.update(t.root.digest);h.update(t.evidence);
    h.finalize().into()
}
/// `exclusion` commits to the administrator's exclusion of every consumer
/// of the historical copy. It is not derived from the closed transaction.
fn grant(config:Config,t:Transaction,location:[u8;32],record:RetainedRoot,terminal:Terminal,
    exclusion:[u8;32])->Result<Checkpoint,Error>{
    if exclusion==[0;32]{return Err(Error::Authentication);}
    let retained=digest(&record.checkpoint(config,t.anchor.transaction)?.payload);
    Ok(Checkpoint{revision:1,payload:payload(GRANT_MAGIC,GRANT_BYTES,&[&config.binding()?,
        &t.anchor.transaction,&t.authorities[0],&t.authorities[3],&location,&retained,
        &terminal_digest(terminal),&exclusion])?})
}
fn allocation(a:EncryptedAllocation)->[u8;72]{
    let mut b=[0;72];b[..32].copy_from_slice(&a.owner);
    for (i,n) in [a.birth,a.volume,a.blocks,a.floor,a.guarantee].into_iter().enumerate(){
        b[32+i*8..40+i*8].copy_from_slice(&n.to_le_bytes());
    }
    b
}
fn reclaim(grant:&Checkpoint,binding:[u8;32],active:EncryptedAllocation,retained:EncryptedAllocation,
    blocks:u64,completed:bool)->Result<Checkpoint,Error>{
    if blocks==0 || blocks>retained.blocks || active.pool!=retained.pool ||
        active.owner==retained.owner || active.volume==retained.volume{return Err(Error::Authentication);}
    Ok(Checkpoint{revision:if completed{2}else{1},payload:payload(
        if completed{RECEIPT_MAGIC}else{INTENT_MAGIC},RECLAIM_BYTES,&[&digest(&grant.payload),&binding,
        &allocation(active),&allocation(retained),&blocks.to_le_bytes()])?})
}
/// Block count and completion of a selected record. Everything else in it
/// must be exactly what the other authorities give.
fn selected_reclaim(c:&Checkpoint,grant:&Checkpoint,binding:[u8;32],active:EncryptedAllocation,
    retained:EncryptedAllocation)->Result<(u64,bool),Error>{
    let completed=match c.revision{1=>false,2=>true,_=>return Err(Error::Authentication)};
    if c.payload.len()!=RECLAIM_BYTES{return Err(Error::Authentication);}
    let blocks=u64::from_le_bytes(c.payload[RECLAIM_BYTES-8..].try_into().unwrap());
    if reclaim(grant,binding,active,retained,blocks,completed)?!=*c{return Err(Error::Authentication);}
    Ok((blocks,completed))
}

fn owns_registry(pool:&impl RegistryPool,owner:[u8;32])->Result<bool,Error>{
    Ok(pool.snapshot().map_err(|_|Error::Authentication)?.volumes.iter()
        .any(|v|v.registry.is_some_and(|tag|tag.owner==owner)))
}

struct Progress{
    history:History,
    id:Identity,
    live:RootPin,
    active:EncryptedAllocation,
    retained:EncryptedAllocation,
    grant:Checkpoint,
    binding:[u8;32],
    external:[[u8;32];8],
    state:Retirement,
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    fn retirement_progress<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,transaction:[u8;32],exclusion:[u8;32])->Result<Progress,Error>{
        let config=self.context.config;
        if reloc.config!=config || reloc.journal.binding()!=self.context.location_binding{
            return Err(Error::Authentication);
        }
        let history=self.current(pool)?;
        // Maintenance never overlaps an update in progress.
        if history.pending().is_some(){return Err(Error::Authentication);}
        let e=*history.entries.iter().find(|e|e.transaction.anchor.transaction==transaction)
            .ok_or(Error::Authentication)?;
        let t=e.transaction;
        let terminal=e.terminal.ok_or(Error::Authentication)?;
        let record=e.retained.ok_or(Error::Authentication)?;
        let id=Identity::new(t.anchor,t.release)?;
        let (granted,reclaimed)=auxiliary.verify_closed(&self.context,&e,pool)?;

        // Authenticates the live catalog and its selected location.
        let live=root.current()?;
        if !recovery::at_or_after(live,terminal.root) ||
            reloc.ota_anchor(pool,root,key,transaction,live)?.location!=t.anchor.location{
            return Err(Error::Authentication);
        }
        let active=reloc.selected()?.1.allocation.ok_or(Error::Authentication)?;
        config.check_allocation(active)?;
        let retained=record.allocation;
        if active.owner==retained.owner ||
            pool.encrypted_allocation(active.owner).map_err(|_|Error::Authentication)?!=active{
            return Err(Error::Authentication);
        }
        let present=pool.snapshot().map_err(|_|Error::Authentication)?.volumes.iter()
            .any(|v|v.encrypted.is_some_and(|tag|tag.owner==retained.owner));
        if present{
            if pool.encrypted_role(retained).map_err(|_|Error::Authentication)?
                !=soso_storage_pool::EncryptedRole::Retention{return Err(Error::Authentication);}
            super::super::retention::verify_retained_copy(config,pool,key,record)?;
        }

        let grant=grant(config,t,self.context.location_binding,record,terminal,exclusion)?;
        if granted.as_ref().is_some_and(|c|*c!=grant){return Err(Error::Authentication);}
        let binding=t.authorities[4];
        let reclaimed=reclaimed.as_ref()
            .map(|c|selected_reclaim(c,&grant,binding,active,retained)).transpose()?;
        // The copy may be missing only under a selected intent, and a
        // receipt is false while the copy is still there.
        let state=match (granted.is_some(),reclaimed,present){
            (false,None,true)=>Retirement::Unstarted,
            (true,None,true)=>Retirement::Granted,
            (true,Some((blocks,false)),true)=>Retirement::Planned{blocks},
            (true,Some((blocks,false)),false)=>Retirement::Released{blocks},
            (true,Some((blocks,true)),false)=>Retirement::Completed{blocks},
            _=>return Err(Error::Authentication),
        };
        if self.current(pool)?!=history || root.current()?!=live{return Err(Error::Authentication);}
        let a=t.authorities;
        let external=[self.context.owner,auxiliary.owner(),self.context.location_binding,
            a[0],a[1],a[2],a[3],a[4]];
        Ok(Progress{history,id,live,active,retained,grant,binding,external,state})
    }

    fn primary_pin<P:EncryptedPool>(pool:&P)
        ->Result<soso_storage_pool::commit::authenticated::dynamic::primary::PrimaryPin,Error>{
        match pool.selector().map_err(|_|Error::Authentication)?{
            PoolSelector::Primary(pin)=>Ok(pin),
            _=>Err(Error::Authentication),
        }
    }

    fn retirement_change<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,transaction:[u8;32],exclusion:[u8;32],step:Step)
        ->Result<Change,Error>{
        let p=self.retirement_progress(reloc,pool,root,key,auxiliary,transaction,exclusion)?;
        // Each step admits its own state or its retry after a lost response.
        let (domain,next)=match (step,p.state){
            (Step::Grant,Retirement::Unstarted|Retirement::Granted)=>(Domain::OtaRetire,p.grant),
            (Step::Intent,Retirement::Granted)=>{
                let prior=Self::primary_pin(pool)?;
                let (_,blocks)=pool.preview_retention_reclaim(prior,p.active,p.retained)
                    .map_err(|_|Error::Authentication)?;
                (Domain::OtaReclaim,reclaim(&p.grant,p.binding,p.active,p.retained,blocks,false)?)
            },
            (Step::Intent,Retirement::Planned{blocks})=>
                (Domain::OtaReclaim,reclaim(&p.grant,p.binding,p.active,p.retained,blocks,false)?),
            (Step::Receipt,Retirement::Released{blocks}|Retirement::Completed{blocks})=>
                (Domain::OtaReclaim,reclaim(&p.grant,p.binding,p.active,p.retained,blocks,true)?),
            _=>return Err(Error::Authentication),
        };
        let change=auxiliary.advance_to(pool,p.id,domain,next)?;
        if self.current(pool)?!=p.history || root.current()?!=p.live{return Err(Error::Authentication);}
        Ok(change)
    }

    /// Read-only state of one closed transaction.
    pub fn retirement_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,transaction:[u8;32],exclusion:[u8;32])->Result<Retirement,Error>{
        let result=self.retirement_progress(reloc,pool,root,key,auxiliary,transaction,exclusion).map(|p|p.state);
        if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Read-only plan of one record, for independent approval.
    pub fn preview_retirement_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,transaction:[u8;32],exclusion:[u8;32],step:Step)
        ->Result<(Plan,[u8;32]),Error>{
        let result=(||{
            let change=self.retirement_change(reloc,pool,root,key,auxiliary,transaction,exclusion,step)?;
            auxiliary.preview(pool,self,&change)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Select exactly the approved record. After a lost response the same
    /// plan is recognised as selected and nothing is written.
    pub fn select_retirement_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,transaction:[u8;32],exclusion:[u8;32],step:Step,
        plan:Plan,authorized:[u8;32])->Result<(),Error>{
        let result=(||{
            let change=self.retirement_change(reloc,pool,root,key,auxiliary,transaction,exclusion,step)?;
            auxiliary.publish(pool,self,&change,plan,authorized)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Return the copy's blocks to the pool under the selected intent,
    /// whose approval covers this exact allocation and block count. Blocks
    /// are not erased. If the copy is already gone nothing is written.
    pub fn release_retired_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,transaction:[u8;32],exclusion:[u8;32])->Result<u64,Error>{
        let result=(||{
            let p=self.retirement_progress(reloc,pool,root,key,auxiliary,transaction,exclusion)?;
            let blocks=match p.state{
                Retirement::Planned{blocks}=>blocks,
                Retirement::Released{blocks}|Retirement::Completed{blocks}=>return Ok(blocks),
                _=>return Err(Error::Authentication),
            };
            let prior=Self::primary_pin(pool)?;
            pool.verify_reclaim_context(prior,&p.external).map_err(|_|Error::Authentication)?;
            let (next,released)=pool.preview_retention_reclaim(prior,p.active,p.retained)
                .map_err(|_|Error::Authentication)?;
            if released!=blocks{return Err(Error::Authentication);}
            pool.publish_retention_reclaim(prior,p.active,p.retained,next,released)
                .map_err(|_|Error::Authentication)?;
            pool.verify_reclaim_context(next,&p.external).map_err(|_|Error::Authentication)?;
            let after=self.retirement_progress(reloc,pool,root,key,auxiliary,transaction,exclusion)?;
            if after.state!=(Retirement::Released{blocks}) || after.history!=p.history || after.live!=p.live{
                return Err(Error::Authentication);
            }
            Ok(blocks)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Return to the pool the encrypted reversal archive of a transaction
    /// whose retirement is complete, along with any candidate staged for it
    /// and never selected. The inventory keeps its digest as history.
    /// Blocks are not erased. Returns the blocks released, 0 if none were
    /// left, so a retry after a lost response writes nothing.
    pub fn release_archive_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut Auxiliary<'_,R,U>,transaction:[u8;32],exclusion:[u8;32])->Result<u64,Error>{
        let result=(||{
            let p=self.retirement_progress(reloc,pool,root,key,auxiliary,transaction,exclusion)?;
            if !matches!(p.state,Retirement::Completed{..}){return Err(Error::Authentication);}
            let e=p.history.entries.iter().find(|e|e.transaction.anchor.transaction==transaction)
                .ok_or(Error::Authentication)?;
            let owner=self.context.archive_owner(e.transaction);
            if !owns_registry(pool,owner)?{return Ok(0);}
            if let Some(a)=e.archive{
                let len=usize::try_from(a.len).map_err(|_|Error::Authentication)?;
                if a.allocation.owner!=owner || digest(&pool.read_registry(a.allocation,len)
                    .map_err(|_|Error::Authentication)?)!=a.digest{return Err(Error::Authentication);}
            }
            let [a,b,c,d,f,g,h,i]=p.external;
            let external=[a,b,c,d,f,g,h,i,owner];
            pool.verify_reclaim_context(Self::primary_pin(pool)?,&external).map_err(|_|Error::Authentication)?;
            let blocks=pool.reclaim_registries(owner,None).map_err(|_|Error::Authentication)?;
            pool.verify_reclaim_context(Self::primary_pin(pool)?,&external).map_err(|_|Error::Authentication)?;
            let after=self.retirement_progress(reloc,pool,root,key,auxiliary,transaction,exclusion)?;
            if blocks==0 || owns_registry(pool,owner)? || after.state!=p.state ||
                after.history!=p.history || after.live!=p.live{return Err(Error::Authentication);}
            Ok(blocks)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn reclaim_record_names_one_exact_release(){
        let a=|owner:u8,volume:u64|EncryptedAllocation{pool:[1;32],owner:[owner;32],birth:3,volume,
            blocks:64,floor:0,guarantee:64};
        let grant=Checkpoint{revision:1,payload:alloc::vec![7;GRANT_BYTES]};
        let other=Checkpoint{revision:1,payload:alloc::vec![8;GRANT_BYTES]};
        let intent=reclaim(&grant,[9;32],a(2,4),a(3,5),12,false).unwrap();
        let receipt=reclaim(&grant,[9;32],a(2,4),a(3,5),12,true).unwrap();
        assert_eq!(selected_reclaim(&intent,&grant,[9;32],a(2,4),a(3,5)).unwrap(),(12,false));
        assert_eq!(selected_reclaim(&receipt,&grant,[9;32],a(2,4),a(3,5)).unwrap(),(12,true));
        assert!(selected_reclaim(&intent,&other,[9;32],a(2,4),a(3,5)).is_err());
        assert!(selected_reclaim(&intent,&grant,[10;32],a(2,4),a(3,5)).is_err());
        assert!(selected_reclaim(&intent,&grant,[9;32],a(2,4),a(3,6)).is_err());
        assert!(selected_reclaim(&intent,&grant,[9;32],a(2,6),a(3,5)).is_err());
        // An intent cannot be presented as its own receipt.
        let forged=Checkpoint{revision:2,payload:intent.payload.clone()};
        assert!(selected_reclaim(&forged,&grant,[9;32],a(2,4),a(3,5)).is_err());
        assert!(reclaim(&grant,[9;32],a(2,4),a(3,5),0,false).is_err());
        assert!(reclaim(&grant,[9;32],a(2,4),a(3,5),65,false).is_err());
        assert!(reclaim(&grant,[9;32],a(2,4),a(3,4),12,false).is_err());
    }
}
