//! Explicit migration of an existing independently selected historical
//! copy from the old unclassified tag to Primary Retention. No copy,
//! new birth, root advance, retention revision change or payload release.
//! Never classify a volume by owner prefix alone. Offline only: the
//! administrator must hold all physical/root/location/retention leases
//! and exclude boot/mount consumers until the independent receipt.
use super::*;
use soso_storage_pool::{EncryptedRole,commit::authenticated::{
    classified::PoolSelector,dynamic::primary::{PrimaryPin,PRIMARY_PIN_BYTES}}};

const INTENT:&[u8;8]=b"SOSORM01";
const RECEIPT:&[u8;8]=b"SOSORM02";
const HEADER:usize=248;
const SIZE:usize=HEADER+2*PRIMARY_PIN_BYTES+BYTES;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RoleMigration{
    binding:[u8;32],retention:[u8;32],location:[u8;32],
    active:EncryptedAllocation,historical:RetainedRoot,live:RootPin,
    prior:PrimaryPin,next:PrimaryPin,
}
impl RoleMigration{
    pub fn historical(&self)->RetainedRoot{self.historical}
    pub fn predecessor(&self)->PrimaryPin{self.prior}
    pub fn successor(&self)->PrimaryPin{self.next}
    pub fn live(&self)->RootPin{self.live}
    fn external(&self)->[[u8;32];3]{[self.binding,self.retention,self.location]}
    fn checkpoint(self,config:Config,completed:bool)->Result<Checkpoint,Error>{
        config.check_allocation(self.active)?;
        config.check_root(self.live)?;
        self.prior.successor(self.next).map_err(|_|Error::Authentication)?;
        let h=self.historical;
        let reserved=[config.binding()?,config.pool,config.request.binding,config.source,[0;32]];
        let external=self.external();
        if self.prior.pool!=config.pool || self.prior.volumes!=self.next.volumes ||
            self.prior.extents!=self.next.extents ||
            self.prior.generation<self.active.birth || self.prior.generation<h.allocation.birth ||
            self.active.volume==h.allocation.volume || self.active.owner==h.allocation.owner ||
            self.live.generation<h.anchor.root.generation ||
            (self.live.generation==h.anchor.root.generation && self.live!=h.anchor.root) ||
            external.iter().enumerate().any(|(i,id)|reserved.contains(id)||external[..i].contains(id)){
            return Err(Error::Authentication);
        }
        let retained=h.checkpoint(config,h.anchor.transaction)?;
        let mut p=Vec::new();p.try_reserve_exact(SIZE).map_err(|_|Error::InvalidContext)?;
        p.extend_from_slice(if completed{RECEIPT}else{INTENT});
        for field in [self.binding,self.retention,self.location,self.active.pool,self.active.owner]{
            p.extend_from_slice(&field);
        }
        for n in [self.active.birth,self.active.volume,self.active.blocks,self.active.floor,
            self.active.guarantee,self.live.generation]{p.extend_from_slice(&n.to_le_bytes());}
        p.extend_from_slice(&self.live.digest);
        for pin in [self.prior,self.next]{p.extend_from_slice(&pin.encode().map_err(|_|Error::Authentication)?);}
        p.extend_from_slice(&retained.payload);
        if p.len()!=SIZE{return Err(Error::Authentication);}
        Ok(Checkpoint{revision:if completed{2}else{1},payload:p})
    }
    fn decode(config:Config,transaction:[u8;32],binding:[u8;32],c:&Checkpoint)
        ->Result<(Self,bool),Error>{
        let complete=match c.revision{1=>false,2=>true,_=>return Err(Error::Authentication)};
        let p=&c.payload;
        if p.len()!=SIZE || !p.starts_with(if complete{RECEIPT}else{INTENT}) || p[8..40]!=binding{
            return Err(Error::Authentication);
        }
        let n=|at:usize|u64::from_le_bytes(p[at..at+8].try_into().unwrap());
        let next_at=HEADER+PRIMARY_PIN_BYTES;let historical_at=next_at+PRIMARY_PIN_BYTES;
        let r=config.request;
        let value=Self{binding,retention:p[40..72].try_into().unwrap(),location:p[72..104].try_into().unwrap(),
            active:EncryptedAllocation{pool:p[104..136].try_into().unwrap(),owner:p[136..168].try_into().unwrap(),
                birth:n(168),volume:n(176),blocks:n(184),floor:n(192),guarantee:n(200)},
            live:RootPin{device:r.device,binding:r.binding,key_epoch:r.key_epoch,generation:n(208),
                digest:p[216..248].try_into().unwrap()},
            prior:PrimaryPin::decode(&p[HEADER..next_at]).map_err(|_|Error::Authentication)?,
            next:PrimaryPin::decode(&p[next_at..historical_at]).map_err(|_|Error::Authentication)?,
            historical:RetainedRoot::decode(config,transaction,
                &Checkpoint{revision:1,payload:p[historical_at..].to_vec()})?};
        if value.checkpoint(config,complete)?!=*c{return Err(Error::Authentication);}
        Ok((value,complete))
    }
    /// Exact commitment for independent maintenance authorization.
    /// Computing it grants no permission by itself.
    pub fn commitment(&self,config:Config)->Result<[u8;32],Error>{
        Ok(digest(&self.checkpoint(config,false)?.payload))
    }
}

impl<N:NvDigest,S:Slots> Retention<'_,N,S>{
    fn role_context<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        binding:[u8;32])->Result<(RetainedRoot,EncryptedAllocation,RootPin,PrimaryPin),Error>{
        self.check_relocation(reloc)?;
        let external=[binding,self.journal.binding(),reloc.journal.binding()];
        let reserved=[self.config.binding()?,self.config.pool,self.config.request.binding,
            self.config.source,[0;32]];
        if external.iter().enumerate().any(|(i,id)|reserved.contains(id)||external[..i].contains(id)){
            return Err(Error::Authentication);
        }
        let PoolSelector::Primary(map)=pool.selector().map_err(|_|Error::Authentication)?
            else{return Err(Error::Authentication);};
        if map.pool!=self.config.pool{return Err(Error::Authentication);}
        pool.verify_reclaim_context(map,&external).map_err(|_|Error::Authentication)?;
        let live=authority.current()?;
        let (location,selection)=reloc.selected()?;
        let active=selection.allocation.ok_or(Error::Authentication)?;
        self.config.check_allocation(active)?;
        // Recover requires a selected rev1 historical record; a retired
        // tombstone is deliberately not eligible for this migration.
        let historical=self.recover(reloc,pool,authority,key)?;
        if active.owner==historical.allocation.owner || active.volume==historical.allocation.volume ||
            pool.encrypted_allocation(active.owner).map_err(|_|Error::Authentication)?!=active ||
            pool.encrypted_role(active).map_err(|_|Error::Authentication)?!=EncryptedRole::Unclassified{
            return Err(Error::Authentication);
        }
        {
            let (mut device,mut root)=reloc.attach_pooled(pool,authority)?;
            let mut storage=Storage::attach_current(&mut device,&mut root)?;
            storage.verify_current(key,validate_floor(self.config.request,self.config.floor)?.slots())?;
        }
        if self.selected()?.1!=historical || reloc.selected()?.0!=location ||
            authority.current()?!=live || pool.selector().map_err(|_|Error::Authentication)?!=PoolSelector::Primary(map){
            return Err(Error::Authentication);
        }
        Ok((historical,active,live,map))
    }

    /// Preview an exact, metadata-only transition for an authenticated
    /// legacy historical copy. The independent journal must be unused
    /// when the plan is subsequently selected. No automatic migration.
    pub fn preview_legacy_role<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        binding:[u8;32])->Result<RoleMigration,Error>{
        let result=(||{
            let (historical,active,live,prior)=self.role_context(reloc,pool,authority,key,binding)?;
            if pool.encrypted_role(historical.allocation).map_err(|_|Error::Authentication)?
                !=EncryptedRole::Unclassified{return Err(Error::Authentication);}
            let next=pool.preview_legacy_retention_role(prior,active,historical.allocation)
                .map_err(|_|Error::Authentication)?;
            let record=RoleMigration{binding,retention:self.journal.binding(),location:reloc.journal.binding(),
                active,historical,live,prior,next};
            record.checkpoint(self.config,false)?;
            if self.role_context(reloc,pool,authority,key,binding)?!=(historical,active,live,prior){
                return Err(Error::Authentication);
            }
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Record the independently approved plan before permitting a map
    /// CAS. Do not retry after ambiguity without reopening authorities.
    pub fn record_legacy_role<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        journal:&mut nv_checkpoint::Journal<'_,R,U>,initial:[u8;32],authorized:[u8;32])
        ->Result<RoleMigration,Error>{
        let result=(||{
            if journal.domain()!=Domain::OtaRetentionRole{return Err(Error::Authentication);}
            journal.check_unused(initial)?;
            let record=self.preview_legacy_role(reloc,pool,authority,key,journal.binding())?;
            if record.commitment(self.config)?!=authorized{return Err(Error::Authentication);}
            let checkpoint=record.checkpoint(self.config,false)?;
            journal.initialize(initial,&checkpoint)?;
            if journal.current()?!=checkpoint || pool.selector().map_err(|_|Error::Authentication)?
                !=PoolSelector::Primary(record.prior){return Err(Error::Authentication);}
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Guarded mount entry for a profile whose provisioner has pinned
    /// the independent role-migration journal in addition to the reclaim
    /// authorities. Reject a selected but unfinished migration, including
    /// a map CAS that committed before its role receipt. A completed
    /// receipt is historical evidence; later legitimate maps and roots
    /// may be current. This does not discover or provision authorities.
    ///
    /// The caller must enforce this entry on ALL mounts for this profile
    /// and keep the leases exclusive for the entire returned borrow.
    /// The simpler reclaim-only entry is not sufficient for this profile.
    pub fn open_primary_role_guarded<'p,P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots,J:NvDigest,W:Slots>(
        &'p mut self,reloc:&'p mut Relocation<'_,M,T>,pool:&'p mut P,authority:&'p mut A,key:&DataKey,
        grant:&'p mut nv_checkpoint::Journal<'_,R,U>,grant_initial:[u8;32],
        reclaim:&'p mut nv_checkpoint::Journal<'_,Q,V>,reclaim_initial:[u8;32],
        role:&'p mut nv_checkpoint::Journal<'_,J,W>,role_initial:[u8;32])
        ->Result<(P::Device<'p>,PooledAuthority<'p,A>),Error>{
        let prepared=(||{
            self.check_relocation(reloc)?;
            if role.domain()!=Domain::OtaRetentionRole{return Err(Error::Authentication);}
            let external=[self.journal.binding(),reloc.journal.binding(),grant.binding(),
                reclaim.binding(),role.binding()];
            let reserved=[self.config.binding()?,self.config.pool,self.config.request.binding,
                self.config.source,[0;32]];
            if external.iter().enumerate().any(|(i,id)|reserved.contains(id)||external[..i].contains(id)){
                return Err(Error::Authentication);
            }
            let PoolSelector::Primary(map)=pool.selector().map_err(|_|Error::Authentication)?
                else{return Err(Error::Authentication);};
            if map.pool!=self.config.pool{return Err(Error::Authentication);}
            pool.verify_reclaim_context(map,&external).map_err(|_|Error::Authentication)?;
            let before=role.current_or_unused(role_initial)?;
            // Direct genesis migrates before creating retention, so a
            // native typed historical copy needs no legacy-role journal.
            // Verify that copy and its independent location even if the
            // role selector is unused. Do not mount on a mere record.
            if self.config.is_direct(){
                if before.is_some(){return Err(Error::Authentication);}
                let retention=self.journal.current()?;
                if retention.revision==1{
                    let record=self.recover(reloc,pool,authority,key)?;
                    if pool.encrypted_role(record.allocation).map_err(|_|Error::Authentication)?
                        !=EncryptedRole::Retention || self.journal.current()?!=retention ||
                        pool.selector().map_err(|_|Error::Authentication)?!=PoolSelector::Primary(map){
                        return Err(Error::Authentication);
                    }
                }else if retention.revision!=2{return Err(Error::Authentication);}
                // A tombstone is admitted only by the existing completed
                // reclaim receipt gate below, never by its revision alone.
            }
            if let Some(c)=&before{
                let (record,completed)=RoleMigration::decode(self.config,self.transaction,role.binding(),c)?;
                if !completed || record.retention!=self.journal.binding() ||
                    record.location!=reloc.journal.binding() || map.device!=record.next.device ||
                    map.pool!=record.next.pool || map.start!=record.next.start || map.blocks!=record.next.blocks ||
                    map.metadata_volume!=record.next.metadata_volume || map.migration!=record.next.migration ||
                    map.generation<record.next.generation ||
                    (map.generation==record.next.generation && map!=record.next){
                    return Err(Error::Authentication);
                }
                let live=authority.current()?;
                self.config.check_root(live)?;
                if live.generation<record.live.generation ||
                    (live.generation==record.live.generation && live!=record.live){return Err(Error::Authentication);}
                let (location,selection)=reloc.selected()?;
                if selection.allocation!=Some(record.active) ||
                    digest(&location.payload)!=record.historical.anchor.location{return Err(Error::Authentication);}
                let retention=self.journal.current()?;
                match retention.revision{
                    1=>{
                        if RetainedRoot::decode(self.config,self.transaction,&retention)?!=record.historical ||
                            pool.encrypted_role(record.historical.allocation).map_err(|_|Error::Authentication)?
                                !=EncryptedRole::Retention{return Err(Error::Authentication);}
                    },
                    2=>{
                        if self.retired(grant)?.retained!=record.historical{return Err(Error::Authentication);}
                    },
                    _=>return Err(Error::Authentication),
                }
                if self.journal.current()?!=retention || authority.current()?!=live ||
                    reloc.selected()?.0!=location{return Err(Error::Authentication);}
            }
            if role.current_or_unused(role_initial)?!=before{return Err(Error::Authentication);}
            Ok(before)
        })();
        let before=match prepared{
            Ok(v)=>v,Err(e)=>{self.fenced=true;reloc.fenced=true;return Err(e);}
        };
        let mounted=self.open_primary_reclaim_guarded(reloc,pool,authority,key,
            grant,grant_initial,reclaim,reclaim_initial)?;
        // The lease on role is also held for 'p by the signature.
        // On ambiguity drop both handles, never return a writable view.
        if role.current_or_unused(role_initial)?!=before{return Err(Error::Authentication);}
        Ok(mounted)
    }

    /// Recover either exact predecessor or successor under the selected
    /// independent intent. No other map, no later root, no recapture,
    /// no retirement. The retained graph remains readable throughout.
    /// Hold all offline leases until the independent receipt is durable.
    pub fn finish_legacy_role<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        journal:&mut nv_checkpoint::Journal<'_,R,U>)->Result<RoleMigration,Error>{
        let result=(||{
            if journal.domain()!=Domain::OtaRetentionRole{return Err(Error::Authentication);}
            let before=journal.current()?;
            let (record,completed)=RoleMigration::decode(self.config,self.transaction,journal.binding(),&before)?;
            if self.journal.binding()!=record.retention || reloc.journal.binding()!=record.location{
                return Err(Error::Authentication);
            }
            let (historical,active,live,map)=self.role_context(reloc,pool,authority,key,journal.binding())?;
            if (historical,active,live)!=(record.historical,record.active,record.live){
                return Err(Error::Authentication);
            }
            if !completed && map==record.prior{
                if pool.encrypted_role(historical.allocation).map_err(|_|Error::Authentication)?
                    !=EncryptedRole::Unclassified ||
                    pool.preview_legacy_retention_role(map,active,historical.allocation)
                        .map_err(|_|Error::Authentication)?!=record.next || journal.current()?!=before{
                    return Err(Error::Authentication);
                }
                pool.publish_legacy_retention_role(map,active,historical.allocation,record.next)
                    .map_err(|_|Error::Authentication)?;
            }else if map!=record.next{return Err(Error::Authentication);}
            let binding=journal.binding();
            let verify=|this:&mut Self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A|
                ->Result<(),Error>{
                if this.role_context(reloc,pool,authority,key,binding)?
                    !=(record.historical,record.active,record.live,record.next) ||
                    pool.encrypted_role(historical.allocation).map_err(|_|Error::Authentication)?
                    !=EncryptedRole::Retention{return Err(Error::Authentication);}
                Ok(())
            };
            // Use an independent binding value rather than capturing the
            // mutable journal across its compare_exchange.
            verify(self,reloc,pool,authority)?;
            if journal.current()?!=before{return Err(Error::Authentication);}
            let receipt=record.checkpoint(self.config,true)?;
            if !completed{journal.compare_exchange(&before,&receipt)?;}
            if journal.current()?!=receipt{return Err(Error::Authentication);}
            verify(self,reloc,pool,authority)?;
            Ok(record)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
}
