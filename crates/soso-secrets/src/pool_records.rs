//! Shared two-authority protocol for immutable pool-backed registries.
//! PoolMap authorizes ownership; Capacity/Quota authorizes the selected
//! incarnation and exact content. A committed allocation is not itself
//! a committed registry. Reclaim only after authenticated recovery of
//! the registry AND pool, never from an unauthenticated scan or a failed CAS.
extern crate alloc;
use alloc::vec::Vec;
use crate::{digest,Error,nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use soso_storage_pool::commit::{authenticated::{classified::RegistryPool,RegistryAllocation}};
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
        if !matches!(domain,Domain::Capacity|Domain::Quota|Domain::OtaInventory|Domain::OtaAuxiliary) || journal.domain()!=domain ||
            pool==[0;32] || journal.binding()==pool{return Err(Error::InvalidContext);}
        Ok(Self{journal,pool,fenced:false})
    }
    /// Explicit migration only. A pooled selection is never treated as
    /// legacy, and a missing/corrupt checkpoint is never treated as unused.
    pub(crate) fn legacy_checkpoint(&mut self)->Result<Checkpoint,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let c=self.journal.current()?;
        if c.payload.starts_with(MAGIC){return Err(Error::Authentication);}
        Ok(c)
    }
    /// The typed caller has authenticated and decoded the legacy source
    /// and validated the exact successor. Keep the old arena untouched.
    /// On any ambiguous failure discard both sessions and recover NV.
    pub(crate) fn migrate(&mut self,pool:&mut impl RegistryPool,
        old:&Checkpoint,bytes:&[u8],auth:&[u8])->Result<Selected,Error>{
        let result=(||{
            self.check(pool)?;
            if self.legacy_checkpoint()?!=*old{return Err(Error::Authentication);}
            let revision=old.revision.checked_add(1).ok_or(Error::InvalidContext)?;
            // No pooled selection exists for this owner in the current NV.
            // Thus abandoned prior migration allocations may be reclaimed.
            pool.reclaim_registries(self.journal.binding(),None).map_err(|_|Error::Authentication)?;
            let next=self.stage(pool,revision,bytes,auth)?;
            self.journal.compare_exchange(old,&next.checkpoint()?)?;
            let (confirmed,actual)=self.recover_inner(pool)?;
            if confirmed!=next || actual!=bytes{return Err(Error::Authentication);}
            Ok(next)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    pub(crate) fn genesis_digest(&self,bytes:&[u8],auth:&[u8])->[u8;32]{
        genesis_digest(self.journal.domain(),self.pool,self.journal.binding(),bytes,auth)
    }
    fn check(&self,pool:&impl RegistryPool)->Result<(),Error>{
        if self.fenced || pool.selector().map_err(|_|Error::Authentication)?.binding()!=self.pool{
            return Err(Error::Authentication);
        }
        Ok(())
    }
    fn recover_inner(&mut self,pool:&mut impl RegistryPool)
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
    pub(crate) fn recover(&mut self,pool:&mut impl RegistryPool)
        ->Result<(Selected,Vec<u8>),Error>{
        let result=self.recover_inner(pool);
        if result.is_err(){self.fenced=true;}
        result
    }
    fn stage(&mut self,pool:&mut impl RegistryPool,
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
    pub(crate) fn initialize(&mut self,pool:&mut impl RegistryPool,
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
    /// Read-only admission of the exact genesis candidate. An
    /// advanced or corrupt selection cannot be presented as a fresh
    /// empty registry, even when the baseline root has not changed.
    pub(crate) fn preview_initialize(&mut self,pool:&mut impl RegistryPool,
        initial:[u8;32],bytes:&[u8],auth:&[u8])->Result<[u8;32],Error>{
        let result=(||{
            self.check(pool)?;
            if self.journal.current_or_unused(initial)?.is_some(){
                let (selected,actual)=self.recover_inner(pool)?;
                if selected.revision!=1 || actual!=bytes || selected.authorization!=auth{
                    return Err(Error::Authentication);
                }
            }
            Ok(self.genesis_digest(bytes,auth))
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Explicit idempotent genesis. An independently pinned unused NV
    /// value permits staging; a selected record permits only verification
    /// of the exact authorized genesis. Never reclaim a selected record
    /// or regenerate history after a lost response.
    pub(crate) fn resume_initialize(&mut self,pool:&mut impl RegistryPool,
        initial:[u8;32],authorized:[u8;32],bytes:&[u8],auth:&[u8])->Result<Selected,Error>{
        let result=(||{
            self.check(pool)?;
            if self.genesis_digest(bytes,auth)!=authorized{return Err(Error::Authentication);}
            if self.journal.current_or_unused(initial)?.is_none(){
                return self.initialize(pool,initial,authorized,bytes,auth);
            }
            let (selected,actual)=self.recover_inner(pool)?;
            if selected.revision!=1 || actual!=bytes || selected.authorization!=auth{
                return Err(Error::Authentication);
            }
            Ok(selected)
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Candidate must already be semantically validated by the typed
    /// capacity/quota wrapper, including verification of the old value.
    /// No cleanup after a failed/ambiguous publication. Old and new
    /// allocations remain pinned by PoolMap until registry recovery.
    pub(crate) fn publish(&mut self,pool:&mut impl RegistryPool,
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
    pub(crate) fn reclaim(&mut self,pool:&mut impl RegistryPool,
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


#[cfg(test)]
mod tests{
    use super::*;
    use soso_storage_pool::commit::authenticated::AuthenticatedSession;
    use crate::{capacity::{Pool,PoolLedger,Registry,Reservation},
        quota_registry::PoolQuota,nv_checkpoint::BlockSlots,nv_pool::Authority,block::Layout};
    use block_dev::{Block,BlockDevice,BlockError,MemBlockDevice};
    use sosofs::{FsError,permissions::SharedVolumeLimits,
        shared_policy::{SharedVolumePolicy,SharedVolumePolicyEntry,
            journal::{PolicyAnchor,authority::{SignedAnchor,HYBRID_SIGNATURE_BYTES,
                nv_extend::NvDigest as WireNv}}}};
    use soso_storage_pool::{Allocator,Policy,commit::{self,NewBlock},
        device::{Geometry,Adapter}};
    const MAP:[u8;32]=[1;32];
    const POOL:[u8;32]=[2;32];
    const CAP:[u8;32]=[3;32];
    const QUOTA:[u8;32]=[4;32];
    const INITIAL:[u8;32]=[5;32];
    const ID:[u8;16]=[6;16];
    struct Nv{domain:Domain,binding:[u8;32],value:[u8;32],fail:u8,extends:usize}
    impl Nv{
        fn new(domain:Domain,binding:[u8;32])->Self{Self{domain,binding,value:INITIAL,fail:0,extends:0}}
    }
    impl WireNv for Nv{
        fn read_authenticated(&mut self)->Result<[u8;32],FsError>{Ok(self.value)}
        fn extend_once(&mut self,old:[u8;32],commitment:[u8;32])->Result<[u8;32],FsError>{
            if old!=self.value || self.fail==1{return Err(FsError::Io);}
            let mut input=[0;64];
            input[..32].copy_from_slice(&old);
            input[32..].copy_from_slice(&commitment);
            self.value=digest(&input);self.extends+=1;
            if self.fail==2{return Err(FsError::Io);}
            Ok(self.value)
        }
    }
    impl NvDigest for Nv{
        fn domain(&self)->Domain{self.domain}
        fn binding(&self)->[u8;32]{self.binding}
    }
    struct Borrowed<'a>(&'a mut MemBlockDevice);
    impl BlockDevice for Borrowed<'_>{
        fn block_count(&self)->u64{self.0.block_count()}
        fn read_block(&mut self,b:u64,out:&mut Block)->Result<(),BlockError>{self.0.read_block(b,out)}
        fn write_block(&mut self,b:u64,data:&Block)->Result<(),BlockError>{self.0.write_block(b,data)}
        fn flush(&mut self)->Result<(),BlockError>{self.0.flush()}
        fn invalidate_block(&mut self,b:u64){self.0.invalidate_block(b)}
        fn invalidate_all(&mut self){self.0.invalidate_all()}
        fn last_read_cached(&self)->bool{self.0.last_read_cached()}
    }
    fn geometry()->Geometry{Geometry::with_payload_blocks(0,128,512,1).unwrap()}
    fn reservations()->Pool{Pool{identity:[7;32],device_blocks:512,start:128,blocks:384}}
    fn entry(id:u8)->Reservation{
        Reservation{device:[id;16],binding:[id;32],key_epoch:1,layout:Layout::Pairs,
            start:128+u64::from(id-1)*6,blocks:6,floor:0}
    }
    fn policy(rev:u64,n:usize)->SharedVolumePolicy{
        SharedVolumePolicy::new(ID,rev,(2..2+n as u64).map(|ino|
            SharedVolumePolicyEntry{root_inode:ino,owner_uid:1000,limits:SharedVolumeLimits{
                logical_bytes:rev,data_blocks:1,metadata_items:8}}).collect()).unwrap()
    }
    // A mock signature oracle tests transitions, not cryptographic security.
    fn verify(record:&[u8],sig:&[u8])->bool{
        sig.len()==HYBRID_SIGNATURE_BYTES && sig[..32]==digest(record) &&
            sig[32..].iter().all(|&b|b==0)
    }
    fn signed(p:&SharedVolumePolicy)->SignedAnchor{
        let record=PolicyAnchor{volume_id:ID,revision:p.revision(),
            slot:((p.revision()-1)&1) as u8,digest:digest(&p.encode().unwrap())}.encode().unwrap();
        let mut signature=alloc::vec![0;HYBRID_SIGNATURE_BYTES];
        signature[..32].copy_from_slice(&digest(&record));
        SignedAnchor::new(record,signature).unwrap()
    }
    fn initialize_pool(disk:&mut MemBlockDevice,nv:&mut Nv,slots:&mut MemBlockDevice){
        initialize_pool_at(geometry(),disk,nv,slots);
    }
    fn initialize_pool_at(g:Geometry,disk:&mut MemBlockDevice,nv:&mut Nv,slots:&mut MemBlockDevice){
        let mut adapter=Adapter::new(Borrowed(disk),g).unwrap();
        let mut a=Allocator::new(g.data_start(),g.data_blocks()).unwrap();
        a.create_volume(1,100).unwrap();
        a.set_policy(1,Policy{limit:100,guarantee:16}).unwrap();
        adapter.initialize_empty(&a).unwrap();
        let mut slots=BlockSlots::new(slots).unwrap();
        let journal=nv_checkpoint::Journal::new(nv,&mut slots,Domain::PoolMap,MAP).unwrap();
        let mut authority=Authority::new(journal,POOL).unwrap();
        let pin=commit::authenticated::initial_pin(&authority,POOL,&a,g.payload_capacity()).unwrap();
        authority.initialize(INITIAL,digest(&pin.encode().unwrap()),pin).unwrap();
        let mut session=AuthenticatedSession::open(adapter,authority,POOL,g.data_start(),g.data_blocks()).unwrap();
        a.allocate(1,0,1,1).unwrap();
        session.apply(pin,a,&[NewBlock{volume:1,logical:0,data:&[0xa6;BLOCK_SIZE]}]).unwrap();
    }
    fn owner_count(snapshot:&soso_storage_pool::Snapshot,owner:[u8;32])->usize{
        snapshot.volumes.iter().filter(|v|v.registry.is_some_and(|t|t.owner==owner)).count()
    }
    fn locator(snapshot:&soso_storage_pool::Snapshot,owner:[u8;32])->RegistryAllocation{
        let v=snapshot.volumes.iter().find(|v|v.registry.is_some_and(|t|t.owner==owner)).unwrap();
        RegistryAllocation{pool:POOL,owner,birth:v.registry.unwrap().birth,volume:v.id,blocks:v.capacity}
    }

    #[test]
    fn encrypted_raw_relocation_preserves_root_and_recovers_location_nv_cut(){
        use crate::{encrypted_storage::{self,GenesisRequest,GenesisAuthority,Storage,pooled::relocation::{Config,Relocation,SelectedMount,retention::{Retention,RestoreOutcome}}},
            block::{DataKey,RootPin,RootCommitment,journal::RootAuthority}};
        use sosofs::layout::InodePermissions;
        struct RawRoot{request:GenesisRequest,pin:Option<RootPin>,fail:u8}
        impl RootAuthority for RawRoot{
            fn current(&mut self)->Result<RootPin,Error>{self.pin.ok_or(Error::Authentication)}
            fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
                if self.pin!=Some(old) || old.generation.checked_add(1)!=Some(next.generation){return Err(Error::Authentication);}
                if self.fail==1{return Err(Error::Authentication);}
                self.pin=Some(next);
                if self.fail==2{return Err(Error::Authentication);}
                Ok(())
            }
            fn physical_floor(&mut self,_:RootCommitment,_:u64)->Result<u64,Error>{Ok(0)}
        }
        impl GenesisAuthority for RawRoot{
            fn authorize_empty(&mut self,r:GenesisRequest)->Result<(),Error>{
                if r!=self.request || self.pin.is_some(){return Err(Error::Authentication);}Ok(())
            }
            fn genesis_floor(&mut self,_:GenesisRequest)->Result<u64,Error>{Ok(0)}
            fn initialize(&mut self,r:GenesisRequest,pin:RootPin)->Result<(),Error>{
                self.authorize_empty(r)?;self.pin=Some(pin);Ok(())
            }
        }
        fn exercise<P:soso_storage_pool::commit::authenticated::classified::EncryptedPool>(mut pool:P,cut:u8){
            let request=GenesisRequest{device:[11;16],binding:[12;32],key_epoch:1,
                layout:Layout::Pairs,physical_blocks:64};
            let key=DataKey::generate(request.device,request.binding,1).unwrap();
            let permissions=InodePermissions{uid:0,gid:0,mode:0o755};
            let mut source=MemBlockDevice::new(64);
            let mut root=RawRoot{request,pin:None,fail:0};
            encrypted_storage::provision_empty_catalog(&mut source,&mut root,&key,request,64,permissions).unwrap();
            let original_inode={
                let mut s=Storage::attach_current(&mut source,&mut root).unwrap();
                s.create_catalog_file(&mut root,&key,1,"original",permissions,1,b"encrypted",64,0).unwrap().0
            };
            let pin=root.current().unwrap();
            let source_bytes=source.data().to_vec();
            let config=Config{source:[13;32],pool:POOL,request,guarantee:64,floor:0};
            let mut location=Nv::new(Domain::VolumeLocation,[14;32]);
            let mut ls=MemBlockDevice::new(2);
            {
                let mut slots=BlockSlots::new(&mut ls).unwrap();
                let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
                let mut reloc=Relocation::new(j,config).unwrap();
                reloc.initialize_raw(INITIAL,Relocation::<Nv,BlockSlots<'_,MemBlockDevice>>::prepare_raw(config,pin).unwrap(),pin).unwrap();
            }
            location.fail=cut;
            {
                let mut slots=BlockSlots::new(&mut ls).unwrap();
                let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
                let mut reloc=Relocation::new(j,config).unwrap();
                assert!(reloc.attach_pooled(&mut pool,&mut root).is_err());
                assert!(reloc.ota_anchor(&mut pool,&mut root,&key,[15;32],pin).is_err());
                {
                    let SelectedMount::Frozen(mut dev,mut frozen)=reloc.open_selected(
                        &mut pool,Some((&mut source,config.source)),&mut root,&key).unwrap()
                        else{panic!("raw source must be frozen");};
                    assert_eq!(frozen.current().unwrap(),pin);
                    assert!(frozen.compare_exchange(pin,pin).is_err());
                    assert!(dev.write_block(0,&[0;BLOCK_SIZE]).is_err());
                    let mut storage=Storage::attach_current(&mut dev,&mut frozen).unwrap();
                    storage.verify_current(&key,64).unwrap();
                }
                assert_eq!(reloc.migrate_batched(&mut pool,&mut source,config.source,&mut root,&key,8*BLOCK_SIZE).is_ok(),cut==0);
                if cut!=0{assert!(reloc.attach_pooled(&mut pool,&mut root).is_err());}
            }
            location.fail=0;
            assert_eq!(root.current().unwrap(),pin);
            assert_eq!(source.data(),source_bytes.as_slice());
            // The ordinary pooled attach must never find migration owners.
            assert!(encrypted_storage::pooled::attach(&mut pool,&mut root,request).is_err());
            let mut slots=BlockSlots::new(&mut ls).unwrap();
            let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
            let mut reloc=Relocation::new(j,config).unwrap();
            if cut==1{
                assert!(reloc.check_raw(config.source,pin).is_ok());
                assert!(reloc.attach_pooled(&mut pool,&mut root).is_err());
                reloc.migrate_batched(&mut pool,&mut source,config.source,&mut root,&key,8*BLOCK_SIZE).unwrap();
            }
            assert!(reloc.check_raw(config.source,pin).is_err());
            let anchor=reloc.ota_anchor(&mut pool,&mut root,&key,[15;32],pin).unwrap();
            let commitment=anchor.commitment().unwrap();
            reloc.verify_ota_anchor(&mut pool,&mut root,&key,anchor,commitment).unwrap();
            let mut changed=anchor;changed.transaction=[16;32];
            assert!(reloc.verify_ota_anchor(&mut pool,&mut root,&key,changed,commitment).is_err());
            let mut changed=anchor;changed.location[0]^=1;
            assert!(reloc.verify_ota_anchor(&mut pool,&mut root,&key,changed,changed.commitment().unwrap()).is_err());
            let mut stale=pin;stale.generation+=1;
            assert!(reloc.ota_anchor(&mut pool,&mut root,&key,[15;32],stale).is_err());
            let id=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
            {
                let SelectedMount::Pooled(mut dev,mut live)=reloc.open_selected(
                    &mut pool,None::<(&mut MemBlockDevice,[u8;32])>,&mut root,&key).unwrap()
                    else{panic!("committed location must select pool");};
                let mut s=Storage::attach_current(&mut dev,&mut live).unwrap();
                let mut view=encrypted_storage::read_view::ReadView::open(&mut s,&mut live,&key,id,1,64).unwrap();
                let mut out=[0;9];
                assert_eq!(view.read("/original",0,&mut out).unwrap(),9);
                assert_eq!(&out,b"encrypted");
            }
            // Independently retained rootfs. Exercise before/after NV
            // cuts separately from the already recovered location CAS.
            let mut retain_nv=Nv::new(Domain::OtaRetention,[17;32]);
            let mut rs=MemBlockDevice::new(2);
            retain_nv.fail=cut;
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                assert_eq!(retention.capture(&mut reloc,&mut pool,&mut root,&key,INITIAL,
                    anchor,commitment,8*BLOCK_SIZE).is_ok(),cut==0);
                if cut!=0{assert!(retention.recover(&mut reloc,&mut pool,&mut root,&key).is_err());}
            }
            retain_nv.fail=0;
            let retained;
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                if cut==1{
                    retention.capture(&mut reloc,&mut pool,&mut root,&key,INITIAL,
                        anchor,commitment,8*BLOCK_SIZE).unwrap();
                }
                retained=retention.recover(&mut reloc,&mut pool,&mut root,&key).unwrap();
                assert_eq!(retained.anchor,anchor);
                assert_eq!(pool.snapshot().unwrap().volumes.iter().filter(|v|
                    v.encrypted.is_some_and(|t|t.owner==retained.allocation.owner)).count(),1);
            }
            let advanced;
            {
                let (mut dev,mut live)=reloc.attach_pooled(&mut pool,&mut root).unwrap();
                let mut s=Storage::attach_current(&mut dev,&mut live).unwrap();
                advanced=s.replace_catalog_file(&mut live,&key,original_inode,2,b"new data",64,0).unwrap();
            }
            assert_eq!(advanced.generation,pin.generation+1);
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                assert_eq!(retention.recover(&mut reloc,&mut pool,&mut root,&key).unwrap(),retained);
                let (mut dev,mut historical)=retention.open(&mut reloc,&mut pool,&mut root,&key).unwrap();
                assert_eq!(historical.current().unwrap(),pin);
                assert!(historical.compare_exchange(pin,advanced).is_err());
                assert!(dev.write_block(0,&[0;BLOCK_SIZE]).is_err());
                let mut s=Storage::attach_current(&mut dev,&mut historical).unwrap();
                let mut view=encrypted_storage::read_view::ReadView::open(&mut s,&mut historical,&key,id,1,64).unwrap();
                let mut out=[0;9];assert_eq!(view.read("/original",0,&mut out).unwrap(),9);
                assert_eq!(&out,b"encrypted");
            }
            assert_eq!(root.current().unwrap(),advanced);
            let mut receipt_nv=Nv::new(Domain::OtaRestore,[18;32]);
            let mut receipt_disk=MemBlockDevice::new(2);
            let kernel=[19;32];
            let authorized=retained.recorded_restore_commitment(config,advanced,kernel,[18;32]).unwrap();
            let before_wrong=pool.snapshot().unwrap();
            let mut wrong=authorized;wrong[0]^=1;
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                let mut receipt_slots=BlockSlots::new(&mut receipt_disk).unwrap();
                let mut receipt=nv_checkpoint::Journal::new(&mut receipt_nv,&mut receipt_slots,Domain::OtaRestore,[18;32]).unwrap();
                assert!(retention.restore_recorded(&mut reloc,&mut pool,&mut root,&key,
                    &mut receipt,INITIAL,advanced,kernel,wrong).is_err());
                assert_eq!(receipt.current_or_unused(INITIAL).unwrap(),None);
            }
            assert_eq!(root.current().unwrap(),advanced);
            assert_eq!(pool.snapshot().unwrap(),before_wrong);
            // Rejecting authorization fences both selectors; reopen
            // from the independently authenticated journals.
            drop(reloc);
            let mut slots=BlockSlots::new(&mut ls).unwrap();
            let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
            let mut reloc=Relocation::new(j,config).unwrap();
            root.fail=cut;
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                let mut receipt_slots=BlockSlots::new(&mut receipt_disk).unwrap();
                let mut receipt=nv_checkpoint::Journal::new(&mut receipt_nv,&mut receipt_slots,Domain::OtaRestore,[18;32]).unwrap();
                assert_eq!(retention.restore_recorded(&mut reloc,&mut pool,&mut root,&key,
                    &mut receipt,INITIAL,advanced,kernel,authorized).is_ok(),cut==0);
            }
            root.fail=0;
            let current=root.current().unwrap();
            assert_eq!(current.generation,advanced.generation+u64::from(cut!=1));
            if cut==1{assert_eq!(current,advanced);}
            drop(reloc);
            let mut slots=BlockSlots::new(&mut ls).unwrap();
            let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
            let mut reloc=Relocation::new(j,config).unwrap();
            {
                let (mut dev,mut live)=reloc.attach_pooled(&mut pool,&mut root).unwrap();
                let mut s=Storage::attach_current(&mut dev,&mut live).unwrap();
                let mut view=encrypted_storage::read_view::ReadView::open(&mut s,&mut live,&key,id,1,64).unwrap();
                let mut out=[0;9];
                let expected:&[u8]=if cut==1{b"new data"}else{b"encrypted"};
                assert_eq!(view.read("/original",0,&mut out).unwrap(),expected.len());
                assert_eq!(&out[..expected.len()],expected);
            }
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                assert_eq!(retention.recover(&mut reloc,&mut pool,&mut root,&key).unwrap(),retained);
                let mut receipt_slots=BlockSlots::new(&mut receipt_disk).unwrap();
                let mut receipt=nv_checkpoint::Journal::new(&mut receipt_nv,&mut receipt_slots,Domain::OtaRestore,[18;32]).unwrap();
                let result=retention.recover_recorded(&mut reloc,&mut pool,&mut root,&key,
                    &mut receipt,advanced,kernel,authorized).unwrap();
                match result{
                    RestoreOutcome::NotPublished(r)=>{
                        assert_eq!(cut,1);assert_eq!(r.predecessor,current);
                        assert_eq!(r.successor.generation,current.generation+1);
                    },
                    RestoreOutcome::Published(r)=>{
                        assert_ne!(cut,1);assert_eq!(r.successor,current);
                    },
                }
                // A receipt cannot authorize a different retained kernel
                // or a repeated restore (even if root CAS did not occur).
                assert!(retention.recover_recorded(&mut reloc,&mut pool,&mut root,&key,
                    &mut receipt,advanced,[20;32],authorized).is_err());
            }
            drop(reloc);
            let mut slots=BlockSlots::new(&mut ls).unwrap();
            let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
            let mut reloc=Relocation::new(j,config).unwrap();
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                let mut receipt_slots=BlockSlots::new(&mut receipt_disk).unwrap();
                let mut receipt=nv_checkpoint::Journal::new(&mut receipt_nv,&mut receipt_slots,Domain::OtaRestore,[18;32]).unwrap();
                assert!(retention.restore_recorded(&mut reloc,&mut pool,&mut root,&key,
                    &mut receipt,INITIAL,advanced,kernel,authorized).is_err());
                assert_eq!(root.current().unwrap(),current);
            }

            // Independently authorize retirement after all consumers
            // have been excluded by the fixture's offline policy. The
            // decision is deliberately separate from the restore receipt.
            use crate::encrypted_storage::pooled::relocation::retention::retirement;
            let decision=[25;32];
            let mut grant_nv=Nv::new(Domain::OtaRetire,[26;32]);
            let mut grant_disk=MemBlockDevice::new(2);
            let approval=retirement::prepare_grant(config,retained,[17;32],current,decision).unwrap();
            assert!(retirement::prepare_grant(config,retained,[17;32],pin,decision).is_err());
            {
                let mut slots=BlockSlots::new(&mut grant_disk).unwrap();
                let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut slots,Domain::OtaRetire,[26;32]).unwrap();
                grant.initialize(INITIAL,&approval).unwrap();
            }
            let before_retire=pool.snapshot().unwrap();
            let nv_before=retain_nv.value;
            drop(reloc);
            let mut slots=BlockSlots::new(&mut ls).unwrap();
            let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
            let mut reloc=Relocation::new(j,config).unwrap();
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                let mut gs=BlockSlots::new(&mut grant_disk).unwrap();
                let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut gs,Domain::OtaRetire,[26;32]).unwrap();
                assert!(retention.retire(&mut reloc,&mut pool,&mut root,&key,&mut grant,current,[27;32]).is_err());
            }
            assert_eq!(retain_nv.value,nv_before);
            assert_eq!(pool.snapshot().unwrap(),before_retire);
            drop(reloc);
            let mut slots=BlockSlots::new(&mut ls).unwrap();
            let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
            let mut reloc=Relocation::new(j,config).unwrap();
            retain_nv.fail=cut;
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                let mut gs=BlockSlots::new(&mut grant_disk).unwrap();
                let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut gs,Domain::OtaRetire,[26;32]).unwrap();
                assert_eq!(retention.retire(&mut reloc,&mut pool,&mut root,&key,&mut grant,current,decision).is_ok(),cut==0);
            }
            retain_nv.fail=0;
            drop(reloc);
            let mut slots=BlockSlots::new(&mut ls).unwrap();
            let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
            let mut reloc=Relocation::new(j,config).unwrap();
            let mut intent_nv=Nv::new(Domain::OtaReclaim,[28;32]);
            let mut intent_disk=MemBlockDevice::new(2);
            let intent_candidate;let intent_authorized;
            intent_nv.fail=cut;
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                let mut gs=BlockSlots::new(&mut grant_disk).unwrap();
                let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut gs,Domain::OtaRetire,[26;32]).unwrap();
                if cut==1{
                    assert_eq!(retention.recover(&mut reloc,&mut pool,&mut root,&key).unwrap(),retained);
                    retention.retire(&mut reloc,&mut pool,&mut root,&key,&mut grant,current,decision).unwrap();
                }
                let retired=retention.retired(&mut grant).unwrap();
                assert_eq!(retired.retained,retained);assert_eq!(retired.live,current);
                let before_candidate=pool.selector().unwrap();
                let candidate=retention.inspect_reclamation(&mut reloc,&mut pool,&mut root,&key,&mut grant).unwrap();
                assert_eq!(candidate.retired(),retired);
                assert_eq!(candidate.retained(),retained.allocation);
                assert_eq!(candidate.map(),before_candidate);
                assert_ne!(candidate.active().volume,candidate.retained().volume);
                assert_ne!(candidate.active().owner,candidate.retained().owner);
                assert_eq!(pool.encrypted_allocation(candidate.active().owner).unwrap(),candidate.active());
                assert_eq!(pool.selector().unwrap(),before_candidate);
                assert_eq!(retention.inspect_reclamation(&mut reloc,&mut pool,&mut root,&key,&mut grant).unwrap(),candidate);
                assert!(candidate.reclamation_commitment(config,[17;32]).is_err());
                assert!(candidate.reclamation_commitment(config,[26;32]).is_err());
                intent_candidate=candidate;
                intent_authorized=candidate.reclamation_commitment(config,[28;32]).unwrap();
                let mut is=BlockSlots::new(&mut intent_disk).unwrap();
                let mut intent=nv_checkpoint::Journal::new(&mut intent_nv,&mut is,Domain::OtaReclaim,[28;32]).unwrap();
                let recorded=retention.record_reclaim_intent(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent,
                    INITIAL,intent_authorized);
                assert_eq!(recorded.is_ok(),cut==0);
                if cut==0{
                    use soso_storage_pool::commit::authenticated::classified::PoolSelector;
                    let checkpoint=intent.current().unwrap();
                    let magic=match before_candidate{
                        PoolSelector::Canonical(_)=>b"SOSORI01",
                        PoolSelector::Primary(_)=>b"SOSORI02",
                    };
                    assert!(checkpoint.payload.starts_with(magic));
                }
                assert_eq!(pool.selector().unwrap(),before_candidate);
            }
            assert_eq!(intent_nv.value==INITIAL,cut==1);
            intent_nv.fail=0;
            drop(reloc);
            let mut slots=BlockSlots::new(&mut ls).unwrap();
            let j=nv_checkpoint::Journal::new(&mut location,&mut slots,Domain::VolumeLocation,[14;32]).unwrap();
            let mut reloc=Relocation::new(j,config).unwrap();
            {
                let mut slots=BlockSlots::new(&mut rs).unwrap();
                let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,Domain::OtaRetention,[17;32]).unwrap();
                let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                let mut gs=BlockSlots::new(&mut grant_disk).unwrap();
                let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut gs,Domain::OtaRetire,[26;32]).unwrap();
                let mut is=BlockSlots::new(&mut intent_disk).unwrap();
                let mut intent=nv_checkpoint::Journal::new(&mut intent_nv,&mut is,Domain::OtaReclaim,[28;32]).unwrap();
                if cut==1{
                    // NV still selects unused genesis: authorize only the
                    // same exact intent, never a new candidate or map.
                    intent.check_unused(INITIAL).unwrap();
                    retention.record_reclaim_intent(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent,
                        INITIAL,intent_authorized).unwrap();
                }
                let recovered=retention.recover_reclaim_intent(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent).unwrap();
                assert_eq!(recovered.candidate(),intent_candidate);
                assert_eq!(recovered.binding(),[28;32]);
                assert_eq!(retention.recover_reclaim_intent(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent).unwrap(),recovered);
                assert!(retention.open(&mut reloc,&mut pool,&mut root,&key).is_err());
            }
            assert_eq!(pool.snapshot().unwrap(),before_retire);
            assert_eq!(root.current().unwrap(),current);
            // Old physical allocation is NOT released by the tombstone.
            assert_eq!(pool.encrypted_allocation(retained.allocation.owner).unwrap(),retained.allocation);
            use soso_storage_pool::{EncryptedRole,commit::authenticated::classified::PoolSelector};
            if let PoolSelector::Primary(prior)=intent_candidate.map(){
                assert_eq!(pool.encrypted_role(intent_candidate.active()).unwrap(),EncryptedRole::Unclassified);
                assert_eq!(pool.encrypted_role(retained.allocation).unwrap(),EncryptedRole::Retention);
                assert!(pool.preview_retention_reclaim(prior,retained.allocation,intent_candidate.active()).is_err());
                assert!(pool.preview_retention_reclaim(prior,intent_candidate.active(),intent_candidate.active()).is_err());
                let released=before_retire.volumes.iter().find(|v|v.id==retained.allocation.volume)
                    .unwrap().extents.iter().map(|e|e.blocks).sum::<u64>();
                let authorized;
                let planned;
                drop(reloc);
                intent_nv.fail=cut;
                {
                    let mut ls=BlockSlots::new(&mut ls).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut location,&mut ls,Domain::VolumeLocation,[14;32]).unwrap();
                    let mut reloc=Relocation::new(j,config).unwrap();
                    let mut rs=BlockSlots::new(&mut rs).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut rs,Domain::OtaRetention,[17;32]).unwrap();
                    let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                    let mut gs=BlockSlots::new(&mut grant_disk).unwrap();
                    let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut gs,Domain::OtaRetire,[26;32]).unwrap();
                    let mut is=BlockSlots::new(&mut intent_disk).unwrap();
                    let mut intent=nv_checkpoint::Journal::new(&mut intent_nv,&mut is,Domain::OtaReclaim,[28;32]).unwrap();
                    planned=retention.preview_reclaim_publication(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent).unwrap();
                    assert_eq!(planned.released_blocks(),released);
                    assert_eq!(planned.successor().generation,prior.generation+1);
                    authorized=planned.commitment(config).unwrap();
                    assert_eq!(retention.record_reclaim_publication(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent,
                        authorized).is_ok(),cut==0);
                }
                assert_eq!(pool.selector().unwrap(),PoolSelector::Primary(prior));
                assert_eq!(pool.snapshot().unwrap(),before_retire);
                intent_nv.fail=0;
                {
                    let mut ls=BlockSlots::new(&mut ls).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut location,&mut ls,Domain::VolumeLocation,[14;32]).unwrap();
                    let mut reloc=Relocation::new(j,config).unwrap();
                    let mut rs=BlockSlots::new(&mut rs).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut rs,Domain::OtaRetention,[17;32]).unwrap();
                    let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                    let mut gs=BlockSlots::new(&mut grant_disk).unwrap();
                    let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut gs,Domain::OtaRetire,[26;32]).unwrap();
                    let mut is=BlockSlots::new(&mut intent_disk).unwrap();
                    let mut intent=nv_checkpoint::Journal::new(&mut intent_nv,&mut is,Domain::OtaReclaim,[28;32]).unwrap();
                    if cut==1{
                        assert_eq!(intent.current().unwrap().revision,1);
                        assert_eq!(retention.record_reclaim_publication(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent,
                            authorized).unwrap(),planned);
                    }
                    assert_eq!(intent.current().unwrap().revision,2);
                    assert!(intent.current().unwrap().payload.starts_with(b"SOSORP01"));
                }
                // Independent receipt NV cuts occur AFTER map publication.
                // Neither outcome permits a second deletion or root advance.
                intent_nv.fail=cut;
                {
                    let mut ls=BlockSlots::new(&mut ls).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut location,&mut ls,Domain::VolumeLocation,[14;32]).unwrap();
                    let mut reloc=Relocation::new(j,config).unwrap();
                    let mut rs=BlockSlots::new(&mut rs).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut rs,Domain::OtaRetention,[17;32]).unwrap();
                    let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                    let mut gs=BlockSlots::new(&mut grant_disk).unwrap();
                    let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut gs,Domain::OtaRetire,[26;32]).unwrap();
                    let mut is=BlockSlots::new(&mut intent_disk).unwrap();
                    let mut intent=nv_checkpoint::Journal::new(&mut intent_nv,&mut is,Domain::OtaReclaim,[28;32]).unwrap();
                    assert_eq!(retention.finish_reclaim_publication(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent).is_ok(),cut==0);
                }
                let after=pool.snapshot().unwrap();
                assert_eq!(pool.selector().unwrap(),PoolSelector::Primary(planned.successor()));
                assert!(!after.volumes.iter().any(|v|v.id==retained.allocation.volume));
                assert_eq!(pool.encrypted_allocation(intent_candidate.active().owner).unwrap(),intent_candidate.active());
                assert_eq!(root.current().unwrap(),current);
                intent_nv.fail=0;
                {
                    let mut ls=BlockSlots::new(&mut ls).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut location,&mut ls,Domain::VolumeLocation,[14;32]).unwrap();
                    let mut reloc=Relocation::new(j,config).unwrap();
                    let mut rs=BlockSlots::new(&mut rs).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut rs,Domain::OtaRetention,[17;32]).unwrap();
                    let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                    let mut gs=BlockSlots::new(&mut grant_disk).unwrap();
                    let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut gs,Domain::OtaRetire,[26;32]).unwrap();
                    let mut is=BlockSlots::new(&mut intent_disk).unwrap();
                    let mut intent=nv_checkpoint::Journal::new(&mut intent_nv,&mut is,Domain::OtaReclaim,[28;32]).unwrap();
                    assert_eq!(retention.finish_reclaim_publication(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent).unwrap(),planned);
                    assert_eq!(intent.current().unwrap().revision,3);
                    assert!(intent.current().unwrap().payload.starts_with(b"SOSORC01"));
                    assert_eq!(retention.finish_reclaim_publication(&mut reloc,&mut pool,&mut root,&key,&mut grant,&mut intent).unwrap(),planned);
                    assert!(retention.open(&mut reloc,&mut pool,&mut root,&key).is_err());
                }
                assert_eq!(pool.snapshot().unwrap(),after);
                // The durable receipt remains historical evidence even
                // after an unrelated map commit. No deletion is retried.
                pool.stage_registry([29;32],b"post-reclaim registry").unwrap();
                let later=pool.selector().unwrap();
                assert_ne!(later,PoolSelector::Primary(planned.successor()));
                {
                    let mut rs=BlockSlots::new(&mut rs).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut retain_nv,&mut rs,Domain::OtaRetention,[17;32]).unwrap();
                    let mut retention=Retention::new(j,config,anchor.transaction).unwrap();
                    let mut gs=BlockSlots::new(&mut grant_disk).unwrap();
                    let mut grant=nv_checkpoint::Journal::new(&mut grant_nv,&mut gs,Domain::OtaRetire,[26;32]).unwrap();
                    let mut is=BlockSlots::new(&mut intent_disk).unwrap();
                    let mut intent=nv_checkpoint::Journal::new(&mut intent_nv,&mut is,Domain::OtaReclaim,[28;32]).unwrap();
                    assert_eq!(retention.completed_reclaim_receipt(&mut grant,&mut intent).unwrap(),planned);
                }
                assert_eq!(pool.selector().unwrap(),later);
            }else{
                assert_eq!(pool.encrypted_role(retained.allocation).unwrap(),EncryptedRole::Unclassified);
                // Old formats remain retained, never silently acquire
                // physical-deletion authorization.
            }
            assert_eq!(source.data(),source_bytes.as_slice());
        }

        for cut in [0,1,2]{
            let mut disk=MemBlockDevice::new(512);
            let mut map=Nv::new(Domain::PoolMap,MAP);
            let mut ms=MemBlockDevice::new(2);
            // The live and retained copies need simultaneous physical guarantees.
            let g=Geometry::with_payload_blocks(0,256,512,1).unwrap();
            initialize_pool_at(g,&mut disk,&mut map,&mut ms);
            let mut map_slots=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut map_slots,Domain::PoolMap,MAP).unwrap();
            let pool=AuthenticatedSession::open(Adapter::new(Borrowed(&mut disk),g).unwrap(),
                Authority::new(j,POOL).unwrap(),POOL,g.data_start(),g.data_blocks()).unwrap();
            exercise(pool,cut);
        }
        // Repeat the same root/location/receipt cuts on SOSPDY04, where
        // restore uses the address-only admission across historical reads
        // and transient destination loans.
        use soso_storage_pool::commit::authenticated::dynamic::{self,Dynamic};
        for cut in [0,1,2]{
            let device=[22;32];let owner=[23;32];
            let mut disk=MemBlockDevice::new(512);
            let mut map=Nv::new(Domain::DynamicPool,owner);
            let mut ms=MemBlockDevice::new(2);
            let a=Allocator::new(0,512).unwrap();
            {
                let mut slots=BlockSlots::new(&mut ms).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,owner).unwrap();
                let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,512).unwrap();
                let pin=dynamic::initial_pin(&auth,device,POOL,&a).unwrap();
                auth.initialize_on_device(&mut disk,INITIAL,digest(&pin.encode().unwrap()),pin,&a).unwrap();
            }
            let mut slots=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,512).unwrap();
            let pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,512).unwrap();
            exercise(pool,cut);
        }
        // Repeat the full independently anchored catalog, relocation,
        // retention, restore, retirement and intent sequence on the
        // new selected primary format, with an exclusive physical lease.
        use soso_storage_pool::{device::lease::DeviceLease,
            commit::authenticated::{classified::{RegistryPool,PoolSelector},dynamic::primary::Primary}};
        for cut in [0,1,2]{
            const START:u64=2;const BLOCKS:u64=512;const PAGES:u64=514;
            let device=[22;32];let owner=[23;32];
            let mut disk=MemBlockDevice::new(PAGES);
            let mut map=Nv::new(Domain::DynamicPool,owner);
            let a=Allocator::new(START,BLOCKS).unwrap();
            let selected;
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (mut region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut s,Domain::DynamicPool,owner).unwrap();
                let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let pin=dynamic::initial_pin(&auth,device,POOL,&a).unwrap();
                auth.initialize_on_device(&mut region,INITIAL,digest(&pin.encode().unwrap()),pin,&a).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                let preview=pool.preview_primary_migration().unwrap();
                selected=pool.migrate_primary(digest(&preview.encode().unwrap())).unwrap();
            }
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                assert_eq!(RegistryPool::selector(&pool).unwrap(),PoolSelector::Primary(selected));
                assert!(RegistryPool::pin(&pool).is_err());
                exercise(pool,cut);
            }
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                assert!(pool.pin().unwrap().generation>selected.generation);
                assert_eq!(pool.pin().unwrap().migration,selected.migration);
                pool.audit().unwrap();
            }
        }
    }

    // Simulate a torn write and ambiguous flush; all earlier successful
    // writes are durable in this model. Never retry I/O in the session.
    struct DynamicCut<'a>{disk:&'a mut MemBlockDevice,step:usize,cut:usize}
    impl BlockDevice for DynamicCut<'_>{
        fn block_count(&self)->u64{self.disk.block_count()}
        fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{self.disk.read_block(n,out)}
        fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{
            self.step+=1;
            if self.step==self.cut{
                let mut torn=[0;BLOCK_SIZE];self.disk.read_block(n,&mut torn)?;
                torn[..BLOCK_SIZE/2].copy_from_slice(&bytes[..BLOCK_SIZE/2]);
                self.disk.write_block(n,&torn)?;return Err(BlockError::Io);
            }
            self.disk.write_block(n,bytes)
        }
        fn flush(&mut self)->Result<(),BlockError>{
            self.step+=1;self.disk.flush()?;
            if self.step==self.cut{return Err(BlockError::Io);}Ok(())
        }
    }

    #[test]
    fn dynamic_pool_fragmented_base_and_authenticated_delta_replay(){
        use soso_storage_pool::commit::authenticated::dynamic::{self,Dynamic};
        let device=[10;32];let owner=[11;32];
        let mut disk=MemBlockDevice::new(360);
        let mut nv=Nv::new(Domain::DynamicPool,owner);
        let mut slots=MemBlockDevice::new(2);
        let mut base=Allocator::new(0,360).unwrap();
        base.create_volume(1,360).unwrap();
        // Many unchanged volumes make a delta materially smaller than
        // a full image. Start with one-page genesis for fragmentation.
        let first;
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,360).unwrap();
            first=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
            auth.initialize_on_device(&mut disk,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
        }
        let fragmented;
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,360).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,360).unwrap();
            let mut a=Allocator::restore(0,360,&pool.snapshot().unwrap()).unwrap();
            for n in 0..359{a.allocate(1,n,1,1).unwrap();}
            for n in (1..359).step_by(2){a.release_range(1,n,1).unwrap();}
            fragmented=pool.publish(first,a,&[NewBlock{volume:1,logical:0,data:&[0x41;BLOCK_SIZE]}]).unwrap();
            let snapshot=pool.snapshot().unwrap();
            let bank=snapshot.volumes.iter().find(|v|v.id==fragmented.bank_volume).unwrap();
            assert!(bank.extents.len()>1);
            assert_eq!(fragmented.bank_blocks,2);
            assert_ne!(bank.extents[0].physical+bank.extents[0].blocks,bank.extents[1].physical);
        }
        let prefix=disk.data().to_vec();
        let delta;
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,360).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,360).unwrap();
            let old=pool.snapshot().unwrap();
            let mut a=Allocator::restore(0,360,&old).unwrap();
            a.create_volume(3,8).unwrap();
            delta=pool.publish(fragmented,a,&[]).unwrap();
            assert_eq!(delta.bank_volume,fragmented.bank_volume);
            assert_eq!(delta.bank_blocks,fragmented.bank_blocks+1);
            let snapshot=pool.snapshot().unwrap();
            let before=old.volumes.iter().find(|v|v.id==fragmented.bank_volume).unwrap();
            let after=snapshot.volumes.iter().find(|v|v.id==delta.bank_volume).unwrap();
            assert_eq!(&after.extents[..before.extents.len()],before.extents.as_slice());
        }
        // Old fragmented base is still required by the selected delta.
        let mut address=fragmented.bank_start;
        for _ in 0..fragmented.bank_blocks{
            let off=address as usize*BLOCK_SIZE;
            assert_eq!(&disk.data()[off..off+BLOCK_SIZE],&prefix[off..off+BLOCK_SIZE]);
            address=u64::from_le_bytes(prefix[off..off+8].try_into().unwrap());
        }
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,360).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,360).unwrap();
            assert_eq!(pool.pin().unwrap(),delta);
            let mut out=[0;BLOCK_SIZE];pool.read(1,0,&mut out).unwrap();
            assert_eq!(out,[0x41;BLOCK_SIZE]);
            let mut a=Allocator::restore(0,360,&pool.snapshot().unwrap()).unwrap();
            a.release_range(1,0,360).unwrap();
            let compact=pool.publish(delta,a,&[]).unwrap();
            assert_eq!(compact.bank_blocks,1);
        }
        // After compaction, the old chain no longer participates in
        // recovery; corruption there cannot force a rollback.
        disk.data_mut()[fragmented.bank_start as usize*BLOCK_SIZE]^=1;
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,360).unwrap();
            let pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,360).unwrap();
            assert_eq!(pool.pin().unwrap().map.generation,delta.map.generation+1);
        }
    }

    #[test]
    fn dynamic_pool_append_reauthenticates_retained_prefix_before_nv(){
        use soso_storage_pool::commit::authenticated::dynamic::{self,Dynamic};
        // Corrupt a retained base page only AFTER successful pool open,
        // when the first shadow data write occurs. Readback of the new
        // delta alone would miss this; full retained-page auth must fail.
        struct Damage<'a>{disk:&'a mut MemBlockDevice,target:u64,done:bool}
        impl BlockDevice for Damage<'_>{
            fn block_count(&self)->u64{self.disk.block_count()}
            fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),BlockError>{self.disk.read_block(n,out)}
            fn write_block(&mut self,n:u64,bytes:&Block)->Result<(),BlockError>{
                if !self.done{
                    assert_ne!(n,self.target);
                    self.disk.data_mut()[self.target as usize*BLOCK_SIZE]^=1;
                    self.done=true;
                }
                self.disk.write_block(n,bytes)
            }
            fn flush(&mut self)->Result<(),BlockError>{self.disk.flush()}
        }
        let device=[10;32];let owner=[11;32];
        let mut disk=MemBlockDevice::new(64);
        let mut nv=Nv::new(Domain::DynamicPool,owner);
        let mut slots=MemBlockDevice::new(2);
        let mut base=Allocator::new(0,64).unwrap();
        for id in 1..=240{base.create_volume(id,64).unwrap();}
        let first;
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
            first=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
            auth.initialize_on_device(&mut disk,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
        }
        let before=nv.value;
        let retained=disk.data()[first.bank_start as usize*BLOCK_SIZE..(first.bank_start as usize+1)*BLOCK_SIZE].to_vec();
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
            let mut pool=Dynamic::open(Damage{disk:&mut disk,target:first.bank_start,done:false},
                auth,device,POOL,0,64).unwrap();
            let mut a=Allocator::restore(0,64,&pool.snapshot().unwrap()).unwrap();
            a.allocate(1,0,1,1).unwrap();
            assert!(pool.publish(first,a,&[NewBlock{volume:1,logical:0,data:&[0x42;BLOCK_SIZE]}]).is_err());
            assert!(pool.pin().is_err());
        }
        assert_eq!(nv.value,before);
        let off=first.bank_start as usize*BLOCK_SIZE;
        disk.data_mut()[off..off+BLOCK_SIZE].copy_from_slice(&retained);
        let mut s=BlockSlots::new(&mut slots).unwrap();
        let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
        let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
        let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,64).unwrap();
        assert_eq!(pool.pin().unwrap(),first);
        let mut out=[0xff;BLOCK_SIZE];pool.read(1,0,&mut out).unwrap();
        assert_eq!(out,[0;BLOCK_SIZE]);
    }

    #[test]
    fn dynamic_pool_delta_write_flush_and_nv_cuts_preserve_selected_prefix(){
        use soso_storage_pool::commit::authenticated::dynamic::{self,Dynamic};
        let device=[10;32];let owner=[11;32];
        // Data write, data flush, delta write, delta flush, then NV
        // before/after extend. One successful control, six failures.
        for cut in 0..=6{
            let mut disk=MemBlockDevice::new(64);
            let mut nv=Nv::new(Domain::DynamicPool,owner);
            let mut slots=MemBlockDevice::new(2);
            let mut base=Allocator::new(0,64).unwrap();
            for id in 1..=240{base.create_volume(id,64).unwrap();}
            let first;
            {
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
                let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
                first=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
                auth.initialize_on_device(&mut disk,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
            }
            let old=disk.data().to_vec();
            nv.fail=if cut>=5{(cut-4) as u8}else{0};
            {
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
                let mut pool=Dynamic::open(DynamicCut{disk:&mut disk,step:0,cut},auth,device,POOL,0,64).unwrap();
                let mut a=Allocator::restore(0,64,&pool.snapshot().unwrap()).unwrap();
                a.allocate(1,0,1,1).unwrap();
                assert_eq!(pool.publish(first,a,&[NewBlock{volume:1,logical:0,data:&[0x42;BLOCK_SIZE]}]).is_ok(),cut==0);
                if cut!=0{assert!(pool.pin().is_err());}
            }
            let mut address=first.bank_start;
            for _ in 0..first.bank_blocks{
                let off=address as usize*BLOCK_SIZE;
                assert_eq!(&disk.data()[off..off+BLOCK_SIZE],&old[off..off+BLOCK_SIZE]);
                address=u64::from_le_bytes(old[off..off+8].try_into().unwrap());
            }
            nv.fail=0;
            let committed=cut==0 || cut==6;
            let selected;
            {
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
                let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,64).unwrap();
                selected=pool.pin().unwrap();
                assert_eq!(selected.map.generation,first.map.generation+u64::from(committed));
                assert_eq!(selected.bank_blocks,first.bank_blocks+u64::from(committed));
                let mut out=[0;BLOCK_SIZE];pool.read(1,0,&mut out).unwrap();
                assert_eq!(out,[if committed{0x42}else{0};BLOCK_SIZE]);
            }
            // Corrupt an authenticated pointer before replay. No fallback
            // to a lower generation or scanning for another bank.
            let off=selected.bank_start as usize*BLOCK_SIZE;
            disk.data_mut()[off]^=1;
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
            assert!(Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,64).is_err());
        }
    }

    #[test]
    fn legacy_retention_role_migration_recovers_exact_map_and_receipt_cuts(){
        use crate::{encrypted_storage::{self,GenesisRequest,GenesisAuthority,Storage,
            pooled::relocation::{Config,Relocation,retention::Retention}},
            block::{DataKey,RootPin,RootCommitment,journal::RootAuthority}};
        use soso_storage_pool::{EncryptedRole,device::lease::DeviceLease,
            commit::authenticated::{classified::{RegistryPool,EncryptedPool},
                dynamic::{self,Dynamic,primary::Primary}}};
        use sosofs::layout::InodePermissions;
        const START:u64=2;const BLOCKS:u64=512;const PAGES:u64=514;
        const DEVICE:[u8;32]=[61;32];const MAP_OWNER:[u8;32]=[62;32];
        struct Root{request:GenesisRequest,pin:Option<RootPin>}
        impl RootAuthority for Root{
            fn current(&mut self)->Result<RootPin,Error>{self.pin.ok_or(Error::Authentication)}
            fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
                if self.pin!=Some(old) || old.generation.checked_add(1)!=Some(next.generation){
                    return Err(Error::Authentication);
                }
                self.pin=Some(next);Ok(())
            }
            fn physical_floor(&mut self,_:RootCommitment,_:u64)->Result<u64,Error>{Ok(0)}
        }
        impl GenesisAuthority for Root{
            fn authorize_empty(&mut self,r:GenesisRequest)->Result<(),Error>{
                if r!=self.request || self.pin.is_some(){return Err(Error::Authentication);}Ok(())
            }
            fn genesis_floor(&mut self,_:GenesisRequest)->Result<u64,Error>{Ok(0)}
            fn initialize(&mut self,r:GenesisRequest,p:RootPin)->Result<(),Error>{
                self.authorize_empty(r)?;self.pin=Some(p);Ok(())
            }
        }
        macro_rules! open{
            ($nv:ident,$disk:ident,$slots:ident,$journal:ident,$domain:ident,$id:expr)=>{
                let mut $slots=BlockSlots::new(&mut $disk).unwrap();
                let mut $journal=nv_checkpoint::Journal::new(&mut $nv,&mut $slots,Domain::$domain,[$id;32]).unwrap();
            }
        }
        let request=GenesisRequest{device:[11;16],binding:[12;32],key_epoch:1,
            layout:Layout::Pairs,physical_blocks:64};
        let config=Config{source:[13;32],pool:POOL,request,guarantee:64,floor:0};
        let transaction=[15;32];
        let key=DataKey::generate(request.device,request.binding,1).unwrap();
        let permissions=InodePermissions{uid:0,gid:0,mode:0o755};
        let mut raw=MemBlockDevice::new(64);
        let mut root=Root{request,pin:None};
        encrypted_storage::provision_empty_catalog(&mut raw,&mut root,&key,request,64,permissions).unwrap();
        let inode={
            let mut s=Storage::attach_current(&mut raw,&mut root).unwrap();
            s.create_catalog_file(&mut root,&key,1,"original",permissions,1,b"old root",64,0).unwrap().0
        };
        let old_root=root.current().unwrap();
        let mut disk=MemBlockDevice::new(PAGES);
        let mut map=Nv::new(Domain::DynamicPool,MAP_OWNER);
        let mut location_nv=Nv::new(Domain::VolumeLocation,[14;32]);
        let mut retention_nv=Nv::new(Domain::OtaRetention,[17;32]);
        let mut role_nv=Nv::new(Domain::OtaRetentionRole,[18;32]);
        let mut grant_nv=Nv::new(Domain::OtaRetire,[19;32]);
        let mut reclaim_nv=Nv::new(Domain::OtaReclaim,[20;32]);
        let mut gd=MemBlockDevice::new(2);let mut qd=MemBlockDevice::new(2);
        let mut ld=MemBlockDevice::new(2);let mut td=MemBlockDevice::new(2);
        let mut rd=MemBlockDevice::new(2);
        let retained;
        let live;
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (mut region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut ms=extra.into_iter().next().unwrap();let mut slots=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,MAP_OWNER).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,DEVICE,POOL,START,BLOCKS).unwrap();
            let a=Allocator::new(START,BLOCKS).unwrap();
            let first=dynamic::initial_pin(&auth,DEVICE,POOL,&a).unwrap();
            auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&a).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,DEVICE,POOL,PAGES,START,BLOCKS).unwrap();
            open!(location_nv,ld,ls,location,VolumeLocation,14);
            let mut reloc=Relocation::new(location,config).unwrap();
            reloc.initialize_raw(INITIAL,Relocation::<Nv,BlockSlots<'_,MemBlockDevice>>::prepare_raw(config,old_root).unwrap(),old_root).unwrap();
            reloc.migrate_batched(&mut pool,&mut raw,config.source,&mut root,&key,8*BLOCK_SIZE).unwrap();
            open!(retention_nv,td,ts,retention_j,OtaRetention,17);
            let mut retention=Retention::new(retention_j,config,transaction).unwrap();
            let anchor=reloc.ota_anchor(&mut pool,&mut root,&key,transaction,old_root).unwrap();
            retained=retention.capture(&mut reloc,&mut pool,&mut root,&key,INITIAL,
                anchor,anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap();
            assert_eq!(pool.encrypted_role(retained.allocation).unwrap(),EncryptedRole::Unclassified);
            {
                let (mut device,mut authority)=reloc.attach_pooled(&mut pool,&mut root).unwrap();
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                live=storage.replace_catalog_file(&mut authority,&key,inode,2,b"new root",64,0).unwrap();
            }
            let preview=pool.preview_primary_migration().unwrap();
            pool.migrate_primary(digest(&preview.encode().unwrap())).unwrap();
        }
        let before;
        let plan;
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut ms=extra.into_iter().next().unwrap();let mut slots=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,MAP_OWNER).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,DEVICE,POOL,START,BLOCKS).unwrap();
            let mut pool=Primary::open_leased(region,auth,DEVICE,POOL,PAGES,START,BLOCKS).unwrap();
            before=pool.snapshot().unwrap();
            assert_eq!(pool.encrypted_role(retained.allocation).unwrap(),EncryptedRole::Unclassified);
            assert!(pool.preview_legacy_retention_role(pool.pin().unwrap(),retained.allocation,retained.allocation).is_err());
            // Ordinary candidates cannot promote arbitrary classified IDs.
            let mut changed=before.clone();
            changed.volumes.iter_mut().find(|v|v.id==retained.allocation.volume)
                .unwrap().encrypted.as_mut().unwrap().role=EncryptedRole::Retention;
            let candidate=Allocator::restore(START,BLOCKS,&changed).unwrap();
            assert!(pool.publish(pool.pin().unwrap(),candidate,&[]).is_err());
            open!(location_nv,ld,ls,location,VolumeLocation,14);
            let mut reloc=Relocation::new(location,config).unwrap();
            open!(retention_nv,td,ts,retention_j,OtaRetention,17);
            let mut retention=Retention::new(retention_j,config,transaction).unwrap();
            plan=retention.preview_legacy_role(&mut reloc,&mut pool,&mut root,&key,[18;32]).unwrap();
            assert_eq!(plan.historical(),retained);
            assert_eq!(plan.live(),live);
            assert_eq!(plan.predecessor().extents,plan.successor().extents);
            assert_eq!(pool.snapshot().unwrap(),before);
            open!(role_nv,rd,rs,role,OtaRetentionRole,18);
            assert_eq!(retention.record_legacy_role(&mut reloc,&mut pool,&mut root,&key,&mut role,
                INITIAL,plan.commitment(config).unwrap()).unwrap(),plan);
        }
        let baseline=disk.data().to_vec();let map_before=map.value;
        let journal_before=rd.data().to_vec();let role_before=role_nv.value;
        let retention_before=retention_nv.value;
        let retention_bytes=td.data().to_vec();
        let location_before=location_nv.value;
        for (physical_cut,map_cut,receipt_cut) in [(0usize,0u8,0u8),(1,0,0),(2,0,0),
            (0,1,0),(0,2,0),(0,0,1),(0,0,2)]{
            disk.data_mut().copy_from_slice(&baseline);map.value=map_before;map.fail=map_cut;
            rd.data_mut().copy_from_slice(&journal_before);role_nv.value=role_before;role_nv.fail=receipt_cut;
            {
                let mut device=DynamicCut{disk:&mut disk,step:0,cut:physical_cut};
                let mut lease=DeviceLease::new(&mut device,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut ms=extra.into_iter().next().unwrap();let mut slots=BlockSlots::new(&mut ms).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,MAP_OWNER).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,DEVICE,POOL,START,BLOCKS).unwrap();
                let mut pool=Primary::open_leased(region,auth,DEVICE,POOL,PAGES,START,BLOCKS).unwrap();
                open!(location_nv,ld,ls,location,VolumeLocation,14);
                let mut reloc=Relocation::new(location,config).unwrap();
                open!(retention_nv,td,ts,retention_j,OtaRetention,17);
                let mut retention=Retention::new(retention_j,config,transaction).unwrap();
                open!(role_nv,rd,rs,role,OtaRetentionRole,18);
                assert_eq!(retention.finish_legacy_role(&mut reloc,&mut pool,&mut root,&key,&mut role).is_ok(),
                    physical_cut==0 && map_cut==0 && receipt_cut==0);
            }
            map.fail=0;role_nv.fail=0;
            let advanced=physical_cut==0 && map_cut!=1;
            // All predecessor extents, including metadata, remain intact
            // until the exact map CAS; role migration writes no payload.
            for v in &before.volumes{
                for e in &v.extents{
                    let start=e.physical as usize*BLOCK_SIZE;
                    let end=(e.physical+e.blocks) as usize*BLOCK_SIZE;
                    assert_eq!(&disk.data()[start..end],&baseline[start..end]);
                }
            }
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut ms=extra.into_iter().next().unwrap();let mut slots=BlockSlots::new(&mut ms).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,MAP_OWNER).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,DEVICE,POOL,START,BLOCKS).unwrap();
                let mut pool=Primary::open_leased(region,auth,DEVICE,POOL,PAGES,START,BLOCKS).unwrap();
                assert_eq!(pool.pin().unwrap(),if advanced{plan.successor()}else{plan.predecessor()});
                open!(location_nv,ld,ls,location,VolumeLocation,14);
                let mut reloc=Relocation::new(location,config).unwrap();
                open!(retention_nv,td,ts,retention_j,OtaRetention,17);
                let mut retention=Retention::new(retention_j,config,transaction).unwrap();
                open!(role_nv,rd,rs,role,OtaRetentionRole,18);
                // The selected role intent blocks writable mount even
                // if the map CAS has already made the typed tag visible.
                if role.current().unwrap().revision==1{
                    open!(grant_nv,gd,gs,grant,OtaRetire,19);
                    open!(reclaim_nv,qd,qs,reclaim,OtaReclaim,20);
                    assert!(retention.open_primary_role_guarded(&mut reloc,&mut pool,&mut root,&key,
                        &mut grant,INITIAL,&mut reclaim,INITIAL,&mut role,INITIAL).is_err());
                    // Reopen fenced retention/relocation before recovery.
                    drop(retention);drop(reloc);
                    open!(location_nv,ld,ls,location,VolumeLocation,14);
                    let mut reopened_reloc=Relocation::new(location,config).unwrap();
                    open!(retention_nv,td,ts,retention_j,OtaRetention,17);
                    let mut reopened_retention=Retention::new(retention_j,config,transaction).unwrap();
                    assert_eq!(reopened_retention.finish_legacy_role(
                        &mut reopened_reloc,&mut pool,&mut root,&key,&mut role).unwrap(),plan);
                }else{
                    drop(retention);drop(reloc);
                }
                open!(location_nv,ld,ls,location,VolumeLocation,14);
                let mut reloc=Relocation::new(location,config).unwrap();
                open!(retention_nv,td,ts,retention_j,OtaRetention,17);
                let mut retention=Retention::new(retention_j,config,transaction).unwrap();
                for _ in 0..2{
                    assert_eq!(retention.finish_legacy_role(&mut reloc,&mut pool,&mut root,&key,&mut role).unwrap(),plan);
                }
                assert_eq!(role.current().unwrap().revision,2);
                assert_eq!(pool.pin().unwrap(),plan.successor());
                assert_eq!(pool.encrypted_role(retained.allocation).unwrap(),EncryptedRole::Retention);
                assert_eq!(root.current().unwrap(),live);
                assert_eq!(retention.recover(&mut reloc,&mut pool,&mut root,&key).unwrap(),retained);
                let after=pool.snapshot().unwrap();
                for v in before.volumes.iter().filter(|v|v.id!=plan.predecessor().metadata_volume){
                    let mut expected=v.clone();
                    if v.id==retained.allocation.volume{expected.encrypted.as_mut().unwrap().role=EncryptedRole::Retention;}
                    assert_eq!(after.volumes.iter().find(|w|w.id==v.id),Some(&expected));
                }
                {
                    let (mut dev,mut hist)=retention.open(&mut reloc,&mut pool,&mut root,&key).unwrap();
                    let mut s=Storage::attach_current(&mut dev,&mut hist).unwrap();
                    let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                    let mut view=encrypted_storage::read_view::ReadView::open(&mut s,&mut hist,&key,identity,1,64).unwrap();
                    let mut out=[0;8];assert_eq!(view.read("/original",0,&mut out).unwrap(),8);
                    assert_eq!(&out,b"old root");
                }
                {
                    open!(grant_nv,gd,gs,grant,OtaRetire,19);
                    open!(reclaim_nv,qd,qs,reclaim,OtaReclaim,20);
                    let (mut dev,mut authority)=retention.open_primary_role_guarded(
                        &mut reloc,&mut pool,&mut root,&key,&mut grant,INITIAL,
                        &mut reclaim,INITIAL,&mut role,INITIAL).unwrap();
                    assert_eq!(authority.current().unwrap(),live);
                    let mut storage=Storage::attach_current(&mut dev,&mut authority).unwrap();
                    let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                    let mut view=encrypted_storage::read_view::ReadView::open(
                        &mut storage,&mut authority,&key,identity,1,64).unwrap();
                    let mut out=[0;8];assert_eq!(view.read("/original",0,&mut out).unwrap(),8);
                    assert_eq!(&out,b"new root");
                }
            }
            assert_eq!(retention_nv.value,retention_before);
            assert_eq!(td.data(),retention_bytes.as_slice());
            assert_eq!(location_nv.value,location_before);
        }
    }

    #[test]
    fn primary_index_retention_role_and_reclaim_map_cuts(){
        use soso_storage_pool::{EncryptedRole,device::lease::DeviceLease,
            commit::authenticated::dynamic::{self,Dynamic,primary::Primary}};
        const START:u64=2;const BLOCKS:u64=128;const PAGES:u64=130;
        let device=[71;32];let owner=[72;32];
        let mut disk=MemBlockDevice::new(PAGES);let mut map=Nv::new(Domain::DynamicPool,owner);
        let (live,retained,old,successor,released,before);
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (mut region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut ms=extra.into_iter().next().unwrap();let mut slots=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,owner).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let a=Allocator::new(START,BLOCKS).unwrap();
            let first=dynamic::initial_pin(&auth,device,POOL,&a).unwrap();
            auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&a).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            let preview=pool.preview_primary_migration().unwrap();
            pool.migrate_primary(digest(&preview.encode().unwrap())).unwrap();
        }
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut ms=extra.into_iter().next().unwrap();let mut slots=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            live=pool.create_encrypted([73;32],32,8,0).unwrap();
            retained=pool.create_retained([74;32],32,8,0).unwrap();
            assert!(pool.create_retained(live.owner,32,8,0).is_err());
            pool.borrow_encrypted(live).unwrap().write_block(0,&[7;BLOCK_SIZE]).unwrap();
            pool.borrow_encrypted(retained).unwrap().write_block_batch(&[(0,&[8;BLOCK_SIZE]),(2,&[9;BLOCK_SIZE])]).unwrap();
            old=pool.pin().unwrap();before=pool.snapshot().unwrap();
            assert!(pool.verify_reclaim_context(old,&[owner]).is_err());
            assert!(pool.verify_reclaim_context(old,&[[75;32],[75;32]]).is_err());
            assert!(pool.verify_reclaim_context(old,&[[0;32]]).is_err());
            pool.verify_reclaim_context(old,&[[75;32],[76;32]]).unwrap();
            let a=Allocator::restore(START,BLOCKS,&before).unwrap();
            assert!(soso_storage_pool::image::encode(&a,old.generation).is_err());
            assert!(pool.preview_retention_reclaim(old,retained,live).is_err());
            assert!(pool.preview_retention_reclaim(old,live,live).is_err());
            let mut wrong=retained;wrong.birth+=1;
            assert!(pool.preview_retention_reclaim(old,live,wrong).is_err());
            (successor,released)=pool.preview_retention_reclaim(old,live,retained).unwrap();
            assert_eq!(released,2);
            assert!(pool.publish_retention_reclaim(old,live,retained,successor,released+1).is_err());
            assert_eq!(pool.pin().unwrap(),old);assert_eq!(pool.snapshot().unwrap(),before);
        }
        let baseline=disk.data().to_vec();let old_nv=map.value;
        for (physical_cut,nv_cut) in [(0usize,0u8),(1,0),(2,0),(3,0),(0,1),(0,2)]{
            disk.data_mut().copy_from_slice(&baseline);map.value=old_nv;map.fail=nv_cut;
            {
                let mut dev=DynamicCut{disk:&mut disk,step:0,cut:physical_cut};
                let mut lease=DeviceLease::new(&mut dev,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut ms=extra.into_iter().next().unwrap();let mut slots=BlockSlots::new(&mut ms).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                assert_eq!(pool.encrypted_role(live).unwrap(),EncryptedRole::Unclassified);
                assert_eq!(pool.encrypted_role(retained).unwrap(),EncryptedRole::Retention);
                assert_eq!(pool.preview_retention_reclaim(old,live,retained).unwrap(),(successor,released));
                let r=pool.publish_retention_reclaim(old,live,retained,successor,released);
                assert_eq!(r.is_ok(),physical_cut==0 && nv_cut==0);
            }
            map.fail=0;
            let committed=physical_cut==0 && nv_cut!=1;
            // Reclaim must not overwrite any selected old physical block,
            // even those whose ownership is removed by the new selector.
            for v in &before.volumes{
                for e in &v.extents{
                    let a=e.physical as usize*BLOCK_SIZE;let b=(e.physical+e.blocks) as usize*BLOCK_SIZE;
                    assert_eq!(&disk.data()[a..b],&baseline[a..b]);
                }
            }
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut ms=extra.into_iter().next().unwrap();let mut slots=BlockSlots::new(&mut ms).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut slots,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                assert_eq!(pool.pin().unwrap(),if committed{successor}else{old});pool.audit().unwrap();
                let mut out=[0;BLOCK_SIZE];
                pool.borrow_encrypted(live).unwrap().read_block(0,&mut out).unwrap();assert_eq!(out,[7;BLOCK_SIZE]);
                if committed{
                    assert!(pool.borrow_encrypted(retained).is_err());
                    assert!(pool.preview_retention_reclaim(successor,live,retained).is_err());
                    let snapshot=pool.snapshot().unwrap();
                    assert!(!snapshot.volumes.iter().any(|v|v.id==retained.volume));
                    let a=Allocator::restore(START,BLOCKS,&snapshot).unwrap();
                    let b=Allocator::restore(START,BLOCKS,&before).unwrap();
                    // This fixture has one policy and one extent page
                    // before and after; physical free grows by payload.
                    assert_eq!(a.free_blocks(),b.free_blocks()+released);
                }else{
                    assert_eq!(pool.snapshot().unwrap(),before);
                    pool.borrow_encrypted(retained).unwrap().read_block(2,&mut out).unwrap();assert_eq!(out,[9;BLOCK_SIZE]);
                }
            }
        }
    }

    #[test]
    fn primary_index_incremental_publication_and_power_cuts(){
        use soso_storage_pool::{device::lease::DeviceLease,commit::{CommitError,authenticated::dynamic::{
            self,Dynamic,primary::Primary
        }}};
        const START:u64=4;const BLOCKS:u64=512;const PAGES:u64=520;
        let device=[51;32];let binding=[52;32];
        let mut disk=MemBlockDevice::new(PAGES);let mut nv=Nv::new(Domain::DynamicPool,binding);
        disk.data_mut()[2*BLOCK_SIZE..4*BLOCK_SIZE].fill(0xa5);
        disk.data_mut()[516*BLOCK_SIZE..].fill(0x5a);
        let mut base=Allocator::new(START,BLOCKS).unwrap();
        for id in 1..=48{base.create_volume(id,512).unwrap();}
        let old;
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (mut region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let first=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
            auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            let mut a=Allocator::restore(START,BLOCKS,&pool.snapshot().unwrap()).unwrap();
            for i in 0..130u64{a.allocate(1,i*2,1,1).unwrap();}
            pool.publish(first,a,&[NewBlock{volume:1,logical:0,data:&[7;BLOCK_SIZE]}]).unwrap();
            let preview=pool.preview_primary_migration().unwrap();
            old=pool.migrate_primary(digest(&preview.encode().unwrap())).unwrap();
        }
        let baseline=disk.data().to_vec();let before_nv=nv.value;
        let old_snapshot;
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            old_snapshot=pool.snapshot().unwrap();
        }
        for (io_cut,nv_cut) in [(0usize,0u8),(1,0),(3,0),(5,0),(6,0),(7,0),(0,1),(0,2)]{
            disk.data_mut().copy_from_slice(&baseline);nv.value=before_nv;nv.fail=nv_cut;
            {
                let mut physical=DynamicCut{disk:&mut disk,step:0,cut:io_cut};
                let mut lease=DeviceLease::new(&mut physical,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                let mut a=Allocator::restore(START,BLOCKS,&pool.snapshot().unwrap()).unwrap();
                a.allocate(1,260,1,1).unwrap();a.allocate(1,262,1,1).unwrap();
                let result=pool.publish(old,a,&[NewBlock{volume:1,logical:260,data:&[8;BLOCK_SIZE]},
                    NewBlock{volume:1,logical:262,data:&[9;BLOCK_SIZE]}]);
                assert_eq!(result.is_ok(),io_cut==0 && nv_cut==0);
                if result.is_err(){assert_eq!(pool.pin(),Err(CommitError::Poisoned));}
            }
            nv.fail=0;
            let committed=io_cut==0 && nv_cut!=1;
            assert_eq!(nv.value!=before_nv,committed);
            for v in &old_snapshot.volumes{
                for e in &v.extents{
                    let from=e.physical as usize*BLOCK_SIZE;
                    let to=(e.physical+e.blocks) as usize*BLOCK_SIZE;
                    assert_eq!(&disk.data()[from..to],&baseline[from..to]);
                }
            }
            if committed{
                // Two data pages and two changed index pages. Neither
                // the other leaf nor the policy chain needs rewriting.
                let changed=baseline[START as usize*BLOCK_SIZE..(START+BLOCKS) as usize*BLOCK_SIZE]
                    .chunks_exact(BLOCK_SIZE).zip(disk.data()[START as usize*BLOCK_SIZE..(START+BLOCKS) as usize*BLOCK_SIZE]
                        .chunks_exact(BLOCK_SIZE)).filter(|(a,b)|a!=b).count();
                assert_eq!(changed,4);
            }
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                let selected=pool.pin().unwrap();pool.audit().unwrap();
                assert_eq!(selected.generation,old.generation+u64::from(committed));
                assert_eq!(selected.policy_address,old.policy_address);
                assert_eq!(selected.policy_digest,old.policy_digest);
                let mut out=[0;BLOCK_SIZE];pool.read(1,0,&mut out).unwrap();assert_eq!(out,[7;BLOCK_SIZE]);
                pool.read(1,260,&mut out).unwrap();assert_eq!(out,[if committed{8}else{0};BLOCK_SIZE]);
                pool.read(1,262,&mut out).unwrap();assert_eq!(out,[if committed{9}else{0};BLOCK_SIZE]);
                if committed{
                    let snapshot=pool.snapshot().unwrap();
                    let metadata=|s:&soso_storage_pool::Snapshot|s.volumes.iter().find(|v|v.id==old.metadata_volume)
                        .unwrap().extents.iter().flat_map(|e|e.physical..e.physical+e.blocks).collect::<Vec<_>>();
                    let a=metadata(&old_snapshot);let b=metadata(&snapshot);
                    assert_eq!(a.iter().filter(|p|b.contains(p)).count(),3);
                    let mut a=Allocator::restore(START,BLOCKS,&snapshot).unwrap();
                    a.set_policy(1,soso_storage_pool::Policy{limit:500,guarantee:150}).unwrap();
                    let next=pool.publish(selected,a,&[]).unwrap();
                    assert_eq!(next.extents,selected.extents);
                    assert_ne!(next.policy_address,selected.policy_address);
                    let after=metadata(&pool.snapshot().unwrap());
                    assert_eq!(b.iter().filter(|p|after.contains(p)).count(),4);
                    pool.audit().unwrap();
                }else{assert_eq!(pool.snapshot().unwrap(),old_snapshot);}
            }
            assert_eq!(&disk.data()[2*BLOCK_SIZE..4*BLOCK_SIZE],&baseline[2*BLOCK_SIZE..4*BLOCK_SIZE]);
            assert_eq!(&disk.data()[516*BLOCK_SIZE..],&baseline[516*BLOCK_SIZE..]);
        }
    }

    #[test]
    fn primary_index_classified_sequence_admission_and_isolation(){
        use soso_storage_pool::{device::lease::DeviceLease,commit::{CommitError,authenticated::dynamic::{
            self,Dynamic,primary::Primary
        }}};
        const START:u64=2;const BLOCKS:u64=96;const PAGES:u64=98;
        let device=[53;32];let binding=[54;32];let owner=[55;32];
        let mut disk=MemBlockDevice::new(PAGES);let mut nv=Nv::new(Domain::DynamicPool,binding);
        let mut base=Allocator::new(START,BLOCKS).unwrap();base.create_volume(1,BLOCKS).unwrap();
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (mut region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let first=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
            auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            let preview=pool.preview_primary_migration().unwrap();
            pool.migrate_primary(digest(&preview.encode().unwrap())).unwrap();
        }
        let (loc,reg,constrained);
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            loc=pool.create_encrypted(owner,64,0,0).unwrap();
            reg=pool.stage_registry([56;32],b"primary registry").unwrap();
            let pin=pool.pin().unwrap();
            let mut a=Allocator::restore(START,BLOCKS,&pool.snapshot().unwrap()).unwrap();
            let guarantee=a.shared_free_blocks()-4;
            a.set_policy(1,soso_storage_pool::Policy{limit:BLOCKS,guarantee}).unwrap();
            constrained=pool.publish(pin,a,&[]).unwrap();
            let mut out=[7;BLOCK_SIZE];
            assert_eq!(pool.read(loc.volume,0,&mut out),Err(CommitError::InvalidDataWrite));assert_eq!(out,[0;BLOCK_SIZE]);
            assert_eq!(pool.read(reg.volume,0,&mut out),Err(CommitError::InvalidDataWrite));
            let mut a=Allocator::restore(START,BLOCKS,&pool.snapshot().unwrap()).unwrap();
            a.release_range(reg.volume,0,1).unwrap();
            assert_eq!(pool.publish(constrained,a,&[]),Err(CommitError::RetainedExtent));
        }
        let baseline=disk.data().to_vec();let before_nv=nv.value;
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            {
                let mut loan=pool.borrow_encrypted(loc).unwrap();
                assert!(loan.begin_write_sequence(&[&[0,1]]).unwrap());
            }
            {
                let mut loan=pool.borrow_encrypted(loc).unwrap();
                assert!(loan.begin_write_sequence(&[&[0,1],&[2,3]]).is_err());
            }
            assert_eq!(pool.pin().unwrap(),constrained);
        }
        assert_eq!(disk.data(),baseline.as_slice());assert_eq!(nv.value,before_nv);
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            let mut a=Allocator::restore(START,BLOCKS,&pool.snapshot().unwrap()).unwrap();
            a.set_policy(1,soso_storage_pool::Policy{limit:BLOCKS,guarantee:0}).unwrap();
            let pin=pool.publish(constrained,a,&[]).unwrap();
            {
                let mut loan=pool.borrow_encrypted(loc).unwrap();
                assert!(loan.begin_write_sequence(&[&[0,1],&[2,3],&[0]]).unwrap());
                loan.write_block_batch(&[(0,&[1;BLOCK_SIZE]),(1,&[2;BLOCK_SIZE])]).unwrap();
                loan.write_block_batch(&[(2,&[3;BLOCK_SIZE]),(3,&[4;BLOCK_SIZE])]).unwrap();
                loan.write_block(0,&[9;BLOCK_SIZE]).unwrap();
                loan.finish_write_sequence().unwrap();
            }
            assert_eq!(pool.pin().unwrap().generation,pin.generation+3);
            pool.audit().unwrap();
        }
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            assert_eq!(pool.read_registry(reg,16).unwrap().as_slice(),b"primary registry");
            let mut loan=pool.borrow_encrypted(loc).unwrap();let mut out=[0;BLOCK_SIZE];
            for (i,b) in [9u8,2,3,4,0].into_iter().enumerate(){
                loan.read_block(i as u64,&mut out).unwrap();assert_eq!(out,[b;BLOCK_SIZE]);
            }
            drop(loan);
            let keep=pool.stage_registry(reg.owner,b"new registry").unwrap();
            let foreign=pool.stage_registry([57;32],b"foreign").unwrap();
            let prior=pool.pin().unwrap();
            assert!(pool.reclaim_registries(reg.owner,Some(foreign)).is_err());
            assert!(pool.reclaim_registries(device,None).is_err());
            assert_eq!(pool.reclaim_registries(owner,None).unwrap(),0);
            assert_eq!(pool.pin().unwrap(),prior);
            assert_eq!(pool.reclaim_registries(reg.owner,Some(keep)).unwrap(),reg.blocks);
            assert_eq!(pool.reclaim_registries(reg.owner,Some(keep)).unwrap(),0);
            assert!(pool.read_registry(reg,16).is_err());
            assert_eq!(pool.read_registry(keep,12).unwrap().as_slice(),b"new registry");
            assert_eq!(pool.read_registry(foreign,7).unwrap().as_slice(),b"foreign");
            assert_eq!(pool.encrypted_allocation(owner).unwrap(),loc);
            pool.audit().unwrap();
        }
    }

    // A primary pool on blocks 2.. of the disk, with its two NV
    // checkpoint slots in front and an ordinary empty volume 1.
    const PRIMARY_START:u64=2;
    const PRIMARY_DEVICE:[u8;32]=[61;32];
    const PRIMARY_BINDING:[u8;32]=[62;32];
    macro_rules! with_primary{
        ($disk:expr,$nv:expr,|$pool:ident|$body:block)=>{{
            use soso_storage_pool::{device::lease::DeviceLease,commit::authenticated::dynamic::primary::Primary};
            let disk=$disk;let pages=disk.block_count();let blocks=pages-PRIMARY_START;
            let mut lease=DeviceLease::new(disk,pages).unwrap();
            let (region,extra)=lease.split_dynamic(PRIMARY_START,blocks,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new($nv,&mut s,Domain::DynamicPool,PRIMARY_BINDING).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,PRIMARY_DEVICE,POOL,PRIMARY_START,blocks).unwrap();
            let mut $pool=Primary::open_leased(region,auth,PRIMARY_DEVICE,POOL,pages,PRIMARY_START,blocks).unwrap();
            $body
        }}
    }
    fn seed_primary(blocks:u64)->(MemBlockDevice,Nv){
        use soso_storage_pool::{device::lease::DeviceLease,commit::authenticated::dynamic::{self,Dynamic}};
        let pages=PRIMARY_START+blocks;
        let mut disk=MemBlockDevice::new(pages);let mut nv=Nv::new(Domain::DynamicPool,PRIMARY_BINDING);
        let mut base=Allocator::new(PRIMARY_START,blocks).unwrap();base.create_volume(1,blocks).unwrap();
        {
            let mut lease=DeviceLease::new(&mut disk,pages).unwrap();
            let (mut region,extra)=lease.split_dynamic(PRIMARY_START,blocks,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,PRIMARY_BINDING).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,PRIMARY_DEVICE,POOL,PRIMARY_START,blocks).unwrap();
            let first=dynamic::initial_pin(&auth,PRIMARY_DEVICE,POOL,&base).unwrap();
            auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,PRIMARY_DEVICE,POOL,pages,PRIMARY_START,blocks).unwrap();
            let preview=pool.preview_primary_migration().unwrap();
            pool.migrate_primary(digest(&preview.encode().unwrap())).unwrap();
        }
        (disk,nv)
    }

    #[test]
    fn primary_sequence_advances_the_authority_once(){
        let (mut disk,mut nv)=seed_primary(96);
        let old=|n:u64|[0x10+n as u8;BLOCK_SIZE];let new=|n:u64|[0x40+n as u8;BLOCK_SIZE];
        let loc=with_primary!(&mut disk,&mut nv,|pool|{
            let loc=pool.create_encrypted([63;32],64,0,0).unwrap();
            let data:Vec<_>=(0..6).map(old).collect();
            let writes:Vec<_>=data.iter().enumerate().map(|(n,b)|(n as u64,b)).collect();
            pool.borrow_encrypted(loc).unwrap().write_block_batch(&writes).unwrap();
            loc
        });
        let sequence:[&[u64];5]=[&[0,1],&[],&[7,6],&[2,3],&[5]];
        // Abandoned half way: neither the map nor the authority moves and
        // a later loan does not see what had been written.
        let selected=nv.extends;
        with_primary!(&mut disk,&mut nv,|pool|{
            let pin=pool.pin().unwrap();let mut out=[0;BLOCK_SIZE];
            {
                let mut loan=pool.borrow_encrypted(loc).unwrap();
                assert!(loan.begin_write_sequence(&sequence).unwrap());
                loan.write_block_batch(&[(0,&new(0)),(1,&new(1))]).unwrap();
                loan.flush().unwrap();
                // The writer reads its own writes, and the rest as it was.
                for (n,expected) in [(0,new(0)),(1,new(1)),(2,old(2)),(6,[0;BLOCK_SIZE])]{
                    loan.read_block(n,&mut out).unwrap();assert!(out==expected,"{n}");
                }
            }
            assert_eq!(pool.pin().unwrap(),pin);
            {
                let mut loan=pool.borrow_encrypted(loc).unwrap();
                loan.read_block(0,&mut out).unwrap();assert!(out==old(0));
                // Out of order, and closed before its last batch.
                assert!(loan.begin_write_sequence(&sequence).unwrap());
                assert!(loan.write_block_batch(&[(7,&new(7)),(6,&new(6))]).is_err());
                assert!(loan.finish_write_sequence().is_err());
            }
            {
                let mut loan=pool.borrow_encrypted(loc).unwrap();
                assert!(loan.begin_write_sequence(&sequence).unwrap());
                loan.write_block_batch(&[(0,&new(0)),(1,&new(1))]).unwrap();
                assert!(loan.finish_write_sequence().is_err());
            }
            assert_eq!(pool.pin().unwrap(),pin);pool.audit().unwrap();
        });
        assert_eq!(nv.extends,selected);
        with_primary!(&mut disk,&mut nv,|pool|{
            let pin=pool.pin().unwrap();
            {
                let mut loan=pool.borrow_encrypted(loc).unwrap();
                assert!(loan.begin_write_sequence(&sequence).unwrap());
                for batch in sequence.iter().filter(|b|!b.is_empty()){
                    let data:Vec<_>=batch.iter().map(|&n|new(n)).collect();
                    let writes:Vec<_>=batch.iter().copied().zip(data.iter()).collect();
                    loan.write_block_batch(&writes).unwrap();
                }
                loan.finish_write_sequence().unwrap();
            }
            assert_eq!(pool.pin().unwrap().generation,pin.generation+1);
            pool.audit().unwrap();
        });
        assert_eq!(nv.extends,selected+1);
        with_primary!(&mut disk,&mut nv,|pool|{
            let mut loan=pool.borrow_encrypted(loc).unwrap();let mut out=[0;BLOCK_SIZE];
            for (n,expected) in [(0,new(0)),(1,new(1)),(2,new(2)),(3,new(3)),(4,old(4)),(5,new(5)),
                (6,new(6)),(7,new(7)),(8,[0;BLOCK_SIZE])]{
                loan.read_block(n,&mut out).unwrap();assert!(out==expected,"{n}");
            }
        });
    }

    #[test]
    fn primary_sequence_in_a_tight_pool_goes_batch_by_batch(){
        let (mut base,mut base_nv)=seed_primary(96);
        let loc=with_primary!(&mut base,&mut base_nv,|pool|{
            let loc=pool.create_encrypted([63;32],64,0,0).unwrap();
            let block=[1;BLOCK_SIZE];
            let writes:Vec<_>=(0..12).map(|n|(n,&block)).collect();
            pool.borrow_encrypted(loc).unwrap().write_block_batch(&writes).unwrap();
            loc
        });
        let batches:Vec<Vec<u64>>=(0..6).map(|n|alloc::vec![2*n,2*n+1]).collect();
        let refs:Vec<&[u64]>=batches.iter().map(|b|b.as_slice()).collect();
        // How many advances the sequence needs for each amount of room:
        // rejected (0), then one per batch, then one for everything.
        let mut seen=Vec::new();
        for room in 1..=30{
            let mut disk=base.clone();let mut nv=Nv::new(Domain::DynamicPool,PRIMARY_BINDING);nv.value=base_nv.value;
            with_primary!(&mut disk,&mut nv,|pool|{
                let mut a=Allocator::restore(PRIMARY_START,96,&pool.snapshot().unwrap()).unwrap();
                let guarantee=a.shared_free_blocks()-room;
                a.set_policy(1,Policy{limit:96,guarantee}).unwrap();
                let pin=pool.pin().unwrap();
                let Ok(pin)=pool.publish(pin,a,&[]) else{seen.push(0);continue;};
                let mut loan=pool.borrow_encrypted(loc).unwrap();
                let admitted=loan.begin_write_sequence(&refs).is_ok();
                if admitted{
                    for batch in &batches{
                        let data=[2;BLOCK_SIZE];
                        let writes:Vec<_>=batch.iter().map(|&n|(n,&data)).collect();
                        loan.write_block_batch(&writes).unwrap();
                    }
                    loan.finish_write_sequence().unwrap();
                }
                let mut out=[0;BLOCK_SIZE];
                for n in 0..12{loan.read_block(n,&mut out).unwrap();assert_eq!(out,[1+u8::from(admitted);BLOCK_SIZE]);}
                drop(loan);
                seen.push(pool.pin().unwrap().generation-pin.generation);pool.audit().unwrap();
            });
        }
        seen.dedup();assert_eq!(seen,[0,6,1]);
    }

    #[test]
    fn primary_catalog_write_selects_map_and_root_once_each_across_cuts(){
        use crate::{encrypted_storage::{self,GenesisRequest,Storage},nv_root,
            block::{DataKey,journal::RootAuthority}};
        use sosofs::layout::InodePermissions;
        const ROOT:[u8;32]=[64;32];
        let permissions=InodePermissions{uid:0,gid:0,mode:0o755};
        for (layout,physical_blocks) in [(Layout::Pairs,80),(Layout::Packed,152)]{
            let request=GenesisRequest{device:[65;16],binding:[66;32],key_epoch:1,layout,physical_blocks};
            let slots=encrypted_storage::Geometry::with_layout(physical_blocks,layout).unwrap().slots();
            let key=DataKey::generate(request.device,request.binding,1).unwrap();
            let config=nv_root::Config{request,initial:INITIAL};
            let (mut base,mut base_nv)=seed_primary(256);
            let mut base_root=Nv::new(Domain::Root,ROOT);let mut base_slots=MemBlockDevice::new(2);
            with_primary!(&mut base,&mut base_nv,|pool|{
                let mut rs=BlockSlots::new(&mut base_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut base_root,&mut rs,Domain::Root,ROOT).unwrap();
                let mut root=nv_root::Authority::new(j,config).unwrap();
                encrypted_storage::pooled::provision(&mut pool,&mut root,&key,request,0,0,permissions).unwrap();
            });
            // (succeeded, steps on the pool disk, map advances, root
            // advances, the file is there after reopening)
            let run=|cut:usize,map_fail:u8,root_fail:u8|->(bool,usize,usize,usize,bool){
                let mut disk=base.clone();let mut root_slots=base_slots.clone();
                let mut nv=Nv::new(Domain::DynamicPool,PRIMARY_BINDING);nv.value=base_nv.value;nv.fail=map_fail;
                let mut root_nv=Nv::new(Domain::Root,ROOT);root_nv.value=base_root.value;root_nv.fail=root_fail;
                let content=[0x5a;3*BLOCK_SIZE];
                macro_rules! with_catalog{
                    ($disk:expr,|$storage:ident,$authority:ident|$body:block)=>{
                        with_primary!($disk,&mut nv,|pool|{
                            let mut rs=BlockSlots::new(&mut root_slots).unwrap();
                            let j=nv_checkpoint::Journal::new(&mut root_nv,&mut rs,Domain::Root,ROOT).unwrap();
                            let mut root=nv_root::Authority::new(j,config).unwrap();
                            let (mut dev,mut $authority)=encrypted_storage::pooled::attach(&mut pool,&mut root,request).unwrap();
                            let mut $storage=Storage::attach_current(&mut dev,&mut $authority).unwrap();
                            $body
                        })
                    }
                }
                let mut physical=DynamicCut{disk:&mut disk,step:0,cut};
                let ok=with_catalog!(&mut physical,|storage,authority|{
                    storage.create_catalog_file(&mut authority,&key,1,"file",permissions,1,&content,slots,0).is_ok()
                });
                let steps=physical.step;
                nv.fail=0;root_nv.fail=0;
                let (maps,roots)=(nv.extends,root_nv.extends);
                let present=with_catalog!(&mut disk,|storage,authority|{
                    storage.verify_current(&key,slots).unwrap();
                    let id=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                    let mut view=encrypted_storage::read_view::ReadView::open(&mut storage,&mut authority,
                        &key,id,1,slots).unwrap();
                    let mut out=alloc::vec![0u8;content.len()];
                    match view.read("/file",0,&mut out){
                        Ok(n)=>{assert!(n==content.len() && out==content);true},
                        Err(_)=>false,
                    }
                });
                // What a cut left behind does not get in the way.
                with_catalog!(&mut disk,|storage,authority|{
                    storage.create_catalog_file(&mut authority,&key,1,"after",permissions,2,b"x",slots,0).unwrap();
                    let _=authority.current().unwrap();
                });
                (ok,steps,maps,roots,present)
            };
            let (ok,steps,maps,roots,present)=run(0,0,0);
            assert!(ok && present && steps>6,"{layout:?}");
            assert_eq!((maps,roots),(1,1),"{layout:?}");
            for cut in 1..=steps{
                let (ok,_,maps,roots,present)=run(cut,0,0);
                assert!(!ok && !present,"{layout:?} {cut}");
                assert_eq!((maps,roots),(0,0),"{layout:?} {cut}");
            }
            // Refused, or done with the answer lost, for map and root.
            for (map_fail,root_fail,expected) in [(1,0,(0,0)),(2,0,(1,0)),(0,1,(1,0)),(0,2,(1,1))]{
                let (ok,_,maps,roots,present)=run(0,map_fail,root_fail);
                assert!(!ok);assert_eq!((maps,roots),expected,"{layout:?} {map_fail} {root_fail}");
                assert_eq!(present,roots==1);
            }
        }
    }

    #[test]
    fn primary_index_migration_single_nv_and_physical_cuts(){
        use soso_storage_pool::{device::lease::DeviceLease,commit::{CommitError,authenticated::dynamic::{
            self,Dynamic,LocationPin,primary::{Primary,PrimaryPin}
        }}};
        const START:u64=4;const BLOCKS:u64=512;const PAGES:u64=520;
        let device=[41;32];let binding=[42;32];
        for (io_cut,nv_cut) in [(0usize,0u8),(1,0),(3,0),(6,0),(0,1),(0,2)]{
            let mut disk=MemBlockDevice::new(PAGES);
            disk.data_mut()[2*BLOCK_SIZE..4*BLOCK_SIZE].fill(0xa5);
            disk.data_mut()[516*BLOCK_SIZE..].fill(0x5a);
            let mut nv=Nv::new(Domain::DynamicPool,binding);
            let mut base=Allocator::new(START,BLOCKS).unwrap();
            // Multiple policy pages, multiple extent leaves and a branch.
            for id in 1..=48{base.create_volume(id,512).unwrap();}
            let (old,old_snapshot);
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (mut region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
                let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let first=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
                auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                let mut a=Allocator::restore(START,BLOCKS,&pool.snapshot().unwrap()).unwrap();
                for i in 0..130u64{a.allocate(1,i*2,1,1).unwrap();}
                a.set_policy(1,soso_storage_pool::Policy{limit:512,guarantee:150}).unwrap();
                pool.publish(first,a,&[NewBlock{volume:1,logical:0,data:&[7;BLOCK_SIZE]}]).unwrap();
                pool.stage_registry([43;32],b"registry").unwrap();
                let encrypted=pool.create_encrypted([44;32],32,12,2).unwrap();
                {
                    let mut loan=pool.borrow_encrypted(encrypted).unwrap();
                    loan.write_block(3,&[9;BLOCK_SIZE]).unwrap();loan.flush().unwrap();
                }
                old=pool.pin().unwrap();old_snapshot=pool.snapshot().unwrap();
            }
            let before=disk.data().to_vec();let before_nv=nv.value;
            nv.fail=nv_cut;
            let preview;
            {
                let mut physical=DynamicCut{disk:&mut disk,step:0,cut:io_cut};
                let mut lease=DeviceLease::new(&mut physical,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                preview=pool.preview_primary_migration().unwrap();
                assert_eq!(preview.generation,old.map.generation+1);
                assert_eq!(preview.migration,digest(&old.encode().unwrap()));
                assert_eq!(PrimaryPin::decode(&preview.encode().unwrap()).unwrap(),preview);
                assert!(LocationPin::decode(&preview.encode().unwrap()).is_err());
                assert!(PrimaryPin::decode(&old.encode().unwrap()).is_err());
                assert_eq!(pool.migrate_primary([0;32]),Err(CommitError::Conflict));
                assert_eq!(pool.pin().unwrap(),old);
                let result=pool.migrate_primary(digest(&preview.encode().unwrap()));
                assert_eq!(result.is_ok(),io_cut==0 && nv_cut==0);
                assert_eq!(pool.pin(),Err(CommitError::Poisoned));
            }
            nv.fail=0;
            let committed=io_cut==0 && nv_cut!=1;
            assert_eq!(nv.value==before_nv,!committed);
            // Every physical block belonging to the selected predecessor
            // (including the old metadata bank) remains byte-for-byte.
            for v in &old_snapshot.volumes{
                for e in &v.extents{
                    let start=e.physical as usize*BLOCK_SIZE;
                    let end=(e.physical+e.blocks) as usize*BLOCK_SIZE;
                    assert_eq!(&disk.data()[start..end],&before[start..end]);
                }
            }
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let reopened=Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS);
                if committed{assert!(reopened.is_err());}
                else{
                    let mut pool=reopened.unwrap();
                    assert_eq!(pool.pin().unwrap(),old);
                    assert_eq!(pool.snapshot().unwrap(),old_snapshot);
                    let mut out=[0;BLOCK_SIZE];pool.read(1,0,&mut out).unwrap();assert_eq!(out,[7;BLOCK_SIZE]);
                }
            }
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let reopened=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS);
                if !committed{assert!(reopened.is_err());}
                else{
                    let mut pool=reopened.unwrap();
                    assert_eq!(pool.pin().unwrap(),preview);pool.audit().unwrap();
                    let new=pool.snapshot().unwrap();
                    let ordinary=|snapshot:&soso_storage_pool::Snapshot|snapshot.volumes.iter()
                        .filter(|v|v.id!=old.bank_volume).cloned().collect::<Vec<_>>();
                    assert_eq!(ordinary(&new),ordinary(&old_snapshot));
                    let metadata=new.volumes.iter().find(|v|v.id==old.bank_volume).unwrap();
                    assert_eq!(metadata.capacity,5);
                    let old_map=Allocator::restore(START,BLOCKS,&old_snapshot).unwrap();
                    // Restoring both snapshots validates all ownership;
                    // metadata is inside the pool and is newly allocated.
                    assert!(Allocator::restore(START,BLOCKS,&new).is_ok());
                    assert!(old_map.free_blocks()>=metadata.capacity);
                }
            }
            if committed{
                let at=(START+preview.policy_address) as usize*BLOCK_SIZE;
                disk.data_mut()[at+8]^=1;
                // Corrupt new selected policy page: neither profile may
                // reopen the old image even though its bytes are intact.
                for primary in [false,true]{
                    let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                    let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                    let mut slots=extra.into_iter().next().unwrap();
                    let mut s=BlockSlots::new(&mut slots).unwrap();
                    let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
                    let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                    assert!(if primary{Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).is_err()}
                        else{Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).is_err()});
                }
            }
            assert_eq!(&disk.data()[2*BLOCK_SIZE..4*BLOCK_SIZE],&before[2*BLOCK_SIZE..4*BLOCK_SIZE]);
            assert_eq!(&disk.data()[516*BLOCK_SIZE..],&before[516*BLOCK_SIZE..]);
        }
    }

    #[test]
    fn primary_index_migration_preserves_guarantees_on_enospc(){
        use soso_storage_pool::{device::lease::DeviceLease,commit::{CommitError,authenticated::dynamic::{self,Dynamic}}};
        let device=[45;32];let binding=[46;32];
        let mut disk=MemBlockDevice::new(10);let mut nv=Nv::new(Domain::DynamicPool,binding);
        let mut base=Allocator::new(2,8).unwrap();base.create_volume(1,8).unwrap();
        let old;
        {
            let mut lease=DeviceLease::new(&mut disk,10).unwrap();
            let (mut region,extra)=lease.split_dynamic(2,8,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,2,8).unwrap();
            let first=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
            auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,device,POOL,10,2,8).unwrap();
            let mut a=Allocator::restore(2,8,&pool.snapshot().unwrap()).unwrap();
            a.allocate(1,0,1,1).unwrap();a.set_policy(1,soso_storage_pool::Policy{limit:8,guarantee:6}).unwrap();
            old=pool.publish(first,a,&[]).unwrap();
            assert_eq!(Allocator::restore(2,8,&pool.snapshot().unwrap()).unwrap().shared_free_blocks(),1);
        }
        let bytes=disk.data().to_vec();let selected=nv.value;
        {
            let mut lease=DeviceLease::new(&mut disk,10).unwrap();
            let (region,extra)=lease.split_dynamic(2,8,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,binding).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,2,8).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,device,POOL,10,2,8).unwrap();
            assert_eq!(pool.preview_primary_migration(),Err(CommitError::Allocation(soso_storage_pool::Error::ReservedSpace)));
            assert_eq!(pool.migrate_primary([7;32]),Err(CommitError::Allocation(soso_storage_pool::Error::ReservedSpace)));
            assert_eq!(pool.pin().unwrap(),old);
        }
        assert_eq!(disk.data(),bytes.as_slice());assert_eq!(nv.value,selected);
    }

    #[test]
    fn auxiliary_extent_index_nv_cuts_and_reclaims_only_unselected_pages(){
        use soso_storage_pool::{device::lease::DeviceLease,commit::authenticated::{
            dynamic::{self,Dynamic},extent_index::arena::{Geometry as IndexGeometry,IndexPin,IndexAuthority}
        }};
        let device=[31;32];let map_binding=[32;32];let index_binding=[33;32];
        let g=IndexGeometry{device_blocks:140,start:4,blocks:2};
        for cut in [0,1,2]{
            let mut disk=MemBlockDevice::new(140);
            disk.data_mut()[6*BLOCK_SIZE..8*BLOCK_SIZE].fill(0xa5);
            disk.data_mut()[136*BLOCK_SIZE..].fill(0x5a);
            let mut nv=Nv::new(Domain::DynamicPool,map_binding);
            let mut aux=Nv::new(Domain::ExtentIndex,index_binding);
            let mut base=Allocator::new(8,128).unwrap();
            base.create_volume(1,64).unwrap();
            let first;
            {
                let mut lease=DeviceLease::new(&mut disk,140).unwrap();
                let (mut region,extra)=lease.split_dynamic(8,128,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,map_binding).unwrap();
                let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,8,128).unwrap();
                first=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
                auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
            }
            let old;
            {
                let mut lease=DeviceLease::new(&mut disk,140).unwrap();
                let (region,extra)=lease.split_dynamic(8,128,&[(0,2),(2,2),(4,2)]).unwrap();
                let mut extra=extra.into_iter();
                let mut ms=extra.next().unwrap();let mut is=extra.next().unwrap();let mut arena=extra.next().unwrap();
                let mut m=BlockSlots::new(&mut ms).unwrap();let mut i=BlockSlots::new(&mut is).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut m,Domain::DynamicPool,map_binding).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,8,128).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,140,8,128).unwrap();
                let j=nv_checkpoint::Journal::new(&mut aux,&mut i,Domain::ExtentIndex,index_binding).unwrap();
                let mut index=crate::nv_extent_index::Authority::new(j,g,first).unwrap();
                old=pool.refresh_extent_index(&mut arena,&mut index,g,Some(INITIAL)).unwrap();
                assert_eq!(old.revision,1);assert_eq!(old.source,first);
                assert_eq!(IndexPin::decode(&old.encode().unwrap()).unwrap(),old);
                assert_eq!(pool.verify_extent_index(&mut arena,&mut index,g).unwrap(),old);
                let mut foreign_disk=MemBlockDevice::new(140);
                let mut foreign_lease=DeviceLease::new(&mut foreign_disk,140).unwrap();
                let (_,foreign)=foreign_lease.split_dynamic(8,128,&[(4,2)]).unwrap();
                let mut foreign=foreign.into_iter().next().unwrap();
                assert!(pool.verify_extent_index(&mut foreign,&mut index,g).is_err());
                // Source publication does not advance the separate NV.
                let mut a=Allocator::restore(8,128,&pool.snapshot().unwrap()).unwrap();
                a.allocate(1,0,1,1).unwrap();
                pool.publish(first,a,&[NewBlock{volume:1,logical:0,data:&[7;BLOCK_SIZE]}]).unwrap();
                assert_eq!(index.current().unwrap(),old);
                assert!(pool.verify_extent_index(&mut arena,&mut index,g).is_err());
            }
            let old_address=(g.start+old.root.unwrap().address) as usize*BLOCK_SIZE;
            let old_bytes=disk.data()[old_address..old_address+BLOCK_SIZE].to_vec();
            aux.fail=cut;
            {
                let mut lease=DeviceLease::new(&mut disk,140).unwrap();
                let (region,extra)=lease.split_dynamic(8,128,&[(0,2),(2,2),(4,2)]).unwrap();
                let mut extra=extra.into_iter();
                let mut ms=extra.next().unwrap();let mut is=extra.next().unwrap();let mut arena=extra.next().unwrap();
                let mut m=BlockSlots::new(&mut ms).unwrap();let mut i=BlockSlots::new(&mut is).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut m,Domain::DynamicPool,map_binding).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,8,128).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,140,8,128).unwrap();
                let source=pool.pin().unwrap();
                let j=nv_checkpoint::Journal::new(&mut aux,&mut i,Domain::ExtentIndex,index_binding).unwrap();
                let mut index=crate::nv_extent_index::Authority::new(j,g,source).unwrap();
                assert_eq!(pool.refresh_extent_index(&mut arena,&mut index,g,None).is_ok(),cut==0);
                assert_eq!(pool.pin().unwrap(),source);
                if cut!=0{assert!(index.current().is_err());}
            }
            assert_eq!(&disk.data()[old_address..old_address+BLOCK_SIZE],old_bytes.as_slice());
            aux.fail=0;
            let selected;
            {
                let mut lease=DeviceLease::new(&mut disk,140).unwrap();
                let (region,extra)=lease.split_dynamic(8,128,&[(0,2),(2,2),(4,2)]).unwrap();
                let mut extra=extra.into_iter();
                let mut ms=extra.next().unwrap();let mut is=extra.next().unwrap();let mut arena=extra.next().unwrap();
                let mut m=BlockSlots::new(&mut ms).unwrap();let mut i=BlockSlots::new(&mut is).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut m,Domain::DynamicPool,map_binding).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,8,128).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,140,8,128).unwrap();
                let source=pool.pin().unwrap();
                let j=nv_checkpoint::Journal::new(&mut aux,&mut i,Domain::ExtentIndex,index_binding).unwrap();
                let mut index=crate::nv_extent_index::Authority::new(j,g,source).unwrap();
                assert_eq!(index.current().unwrap().revision,if cut==1{1}else{2});
                // Reopen resolves the ambiguous CAS, including the case
                // where the old root is still authoritative. The abandoned
                // shadow page may now be reused, without scanning its data.
                let refreshed=pool.refresh_extent_index(&mut arena,&mut index,g,None).unwrap();
                assert_eq!(refreshed.revision,2);
                assert_ne!(refreshed.root.unwrap().address,old.root.unwrap().address);
                assert_eq!(pool.verify_extent_index(&mut arena,&mut index,g).unwrap(),refreshed);
                let mut a=Allocator::restore(8,128,&pool.snapshot().unwrap()).unwrap();
                a.allocate(1,2,1,1).unwrap();
                let source=pool.publish(source,a,&[NewBlock{volume:1,logical:2,data:&[8;BLOCK_SIZE]}]).unwrap();
                selected=pool.refresh_extent_index(&mut arena,&mut index,g,None).unwrap();
                assert_eq!(selected.revision,3);assert_eq!(selected.source,source);
                // Only two physical pages; the formerly selected page
                // is reusable after the independent index CAS.
                assert_eq!(selected.root.unwrap().address,old.root.unwrap().address);
            }
            // Corrupt a currently selected page. No implicit rebuilding
            // from the canonical map, even though it remains available.
            let at=(g.start+selected.root.unwrap().address) as usize*BLOCK_SIZE;
            disk.data_mut()[at+16]^=1;
            {
                let mut lease=DeviceLease::new(&mut disk,140).unwrap();
                let (region,extra)=lease.split_dynamic(8,128,&[(0,2),(2,2),(4,2)]).unwrap();
                let mut extra=extra.into_iter();
                let mut ms=extra.next().unwrap();let mut is=extra.next().unwrap();let mut arena=extra.next().unwrap();
                let mut m=BlockSlots::new(&mut ms).unwrap();let mut i=BlockSlots::new(&mut is).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut m,Domain::DynamicPool,map_binding).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,8,128).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,140,8,128).unwrap();
                let source=pool.pin().unwrap();
                let j=nv_checkpoint::Journal::new(&mut aux,&mut i,Domain::ExtentIndex,index_binding).unwrap();
                let mut index=crate::nv_extent_index::Authority::new(j,g,source).unwrap();
                assert!(pool.refresh_extent_index(&mut arena,&mut index,g,None).is_err());
                assert!(index.current().is_err());
                let mut out=[0;BLOCK_SIZE];pool.read(1,2,&mut out).unwrap();assert_eq!(out,[8;BLOCK_SIZE]);
            }
            assert!(disk.data()[6*BLOCK_SIZE..8*BLOCK_SIZE].iter().all(|b|*b==0xa5));
            assert!(disk.data()[136*BLOCK_SIZE..].iter().all(|b|*b==0x5a));
        }
    }

    #[test]
    fn primary_index_capacity_registry_excludes_pool_and_checkpoint(){
        use soso_storage_pool::{device::lease::{DeviceLease,DynamicGeometry},
            commit::authenticated::dynamic::{self,Dynamic,primary::Primary}};
        const PAGES:u64=512;const START:u64=4;const BLOCKS:u64=128;
        let device=[66;32];let owner=[67;32];
        let geometry=DynamicGeometry::new(PAGES,(START,BLOCKS),(0,2)).unwrap();
        let raw=Pool{identity:[68;32],device_blocks:PAGES,start:256,blocks:128};
        let first=Reservation{start:256,..entry(1)};
        let second=Reservation{start:262,..entry(2)};
        let registry=Registry::new(raw,alloc::vec![first]).unwrap();
        let mut disk=MemBlockDevice::new(PAGES);
        disk.data_mut()[256*BLOCK_SIZE..384*BLOCK_SIZE].fill(0xa5);
        let mut nv=Nv::new(Domain::DynamicPool,owner);
        let mut cap=Nv::new(Domain::Capacity,CAP);let mut cap_slots=MemBlockDevice::new(2);
        // Reject even a raw pool overlapping only the map journal.
        for bad in [Pool{start:0,blocks:2,..raw},Pool{start:128,blocks:8,..raw}]{
            let mut s=BlockSlots::new(&mut cap_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut cap,&mut s,Domain::Capacity,CAP).unwrap();
            assert!(PoolLedger::new_primary(j,POOL,bad,geometry).is_err());
        }
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (mut region,mut ms,_)=lease.split_primary(geometry,&[]).unwrap();
            let mut s=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let base=Allocator::new(START,BLOCKS).unwrap();
            let pin=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
            auth.initialize_on_device(&mut region,INITIAL,digest(&pin.encode().unwrap()),pin,&base).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            {
                let mut s=BlockSlots::new(&mut cap_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut cap,&mut s,Domain::Capacity,CAP).unwrap();
                let mut ledger=PoolLedger::new_primary(j,POOL,raw,geometry).unwrap();
                let authorized=ledger.prepare_initial(&registry).unwrap();
                assert!(ledger.initialize(&mut pool,INITIAL,authorized,&registry).is_err());
            }
            let preview=pool.preview_primary_migration().unwrap();
            pool.migrate_primary(digest(&preview.encode().unwrap())).unwrap();
        }
        assert_eq!(cap.value,INITIAL);
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (region,mut ms,_)=lease.split_primary(geometry,&[]).unwrap();
            let mut s=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            {
                // A plausible but wrong independently provisioned pool
                // start/length must not initialize a capacity selector.
                let wrong=DynamicGeometry::new(PAGES,(START,BLOCKS-1),(0,2)).unwrap();
                let mut s=BlockSlots::new(&mut cap_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut cap,&mut s,Domain::Capacity,CAP).unwrap();
                let mut ledger=PoolLedger::new_primary(j,POOL,raw,wrong).unwrap();
                let authorized=ledger.prepare_initial(&registry).unwrap();
                assert!(ledger.initialize(&mut pool,INITIAL,authorized,&registry).is_err());
            }
            assert_eq!(cap.value,INITIAL);
            let mut s=BlockSlots::new(&mut cap_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut cap,&mut s,Domain::Capacity,CAP).unwrap();
            let mut ledger=PoolLedger::new_primary(j,POOL,raw,geometry).unwrap();
            let authorized=ledger.prepare_initial(&registry).unwrap();
            ledger.initialize(&mut pool,INITIAL,authorized,&registry).unwrap();
            assert_eq!(ledger.register(&mut pool,1,second).unwrap().revision(),2);
            assert_eq!(ledger.reclaim(&mut pool).unwrap(),1);
            pool.audit().unwrap();
        }
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (region,mut ms,_)=lease.split_primary(geometry,&[]).unwrap();
            let mut s=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            let mut s=BlockSlots::new(&mut cap_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut cap,&mut s,Domain::Capacity,CAP).unwrap();
            let mut ledger=PoolLedger::new_primary(j,POOL,raw,geometry).unwrap();
            assert_eq!(ledger.recover(&mut pool).unwrap(),(2,Registry::new(raw,alloc::vec![first,second]).unwrap()));
            assert_eq!(ledger.reclaim(&mut pool).unwrap(),0);
            assert_eq!(ledger.grant(&mut pool,second.device).unwrap().reservation(),second);
        }
        assert!(disk.data()[256*BLOCK_SIZE..384*BLOCK_SIZE].iter().all(|b|*b==0xa5));
    }

    #[test]
    fn primary_index_migrates_existing_packed_catalog_and_signed_quota(){
        use crate::{encrypted_storage::{self,GenesisRequest,Storage},nv_root,
            block::{DataKey,journal::RootAuthority}};
        use soso_storage_pool::{device::lease::DeviceLease,
            commit::authenticated::{dynamic::{self,Dynamic,primary::Primary},classified::{RegistryPool,PoolSelector}}};
        use sosofs::layout::InodePermissions;
        const START:u64=4;const BLOCKS:u64=768;const PAGES:u64=776;
        let device=[61;32];let owner=[62;32];let root_binding=[63;32];
        let request=GenesisRequest{device:[64;16],binding:[65;32],key_epoch:1,
            layout:Layout::Packed,physical_blocks:242};
        let geometry=encrypted_storage::Geometry::with_layout(request.physical_blocks,request.layout).unwrap();
        let permissions=InodePermissions{uid:0,gid:0,mode:0o755};
        let key=DataKey::generate(request.device,request.binding,1).unwrap();
        let mut disk=MemBlockDevice::new(PAGES);let mut map=Nv::new(Domain::DynamicPool,owner);
        let mut root_nv=Nv::new(Domain::Root,root_binding);let mut root_slots=MemBlockDevice::new(2);
        let mut quota_nv=Nv::new(Domain::Quota,QUOTA);let mut quota_slots=MemBlockDevice::new(2);
        disk.data_mut()[2*BLOCK_SIZE..4*BLOCK_SIZE].fill(0xa5);
        disk.data_mut()[772*BLOCK_SIZE..].fill(0x5a);
        let (migrated,old_root,allocation,old_registry,old_root_nv,old_quota_nv);
        {
            let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
            let (mut region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
            let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut s,Domain::DynamicPool,owner).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
            let a=Allocator::new(START,BLOCKS).unwrap();
            let first=dynamic::initial_pin(&auth,device,POOL,&a).unwrap();
            auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&a).unwrap();
            let mut pool=Dynamic::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
            {
                let mut rs=BlockSlots::new(&mut root_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut root_nv,&mut rs,Domain::Root,root_binding).unwrap();
                let mut root=nv_root::Authority::new(j,nv_root::Config{request,initial:INITIAL}).unwrap();
                allocation=encrypted_storage::pooled::provision(&mut pool,&mut root,&key,
                    request,60,30,permissions).unwrap().0;
                let (mut dev,mut root)=encrypted_storage::pooled::attach(&mut pool,&mut root,request).unwrap();
                let mut storage=Storage::attach_current(&mut dev,&mut root).unwrap();
                storage.create_catalog_file(&mut root,&key,1,"original",permissions,1,b"before migration",
                    geometry.slots(),30).unwrap();
                old_root=root.current().unwrap();
            }
            {
                let mut qs=BlockSlots::new(&mut quota_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut quota_nv,&mut qs,Domain::Quota,QUOTA).unwrap();
                let mut quota=PoolQuota::new(j,POOL,ID,verify).unwrap();
                let p=policy(1,101);let sig=signed(&p);
                quota.initialize(&mut pool,INITIAL,quota.prepare_initial(&sig,&p).unwrap(),&sig,&p).unwrap();
                old_registry=locator(&pool.snapshot().unwrap(),QUOTA);
            }
            old_root_nv=root_nv.value;old_quota_nv=quota_nv.value;
            let preview=pool.preview_primary_migration().unwrap();
            migrated=pool.migrate_primary(digest(&preview.encode().unwrap())).unwrap();
        }
        // The independently selected catalog and signed quota require no
        // new genesis, revision, or authorization after map migration.
        assert_eq!(root_nv.value,old_root_nv);assert_eq!(quota_nv.value,old_quota_nv);
        let baseline=disk.data().to_vec();let baseline_root=root_slots.data().to_vec();
        let baseline_quota=quota_slots.data().to_vec();let baseline_nv=map.value;
        let content:Vec<u8>=(0..40*BLOCK_SIZE).map(|i|(i%251) as u8).collect();
        for (physical_cut,root_cut) in [(0usize,0u8),(1,0),(31,0),(40,0),(0,1),(0,2)]{
            disk.data_mut().copy_from_slice(&baseline);map.value=baseline_nv;map.fail=0;
            root_slots.data_mut().copy_from_slice(&baseline_root);root_nv.value=old_root_nv;root_nv.fail=root_cut;
            quota_slots.data_mut().copy_from_slice(&baseline_quota);quota_nv.value=old_quota_nv;
            {
                let mut physical=DynamicCut{disk:&mut disk,step:0,cut:physical_cut};
                let mut lease=DeviceLease::new(&mut physical,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                assert_eq!(RegistryPool::selector(&pool).unwrap(),PoolSelector::Primary(migrated));
                assert_eq!(pool.encrypted_allocation(allocation.owner).unwrap(),allocation);
                assert_eq!(locator(&pool.snapshot().unwrap(),QUOTA),old_registry);
                let mut rs=BlockSlots::new(&mut root_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut root_nv,&mut rs,Domain::Root,root_binding).unwrap();
                let mut root=nv_root::Authority::new(j,nv_root::Config{request,initial:INITIAL}).unwrap();
                assert_eq!(root.current().unwrap(),old_root);
                let (mut dev,mut root)=encrypted_storage::pooled::attach(&mut pool,&mut root,request).unwrap();
                let mut storage=Storage::attach_current(&mut dev,&mut root).unwrap();
                storage.verify_current(&key,geometry.slots()).unwrap();
                let result=storage.create_catalog_file(&mut root,&key,1,"large",permissions,2,
                    &content,geometry.slots(),30);
                assert_eq!(result.is_ok(),physical_cut==0 && root_cut==0);
            }
            root_nv.fail=0;
            let committed=physical_cut==0 && root_cut!=1;
            {
                let mut lease=DeviceLease::new(&mut disk,PAGES).unwrap();
                let (region,extra)=lease.split_dynamic(START,BLOCKS,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,START,BLOCKS).unwrap();
                let mut pool=Primary::open_leased(region,auth,device,POOL,PAGES,START,BLOCKS).unwrap();
                pool.audit().unwrap();
                assert_eq!(pool.encrypted_allocation(allocation.owner).unwrap(),allocation);
                let mut rs=BlockSlots::new(&mut root_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut root_nv,&mut rs,Domain::Root,root_binding).unwrap();
                let mut root=nv_root::Authority::new(j,nv_root::Config{request,initial:INITIAL}).unwrap();
                let pin=root.current().unwrap();
                assert_eq!(pin.generation,old_root.generation+u64::from(committed));
                if !committed{assert_eq!(pin,old_root);}
                {
                    let (mut dev,mut root)=encrypted_storage::pooled::attach(&mut pool,&mut root,request).unwrap();
                    let mut storage=Storage::attach_current(&mut dev,&mut root).unwrap();
                    storage.verify_current(&key,geometry.slots()).unwrap();
                    let id=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                    let mut view=encrypted_storage::read_view::ReadView::open(&mut storage,&mut root,&key,id,1,geometry.slots()).unwrap();
                    let mut original=[0;16];
                    assert_eq!(view.read("/original",0,&mut original).unwrap(),16);
                    assert_eq!(&original,b"before migration");
                    let mut out=alloc::vec![0;content.len()];let read=view.read("/large",0,&mut out);
                    if committed{assert_eq!(read.unwrap(),content.len());assert_eq!(out,content);}
                    else{assert!(read.is_err());}
                }
                let mut qs=BlockSlots::new(&mut quota_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut quota_nv,&mut qs,Domain::Quota,QUOTA).unwrap();
                let mut quota=PoolQuota::new(j,POOL,ID,verify).unwrap();
                assert_eq!(quota.recover(&mut pool).unwrap(),(1,policy(1,101)));
                let p=policy(2,102);
                assert_eq!(quota.publish(&mut pool,1,&signed(&p),&p,|_|Ok(())).unwrap(),2);
                assert_eq!(quota.reclaim(&mut pool).unwrap(),old_registry.blocks);
                assert_eq!(quota.recover(&mut pool).unwrap(),(2,p));
                assert_eq!(root.current().unwrap(),pin);
                pool.audit().unwrap();
            }
            assert_eq!(&disk.data()[2*BLOCK_SIZE..4*BLOCK_SIZE],&baseline[2*BLOCK_SIZE..4*BLOCK_SIZE]);
            assert_eq!(&disk.data()[772*BLOCK_SIZE..],&baseline[772*BLOCK_SIZE..]);
        }
    }

    #[test]
    fn dynamic_packed_catalog_multigroup_admission_and_power_cuts(){
        use crate::{encrypted_storage::{self,GenesisRequest,Storage},nv_root,
            block::{DataKey,journal::RootAuthority}};
        use soso_storage_pool::commit::authenticated::dynamic::{self,Dynamic};
        use sosofs::layout::InodePermissions;
        let device=[35;32];let owner=[36;32];let root_binding=[37;32];
        let request=GenesisRequest{device:[38;16],binding:[39;32],key_epoch:1,
            layout:Layout::Packed,physical_blocks:242};
        let geometry=encrypted_storage::Geometry::with_layout(request.physical_blocks,request.layout).unwrap();
        let permissions=InodePermissions{uid:0,gid:0,mode:0o755};
        let content:Vec<u8>=(0..40*BLOCK_SIZE).map(|i|(i%251) as u8).collect();
        let mut disk=MemBlockDevice::new(512);
        let mut nv=Nv::new(Domain::DynamicPool,owner);
        let mut map_slots=MemBlockDevice::new(2);
        let mut root_nv=Nv::new(Domain::Root,root_binding);
        let mut root_slots=MemBlockDevice::new(2);
        let key=DataKey::generate(request.device,request.binding,1).unwrap();
        let mut a=Allocator::new(0,512).unwrap();a.create_volume(1,512).unwrap();
        {
            let mut s=BlockSlots::new(&mut map_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,512).unwrap();
            let first=dynamic::initial_pin(&auth,device,POOL,&a).unwrap();
            auth.initialize_on_device(&mut disk,INITIAL,digest(&first.encode().unwrap()),first,&a).unwrap();
        }
        let root_before;
        let constrained;
        {
            let mut s=BlockSlots::new(&mut map_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,512).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,512).unwrap();
            let mut rs=BlockSlots::new(&mut root_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut root_nv,&mut rs,Domain::Root,root_binding).unwrap();
            let mut root=nv_root::Authority::new(j,nv_root::Config{request,initial:INITIAL}).unwrap();
            root_before=encrypted_storage::pooled::provision(&mut pool,&mut root,&key,
                request,0,0,permissions).unwrap().1;
            // Keep room for one full Packed group and its map, but not
            // the next group's payload. The ordinary volume owns the
            // remainder as an unmet guarantee; never borrow from it.
            let before=pool.pin().unwrap();
            let mut a=Allocator::restore(0,512,&pool.snapshot().unwrap()).unwrap();
            let guarantee=a.shared_free_blocks().checked_sub(38).unwrap();
            a.set_policy(1,soso_storage_pool::Policy{limit:512,guarantee}).unwrap();
            constrained=pool.publish(before,a,&[]).unwrap();
        }
        let old_disk=disk.data().to_vec();let old_map_nv=nv.value;let old_root_nv=root_nv.value;
        {
            let mut s=BlockSlots::new(&mut map_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,512).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,512).unwrap();
            let mut rs=BlockSlots::new(&mut root_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut root_nv,&mut rs,Domain::Root,root_binding).unwrap();
            let mut root=nv_root::Authority::new(j,nv_root::Config{request,initial:INITIAL}).unwrap();
            {
                let (mut dev,mut root)=encrypted_storage::pooled::attach(&mut pool,&mut root,request).unwrap();
                // Independently establish that the first batch alone
                // would fit. Dropping this loan abandons its dry plan.
                let first:Vec<_>=(32u64..62).collect();
                assert!(dev.begin_write_sequence(&[&first]).unwrap());
            }
            {
                let (mut dev,mut root)=encrypted_storage::pooled::attach(&mut pool,&mut root,request).unwrap();
                let mut storage=Storage::attach_current(&mut dev,&mut root).unwrap();
                assert!(storage.create_catalog_file(&mut root,&key,1,"large",permissions,1,
                    &content,geometry.slots(),0).is_err());
            }
            assert_eq!(pool.pin().unwrap(),constrained);assert_eq!(root.current().unwrap(),root_before);
        }
        assert_eq!(disk.data(),old_disk.as_slice());
        assert_eq!(nv.value,old_map_nv);assert_eq!(root_nv.value,old_root_nv);
        {
            let mut s=BlockSlots::new(&mut map_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,512).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,512).unwrap();
            let mut a=Allocator::restore(0,512,&pool.snapshot().unwrap()).unwrap();
            a.set_policy(1,soso_storage_pool::Policy{limit:512,guarantee:0}).unwrap();
            pool.publish(constrained,a,&[]).unwrap();
        }
        // Repeat from the exact same durable image. A physical cut may
        // leave a pool-map prefix; the catalog root remains old until
        // its separate authenticated CAS. Root NV cuts select old/new.
        let baseline=disk.data().to_vec();let baseline_map=map_slots.data().to_vec();
        let baseline_root=root_slots.data().to_vec();let map_nv=nv.value;
        for (io_cut,root_cut) in [(0usize,0u8),(1,0),(31,0),(34,0),(40,0),(0,1),(0,2)]{
            disk.data_mut().copy_from_slice(&baseline);
            map_slots.data_mut().copy_from_slice(&baseline_map);
            root_slots.data_mut().copy_from_slice(&baseline_root);
            nv.value=map_nv;nv.fail=0;root_nv.value=old_root_nv;root_nv.fail=root_cut;
            {
                let mut s=BlockSlots::new(&mut map_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,512).unwrap();
                let mut pool=Dynamic::open(DynamicCut{disk:&mut disk,step:0,cut:io_cut},
                    auth,device,POOL,0,512).unwrap();
                let mut rs=BlockSlots::new(&mut root_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut root_nv,&mut rs,Domain::Root,root_binding).unwrap();
                let mut root=nv_root::Authority::new(j,nv_root::Config{request,initial:INITIAL}).unwrap();
                let (mut dev,mut root)=encrypted_storage::pooled::attach(&mut pool,&mut root,request).unwrap();
                let mut storage=Storage::attach_current(&mut dev,&mut root).unwrap();
                let result=storage.create_catalog_file(&mut root,&key,1,"large",permissions,1,
                    &content,geometry.slots(),0);
                assert_eq!(result.is_ok(),io_cut==0 && root_cut==0);
            }
            root_nv.fail=0;
            let mut s=BlockSlots::new(&mut map_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,512).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,512).unwrap();
            let mut rs=BlockSlots::new(&mut root_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut root_nv,&mut rs,Domain::Root,root_binding).unwrap();
            let mut root=nv_root::Authority::new(j,nv_root::Config{request,initial:INITIAL}).unwrap();
            let committed=io_cut==0 && root_cut!=1;
            let pin=root.current().unwrap();
            assert_eq!(pin.generation,root_before.generation+u64::from(committed));
            if !committed{assert_eq!(pin,root_before);}
            let (mut dev,mut root)=encrypted_storage::pooled::attach(&mut pool,&mut root,request).unwrap();
            let mut storage=Storage::attach_current(&mut dev,&mut root).unwrap();
            storage.verify_current(&key,geometry.slots()).unwrap();
            let id=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
            let mut view=encrypted_storage::read_view::ReadView::open(&mut storage,&mut root,&key,id,1,geometry.slots()).unwrap();
            let mut out=alloc::vec![0u8;content.len()];
            let read=view.read("/large",0,&mut out);
            if committed{
                assert_eq!(read.unwrap(),content.len());assert_eq!(out,content);
            }else{assert!(read.is_err());}
        }
    }

    #[test]
    fn dynamic_pool_sequence_admits_all_batches_before_writing(){
        use soso_storage_pool::commit::authenticated::dynamic::{self,Dynamic};
        let device=[10;32];let owner=[11;32];
        let mut disk=MemBlockDevice::new(64);
        let mut nv=Nv::new(Domain::DynamicPool,owner);
        let mut slots=MemBlockDevice::new(2);
        let a=Allocator::new(0,64).unwrap();
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
            let pin=dynamic::initial_pin(&auth,device,POOL,&a).unwrap();
            auth.initialize_on_device(&mut disk,INITIAL,digest(&pin.encode().unwrap()),pin,&a).unwrap();
        }
        let (loc,before);
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,64).unwrap();
            loc=pool.create_encrypted([12;32],128,0,0).unwrap();
            before=pool.pin().unwrap();
        }
        let original=disk.data().to_vec();let nv_before=nv.value;
        let x=[0x41;BLOCK_SIZE];let y=[0x42;BLOCK_SIZE];
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,64).unwrap();
            {
                let mut dev=pool.borrow_encrypted(loc).unwrap();
                // First batch fits; a later batch has more holes than
                // physical blocks. The first must not reach disk or NV.
                let too_large:Vec<_>=(1..=64).map(|n|(n,&y)).collect();
                assert!(dev.write_sequence(&[&[(0,&x)],&too_large]).is_err());
                assert!(dev.write_sequence(&[&[(0,&x)],&[(1,&y),(1,&x)]]).is_err());
                let addresses:Vec<_>=(1..=64).collect();
                assert!(dev.begin_write_sequence(&[&[0],&addresses]).is_err());
                assert!(dev.begin_write_sequence(&[&[0],&[1,1]]).is_err());
                let mut out=[0xff;BLOCK_SIZE];dev.read_block(0,&mut out).unwrap();
                assert_eq!(out,[0;BLOCK_SIZE]);
            }
            assert_eq!(pool.pin().unwrap(),before);
        }
        assert_eq!(nv.value,nv_before);assert_eq!(disk.data(),original.as_slice());
        let selected;
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,64).unwrap();
            {
                let mut dev=pool.borrow_encrypted(loc).unwrap();
                assert!(dev.begin_write_sequence(&[&[0,2],&[],&[0,4]]).unwrap());
                dev.write_block_batch(&[(0,&x),(2,&x)]).unwrap();
                dev.write_block_batch(&[(0,&y),(4,&y)]).unwrap();
                dev.flush().unwrap();
                dev.finish_write_sequence().unwrap();
            }
            selected=pool.pin().unwrap();
            assert_eq!(selected.map.generation,before.map.generation+2);
        }
        let mut s=BlockSlots::new(&mut slots).unwrap();
        let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
        let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,64).unwrap();
        let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,64).unwrap();
        assert_eq!(pool.pin().unwrap(),selected);
        {
            // A mismatching batch must not publish. The loan is fenced;
            // dropping it permits a fresh loan of the still-selected map.
            let mut dev=pool.borrow_encrypted(loc).unwrap();
            assert!(dev.begin_write_sequence(&[&[3]]).unwrap());
            assert!(dev.write_block(5,&x).is_err());
            assert!(dev.finish_write_sequence().is_err());
        }
        assert_eq!(pool.pin().unwrap(),selected);
        let mut dev=pool.borrow_encrypted(loc).unwrap();
        for (n,value) in [(0,y),(1,[0;BLOCK_SIZE]),(2,x),(3,[0;BLOCK_SIZE]),(4,y),(5,[0;BLOCK_SIZE])]{
            let mut out=[0;BLOCK_SIZE];dev.read_block(n,&mut out).unwrap();assert_eq!(out,value);
        }
    }

    #[test]
    fn dynamic_pool_classified_registries_and_encrypted_cow_share_map(){
        use soso_storage_pool::commit::authenticated::{
            dynamic::{self,Dynamic},RegistryAllocation,
            classified::{RegistryPool,EncryptedPool}};
        let device=[10;32];let owner=[11;32];
        let mut disk=MemBlockDevice::new(96);
        let mut nv=Nv::new(Domain::DynamicPool,owner);
        let mut slots=MemBlockDevice::new(2);
        let a=Allocator::new(0,96).unwrap();
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,96).unwrap();
            let pin=dynamic::initial_pin(&auth,device,POOL,&a).unwrap();
            auth.initialize_on_device(&mut disk,INITIAL,digest(&pin.encode().unwrap()),pin,&a).unwrap();
        }
        let registry;let encrypted;
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,96).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,96).unwrap();
            let pin=pool.pin().unwrap();
            let forged=RegistryAllocation{pool:POOL,owner:device,birth:1,
                volume:pin.bank_volume,blocks:pin.bank_blocks};
            assert!(RegistryPool::read_registry(&mut pool,forged,1).is_err());
            assert!(RegistryPool::stage_registry(&mut pool,device,b"metadata").is_err());
            assert!(RegistryPool::reclaim_registries(&mut pool,device,None).is_err());
            assert!(EncryptedPool::create_encrypted(&mut pool,device,8,2,0).is_err());
            let dead=RegistryPool::stage_registry(&mut pool,QUOTA,b"old").unwrap();
            registry=RegistryPool::stage_registry(&mut pool,QUOTA,b"new").unwrap();
            assert_eq!(RegistryPool::reclaim_registries(&mut pool,QUOTA,Some(registry)).unwrap(),dead.blocks);
            assert!(RegistryPool::read_registry(&mut pool,dead,3).is_err());
            encrypted=EncryptedPool::create_encrypted(&mut pool,[12;32],32,12,2).unwrap();
            let before=RegistryPool::pin(&pool).unwrap();
            {
                let mut dev=EncryptedPool::borrow_encrypted(&mut pool,encrypted).unwrap();
                dev.write_block_batch(&[(0,&[0x41;BLOCK_SIZE]),(1,&[0x42;BLOCK_SIZE])]).unwrap();
            }
            assert_eq!(RegistryPool::pin(&pool).unwrap().generation,before.generation+1);
            let mut out=[0;BLOCK_SIZE];
            assert!(pool.read(encrypted.volume,0,&mut out).is_err());
            assert!(pool.read(registry.volume,0,&mut out).is_err());
            let pin=pool.pin().unwrap();
            let mut a=Allocator::restore(0,96,&pool.snapshot().unwrap()).unwrap();
            a.release_range(encrypted.volume,0,1).unwrap();
            assert!(pool.publish(pin,a,&[]).is_err());
            assert_eq!(pool.pin().unwrap(),pin);
        }
        {
            let mut s=BlockSlots::new(&mut slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
            let auth=crate::nv_dynamic::Authority::new(j,device,POOL,0,96).unwrap();
            let mut pool=Dynamic::open(Borrowed(&mut disk),auth,device,POOL,0,96).unwrap();
            assert_eq!(RegistryPool::read_registry(&mut pool,registry,3).unwrap(),b"new");
            let mut dev=EncryptedPool::borrow_encrypted(&mut pool,encrypted).unwrap();
            let mut out=[0;BLOCK_SIZE];
            dev.read_block(0,&mut out).unwrap();assert_eq!(out,[0x41;BLOCK_SIZE]);
            dev.read_block(1,&mut out).unwrap();assert_eq!(out,[0x42;BLOCK_SIZE]);
        }
    }

    #[test]
    fn dynamic_pool_location_nv_grows_reuses_and_recovers_exact_bank(){
        use soso_storage_pool::commit::authenticated::dynamic::{self,Dynamic};
        use soso_storage_pool::device::lease::DeviceLease;
        let device=[10;32];let owner=[11;32];
        for cut in 0..=2{
            let mut disk=MemBlockDevice::new(532);
            disk.data_mut()[2*BLOCK_SIZE..16*BLOCK_SIZE].fill(0xa5);
            disk.data_mut()[530*BLOCK_SIZE..].fill(0x5a);
            let mut nv=Nv::new(Domain::DynamicPool,owner);
            // One disk with a bounded data/metadata region and isolated
            // NV journal slots, all under the same exclusive lease.
            let mut base=Allocator::new(16,514).unwrap();
            base.create_volume(1,514).unwrap();
            let first;
            {
                let mut lease=DeviceLease::new(&mut disk,532).unwrap();
                let (region,extra)=lease.split_dynamic(16,514,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
                let mut auth=crate::nv_dynamic::Authority::new(j,device,POOL,16,514).unwrap();
                first=dynamic::initial_pin(&auth,device,POOL,&base).unwrap();
                let mut region=region;
                auth.initialize_on_device(&mut region,INITIAL,digest(&first.encode().unwrap()),first,&base).unwrap();
            }
            let old;
            {
                let mut lease=DeviceLease::new(&mut disk,532).unwrap();
                let (region,extra)=lease.split_dynamic(16,514,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,16,514).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,532,16,514).unwrap();
                assert_eq!(pool.pin().unwrap(),first);
                let mut a=Allocator::restore(16,514,&pool.snapshot().unwrap()).unwrap();
                a.allocate(1,0,1,1).unwrap();
                old=pool.publish(first,a,&[NewBlock{volume:1,logical:0,data:&[0x41;BLOCK_SIZE]}]).unwrap();
                assert_ne!(old.bank_start,first.bank_start);
            }
            let from=old.bank_start as usize*BLOCK_SIZE;
            let to=from+old.bank_blocks as usize*BLOCK_SIZE;
            let source=disk.data()[from..to].to_vec();
            nv.fail=cut;
            {
                let mut lease=DeviceLease::new(&mut disk,532).unwrap();
                let (region,extra)=lease.split_dynamic(16,514,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,16,514).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,532,16,514).unwrap();
                let mut a=Allocator::restore(16,514,&pool.snapshot().unwrap()).unwrap();
                // More than one page of canonical extent records.
                for i in 1..=180{a.allocate(1,i*2,1,1).unwrap();}
                a.release_range(1,0,1).unwrap();
                let result=pool.publish(old,a,&[NewBlock{volume:1,logical:2,data:&[0x42;BLOCK_SIZE]}]);
                assert_eq!(result.is_ok(),cut==0);
                if cut!=0{assert!(pool.pin().is_err());}
            }
            assert_eq!(&disk.data()[from..to],source.as_slice());
            nv.fail=0;
            {
                let mut lease=DeviceLease::new(&mut disk,532).unwrap();
                let (region,extra)=lease.split_dynamic(16,514,&[(0,2)]).unwrap();
                let mut slots=extra.into_iter().next().unwrap();
                let mut s=BlockSlots::new(&mut slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut nv,&mut s,Domain::DynamicPool,owner).unwrap();
                let auth=crate::nv_dynamic::Authority::new(j,device,POOL,16,514).unwrap();
                let mut pool=Dynamic::open_leased(region,auth,device,POOL,532,16,514).unwrap();
                let pin=pool.pin().unwrap();let mut out=[0;BLOCK_SIZE];
                assert_eq!(pin.map.generation,old.map.generation+u64::from(cut!=1));
                assert_eq!(pin.bank_blocks,if cut==1{1}else{2});
                pool.read(1,0,&mut out).unwrap();assert_eq!(out,[if cut==1{0x41}else{0};BLOCK_SIZE]);
                pool.read(1,2,&mut out).unwrap();assert_eq!(out,[if cut==1{0}else{0x42};BLOCK_SIZE]);
                assert!(pool.read(pin.bank_volume,0,&mut out).is_err());
                let mut a=Allocator::restore(16,514,&pool.snapshot().unwrap()).unwrap();
                a.release_range(pin.bank_volume,0,1).unwrap();
                assert!(pool.publish(pin,a,&[]).is_err());
                assert_eq!(pool.pin().unwrap(),pin);
                // Old bank is reusable after the exact location commits.
                if cut!=1{
                    let mut a=Allocator::restore(16,514,&pool.snapshot().unwrap()).unwrap();
                    a.release_range(1,0,514).unwrap();
                    let small=pool.publish(pin,a,&[]).unwrap();
                    assert_eq!(small.bank_blocks,1);
                }
            }
            assert!(disk.data()[2*BLOCK_SIZE..16*BLOCK_SIZE].iter().all(|b|*b==0xa5));
            assert!(disk.data()[530*BLOCK_SIZE..].iter().all(|b|*b==0x5a));
        }
    }

    #[test]
    fn rotating_pool_real_nv_selectors_publish_quota_on_one_device(){
        use soso_storage_pool::{device::lease::{DeviceLease,IncrementalGeometry},
            commit::authenticated::delta::log::{self,data::rotation::{BankPin,Rotating}}};
        let mut disk=MemBlockDevice::new(180);
        let mut map=Nv::new(Domain::PoolMap,MAP);
        let mut selector=Nv::new(Domain::PoolLog,[9;32]);
        let mut quota=Nv::new(Domain::Quota,QUOTA);
        let layout=IncrementalGeometry::new(180,[(0,8),(8,8)],(16,128)).unwrap();
        let binding=[10;32];
        let mut lease=DeviceLease::new(&mut disk,180).unwrap();
        assert!(lease.split_incremental(layout,&[(7,2)]).is_err());
        let (mut banks,data,extra)=lease.split_incremental(layout,&[(144,2),(146,2),(148,2)]).unwrap();
        let mut extra=extra.into_iter();
        let mut ms=extra.next().unwrap();let mut bs=extra.next().unwrap();let mut qs=extra.next().unwrap();
        let mut ms=BlockSlots::new(&mut ms).unwrap();
        let j=nv_checkpoint::Journal::new(&mut map,&mut ms,Domain::PoolMap,MAP).unwrap();
        let mut ma=Authority::new(j,POOL).unwrap();
        let a=Allocator::new(16,128).unwrap();
        let pin=commit::authenticated::initial_pin(&ma,POOL,&a,4096).unwrap();
        ma.initialize(INITIAL,digest(&pin.encode().unwrap()),pin).unwrap();
        log::seed(&mut banks[0],&mut ma,&a,4096).unwrap();
        let mut bs=BlockSlots::new(&mut bs).unwrap();
        let j=nv_checkpoint::Journal::new(&mut selector,&mut bs,Domain::PoolLog,[9;32]).unwrap();
        let mut ba=crate::nv_log::Authority::new(j,binding,POOL).unwrap();
        let first=BankPin{binding,revision:1,bank:0,base:pin};
        ba.initialize(INITIAL,digest(&first.encode().unwrap()),first).unwrap();
        let mut pool=Rotating::open(banks,data,ma,ba,binding,POOL,16,128,4096).unwrap();
        let mut qs=BlockSlots::new(&mut qs).unwrap();
        let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
        let mut ledger=PoolQuota::new(j,POOL,ID,verify).unwrap();
        let p=policy(1,101);let sig=signed(&p);
        let auth=ledger.prepare_initial(&sig,&p).unwrap();
        ledger.initialize(&mut pool,INITIAL,auth,&sig,&p).unwrap();
        for revision in 2..=5{
            let p=policy(revision,102);
            ledger.publish(&mut pool,revision-1,&signed(&p),&p,|_|Ok(())).unwrap();
            ledger.reclaim(&mut pool).unwrap();
        }
        assert!(pool.bank().unwrap().revision>1);
        assert_eq!(ledger.recover(&mut pool).unwrap(),(5,policy(5,102)));
    }


    #[test]
    fn rotating_pool_quota_arena_migration_checks_both_banks_and_keeps_source(){
        use crate::{capacity::{ArenaLease,RegistryArena,RegistrySlots},quota_registry::QuotaRegistry};
        use soso_storage_pool::{device::lease::{DeviceLease,IncrementalGeometry},
            commit::authenticated::delta::log::{self,data::rotation::{BankPin,Rotating}}};
        let mut disk=MemBlockDevice::new(180);
        let mut map=Nv::new(Domain::PoolMap,MAP);
        let mut selector=Nv::new(Domain::PoolLog,[9;32]);
        let mut quota=Nv::new(Domain::Quota,QUOTA);
        let layout=IncrementalGeometry::new(180,[(0,8),(8,8)],(16,128)).unwrap();
        let raw=Pool{identity:[7;32],device_blocks:180,start:150,blocks:10};
        let arena=RegistryArena::new_quota(raw,160,16,148,ID).unwrap();
        let p=policy(1,101);
        let next=SharedVolumePolicy::new(ID,2,p.entries().to_vec()).unwrap();
        let binding=[10;32];
        let old_source;
        {
            let mut lease=DeviceLease::new(&mut disk,180).unwrap();
            let (mut banks,data,extra)=lease.split_incremental(layout,
                &[(144,2),(146,2),(148,2),(160,16)]).unwrap();
            let mut extra=extra.into_iter();
            let mut ms=extra.next().unwrap();let mut bs=extra.next().unwrap();
            let mut qs=extra.next().unwrap();let mut source=extra.next().unwrap().into_absolute();
            let mut ms=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut ms,Domain::PoolMap,MAP).unwrap();
            let mut ma=Authority::new(j,POOL).unwrap();
            let a=Allocator::new(16,128).unwrap();
            let pin=commit::authenticated::initial_pin(&ma,POOL,&a,4096).unwrap();
            ma.initialize(INITIAL,digest(&pin.encode().unwrap()),pin).unwrap();
            log::seed(&mut banks[0],&mut ma,&a,4096).unwrap();
            let mut bs=BlockSlots::new(&mut bs).unwrap();
            let j=nv_checkpoint::Journal::new(&mut selector,&mut bs,Domain::PoolLog,[9;32]).unwrap();
            let mut ba=crate::nv_log::Authority::new(j,binding,POOL).unwrap();
            let first=BankPin{binding,revision:1,bank:0,base:pin};
            ba.initialize(INITIAL,digest(&first.encode().unwrap()),first).unwrap();
            let mut pool=Rotating::open(banks,data,ma,ba,binding,POOL,16,128,4096).unwrap();
            let mut qs=BlockSlots::new(&mut qs).unwrap();
            let mut source_lease=ArenaLease::new(arena,&mut source).unwrap();
            let location;
            {
                let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
                let mut legacy=QuotaRegistry::new(j,arena,verify).unwrap();
                location=legacy.initial_region(101).unwrap();
                let sig=signed(&p);
                let auth=legacy.prepare_initial(location,sig.clone(),&p).unwrap();
                let mut store=source_lease.open(location).unwrap();
                legacy.initialize(INITIAL,auth,location,sig,&p,&mut store).unwrap();
                old_source=store.read(0,p.encode().unwrap().len()).unwrap();
            }
            let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
            let mut ledger=PoolQuota::new(j,POOL,ID,verify).unwrap();
            let mut store=source_lease.open(location).unwrap();
            let before=pool.pin().unwrap();
            for wrong in [
                IncrementalGeometry::new(180,[(0,8),(168,8)],(16,128)).unwrap(),
                IncrementalGeometry::new(180,[(0,8),(148,2)],(16,128)).unwrap(),
                IncrementalGeometry::new(180,[(0,8),(150,8)],(16,128)).unwrap(),
                IncrementalGeometry::new(181,[(0,8),(8,8)],(16,128)).unwrap(),
                IncrementalGeometry::new(180,[(0,8),(8,8)],(16,127)).unwrap(),
            ]{
                assert!(ledger.migrate_arena_incremental(&mut pool,wrong,arena,&mut store,
                    1,&signed(&next),&next).is_err());
                assert_eq!(pool.pin().unwrap(),before);
            }
            let changed=policy(2,101);
            assert!(ledger.migrate_arena_incremental(&mut pool,layout,arena,&mut store,
                1,&signed(&changed),&changed).is_err());
            assert_eq!(pool.pin().unwrap(),before);
            assert_eq!(ledger.migrate_arena_incremental(&mut pool,layout,arena,&mut store,
                1,&signed(&next),&next).unwrap(),2);
            assert_eq!(ledger.recover(&mut pool).unwrap(),(2,next.clone()));
            assert!(ledger.migrate_arena_incremental(&mut pool,layout,arena,&mut store,
                1,&signed(&next),&next).is_err());
            assert_eq!(store.read(0,p.encode().unwrap().len()).unwrap(),old_source);
            assert_eq!(old_source,p.encode().unwrap());
        }
    }

    #[test]
    fn rotating_pool_quota_arena_migration_recovers_three_authorities(){
        use crate::{capacity::{ArenaLease,RegistryArena,RegistrySlots},quota_registry::QuotaRegistry};
        use soso_storage_pool::{device::lease::{DeviceLease,IncrementalGeometry},
            commit::authenticated::delta::log::{self,data::rotation::{BankPin,Rotating}}};
        for cut in 0..=6{
        let mut disk=MemBlockDevice::new(180);
        let mut map=Nv::new(Domain::PoolMap,MAP);
        let mut selector=Nv::new(Domain::PoolLog,[9;32]);
        let mut quota=Nv::new(Domain::Quota,QUOTA);
        let layout=IncrementalGeometry::new(180,[(0,8),(8,8)],(16,128)).unwrap();
        let raw=Pool{identity:[7;32],device_blocks:180,start:150,blocks:10};
        let arena=RegistryArena::new_quota(raw,160,16,148,ID).unwrap();
        let p=policy(1,101);
        let next=SharedVolumePolicy::new(ID,2,p.entries().to_vec()).unwrap();
        let physical=[10;32];
        let binding=digest(&layout.binding_material(physical,POOL,4096).unwrap());

        let location;
        {
            let mut lease=DeviceLease::new(&mut disk,180).unwrap();
            let (mut banks,data,extra)=lease.split_incremental(layout,
                &[(144,2),(146,2),(148,2),(160,16)]).unwrap();
            let mut extra=extra.into_iter();
            let mut ms=extra.next().unwrap();let mut bs=extra.next().unwrap();
            let mut qs=extra.next().unwrap();let mut source=extra.next().unwrap().into_absolute();
            let mut ms=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut ms,Domain::PoolMap,MAP).unwrap();
            let mut ma=Authority::new(j,POOL).unwrap();
            let a=Allocator::new(16,128).unwrap();
            let pin=commit::authenticated::initial_pin(&ma,POOL,&a,4096).unwrap();
            ma.initialize(INITIAL,digest(&pin.encode().unwrap()),pin).unwrap();
            log::seed(&mut banks[0],&mut ma,&a,4096).unwrap();
            let mut bs=BlockSlots::new(&mut bs).unwrap();
            let j=nv_checkpoint::Journal::new(&mut selector,&mut bs,Domain::PoolLog,[9;32]).unwrap();
            let mut ba=crate::nv_log::Authority::new(j,binding,POOL).unwrap();
            let first=BankPin{binding,revision:1,bank:0,base:pin};
            ba.initialize(INITIAL,digest(&first.encode().unwrap()),first).unwrap();
            let mut pool=Rotating::open_leased(banks,data,ma,ba,layout,physical,POOL,4096).unwrap();
            let mut qs=BlockSlots::new(&mut qs).unwrap();
            let mut source_lease=ArenaLease::new(arena,&mut source).unwrap();
            
            {
                let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
                let mut legacy=QuotaRegistry::new(j,arena,verify).unwrap();
                location=legacy.initial_region(101).unwrap();
                let sig=signed(&p);
                let auth=legacy.prepare_initial(location,sig.clone(),&p).unwrap();
                let mut store=source_lease.open(location).unwrap();
                legacy.initialize(INITIAL,auth,location,sig,&p,&mut store).unwrap();

            }

            // Fill the active log with ordinary allocations, so staging
            // the migrated registry must first rotate the metadata bank.
            for id in 1..=3{
                let pin=pool.pin().unwrap();
                let mut a=Allocator::restore(16,128,&pool.snapshot().unwrap()).unwrap();
                a.create_volume(id,8).unwrap();
                pool.publish(pin,a,&[]).unwrap();
            }
            assert_eq!(pool.bank().unwrap().revision,1);
        }
        let source_bytes=disk.data()[160*BLOCK_SIZE..176*BLOCK_SIZE].to_vec();
        // 1/2 = selector CAS, 3/4 = map CAS, 5/6 = quota CAS.
        if cut<=2{selector.fail=cut;}else if cut<=4{map.fail=cut-2;}else{quota.fail=cut-4;}
        {
            let mut lease=DeviceLease::new(&mut disk,180).unwrap();
            let (banks,data,extra)=lease.split_incremental(layout,
                &[(144,2),(146,2),(148,2),(160,16)]).unwrap();
            let mut extra=extra.into_iter();
            let mut ms=extra.next().unwrap();let mut bs=extra.next().unwrap();
            let mut qs=extra.next().unwrap();let mut source=extra.next().unwrap().into_absolute();
            let mut ms=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut ms,Domain::PoolMap,MAP).unwrap();
            let ma=Authority::new(j,POOL).unwrap();
            let mut bs=BlockSlots::new(&mut bs).unwrap();
            let j=nv_checkpoint::Journal::new(&mut selector,&mut bs,Domain::PoolLog,[9;32]).unwrap();
            let ba=crate::nv_log::Authority::new(j,binding,POOL).unwrap();
            let mut pool=Rotating::open_leased(banks,data,ma,ba,layout,physical,POOL,4096).unwrap();
            let mut qs=BlockSlots::new(&mut qs).unwrap();
            let mut source_lease=ArenaLease::new(arena,&mut source).unwrap();

            let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
            let mut ledger=PoolQuota::new(j,POOL,ID,verify).unwrap();
            let mut store=source_lease.open(location).unwrap();
            assert_eq!(ledger.migrate_arena_incremental(&mut pool,layout,arena,&mut store,
                1,&signed(&next),&next).is_ok(),cut==0,"cut={cut}");
            if cut!=0{assert!(ledger.reclaim(&mut pool).is_err());}
        }
        selector.fail=0;map.fail=0;quota.fail=0;
        {
            let mut lease=DeviceLease::new(&mut disk,180).unwrap();
            let (banks,data,extra)=lease.split_incremental(layout,
                &[(144,2),(146,2),(148,2),(160,16)]).unwrap();
            let mut extra=extra.into_iter();
            let mut ms=extra.next().unwrap();let mut bs=extra.next().unwrap();
            let mut qs=extra.next().unwrap();let mut source=extra.next().unwrap().into_absolute();
            let mut ms=BlockSlots::new(&mut ms).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut ms,Domain::PoolMap,MAP).unwrap();
            let ma=Authority::new(j,POOL).unwrap();
            let mut bs=BlockSlots::new(&mut bs).unwrap();
            let j=nv_checkpoint::Journal::new(&mut selector,&mut bs,Domain::PoolLog,[9;32]).unwrap();
            let ba=crate::nv_log::Authority::new(j,binding,POOL).unwrap();
            let mut pool=Rotating::open_leased(banks,data,ma,ba,layout,physical,POOL,4096).unwrap();
            let mut qs=BlockSlots::new(&mut qs).unwrap();
            let mut source_lease=ArenaLease::new(arena,&mut source).unwrap();

            let mut store=source_lease.open(location).unwrap();
            if !matches!(cut,0|6){
                // Old quota NV must still select the legacy arena.
                {
                    let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
                    let mut legacy=QuotaRegistry::new(j,arena,verify).unwrap();
                    assert_eq!(legacy.recover(&mut store).unwrap().1,p);
                }
                let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
                let mut ledger=PoolQuota::new(j,POOL,ID,verify).unwrap();
                assert_eq!(ledger.migrate_arena_incremental(&mut pool,layout,arena,&mut store,
                    1,&signed(&next),&next).unwrap(),2);
            }
            let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
            let mut ledger=PoolQuota::new(j,POOL,ID,verify).unwrap();
            assert_eq!(ledger.recover(&mut pool).unwrap(),(2,next.clone()));
            ledger.reclaim(&mut pool).unwrap();
            assert_eq!(owner_count(&pool.snapshot().unwrap(),QUOTA),1);
            assert!(ledger.migrate_arena_incremental(&mut pool,layout,arena,&mut store,
                1,&signed(&next),&next).is_err());
        }
        assert_eq!(&disk.data()[160*BLOCK_SIZE..176*BLOCK_SIZE],source_bytes.as_slice());
        }
    }

    #[test]
    fn pooled_encrypted_catalog_uses_independent_root_nv_and_map_floor(){
        use crate::{encrypted_storage::{self,GenesisRequest,Storage},nv_root,
            block::DataKey};
        use sosofs::layout::InodePermissions;
        let mut disk=MemBlockDevice::new(512);
        let mut map=Nv::new(Domain::PoolMap,MAP);
        let mut map_slots=MemBlockDevice::new(2);
        let mut root=Nv::new(Domain::Root,[8;32]);
        let mut root_slots=MemBlockDevice::new(2);
        initialize_pool(&mut disk,&mut map,&mut map_slots);
        let request=GenesisRequest{device:[9;16],binding:[10;32],key_epoch:1,
            layout:Layout::Pairs,physical_blocks:64};
        let key=DataKey::generate(request.device,request.binding,1).unwrap();
        let loc;
        {
            let g=geometry();
            let mut m=BlockSlots::new(&mut map_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut m,Domain::PoolMap,MAP).unwrap();
            let mut pool=AuthenticatedSession::open(Adapter::new(Borrowed(&mut disk),g).unwrap(),
                Authority::new(j,POOL).unwrap(),POOL,g.data_start(),g.data_blocks()).unwrap();
            let mut rs=BlockSlots::new(&mut root_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut root,&mut rs,Domain::Root,[8;32]).unwrap();
            let mut ra=nv_root::Authority::new(j,nv_root::Config{request,initial:INITIAL}).unwrap();
            let (allocation,pin)=encrypted_storage::pooled::provision(&mut pool,&mut ra,&key,
                request,48,2,InodePermissions{uid:0,gid:0,mode:0o755}).unwrap();
            loc=allocation;
            assert_eq!(pin.generation,1);
            assert_eq!(loc.floor,2);
            let (mut device,mut root)=encrypted_storage::pooled::attach(&mut pool,&mut ra,request).unwrap();
            let mut storage=Storage::attach_current(&mut device,&mut root).unwrap();
            storage.create_catalog_file(&mut root,&key,1,"test",
                InodePermissions{uid:0,gid:0,mode:0o644},1,b"pool",64,2).unwrap();
        }
        {
            let g=geometry();
            let mut m=BlockSlots::new(&mut map_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut m,Domain::PoolMap,MAP).unwrap();
            let mut pool=AuthenticatedSession::open(Adapter::new(Borrowed(&mut disk),g).unwrap(),
                Authority::new(j,POOL).unwrap(),POOL,g.data_start(),g.data_blocks()).unwrap();
            assert_eq!(pool.encrypted_allocation(loc.owner).unwrap(),loc);
            assert_eq!(pool.reclaim_registries(loc.owner,None).unwrap(),0);
            let mut rs=BlockSlots::new(&mut root_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut root,&mut rs,Domain::Root,[8;32]).unwrap();
            let mut ra=nv_root::Authority::new(j,nv_root::Config{request,initial:INITIAL}).unwrap();
            let (mut device,mut root)=encrypted_storage::pooled::attach(&mut pool,&mut ra,request).unwrap();
            let mut storage=Storage::attach_current(&mut device,&mut root).unwrap();
            use crate::encrypted_storage::read_view::ReadView;
            let id=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
            let mut view=ReadView::open(&mut storage,&mut root,&key,id,1,64).unwrap();
            let mut out=[0;4];assert_eq!(view.read("/test",0,&mut out).unwrap(),4);
            assert_eq!(&out,b"pool");
        }
    }

    #[test]
    fn pooled_quota_arena_migration_requires_exact_signed_successor(){
        use crate::{capacity::{ArenaLease,RegistryArena},quota_registry::QuotaRegistry};
        let mut disk=MemBlockDevice::new(512);
        let mut old_disk=MemBlockDevice::new(512);
        let mut map=Nv::new(Domain::PoolMap,MAP);
        let mut quota=Nv::new(Domain::Quota,QUOTA);
        let mut map_slots=MemBlockDevice::new(2);
        let mut quota_slots=MemBlockDevice::new(2);
        initialize_pool(&mut disk,&mut map,&mut map_slots);
        let arena=RegistryArena::new_quota(Pool{blocks:300,..reservations()},428,20,448,ID).unwrap();
        let p=policy(1,101);
        let location;
        {
            let mut qs=BlockSlots::new(&mut quota_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
            let mut legacy=QuotaRegistry::new(j,arena,verify).unwrap();
            location=legacy.initial_region(101).unwrap();
            let sig=signed(&p);
            let auth=legacy.prepare_initial(location,sig.clone(),&p).unwrap();
            let mut lease=ArenaLease::new(arena,&mut old_disk).unwrap();
            let mut store=lease.open(location).unwrap();
            legacy.initialize(INITIAL,auth,location,sig,&p,&mut store).unwrap();
        }
        let old=old_disk.data().to_vec();
        let next=SharedVolumePolicy::new(ID,2,p.entries().to_vec()).unwrap();
        {
            let g=geometry();
            let mut ms=BlockSlots::new(&mut map_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut map,&mut ms,Domain::PoolMap,MAP).unwrap();
            let mut pool=AuthenticatedSession::open(Adapter::new(Borrowed(&mut disk),g).unwrap(),
                Authority::new(j,POOL).unwrap(),POOL,g.data_start(),g.data_blocks()).unwrap();
            let mut qs=BlockSlots::new(&mut quota_slots).unwrap();
            let j=nv_checkpoint::Journal::new(&mut quota,&mut qs,Domain::Quota,QUOTA).unwrap();
            let mut ledger=PoolQuota::new(j,POOL,ID,verify).unwrap();
            let mut lease=ArenaLease::new(arena,&mut old_disk).unwrap();
            let mut store=lease.open(location).unwrap();
            let before=pool.pin().unwrap();
            let changed=policy(2,101);
            assert!(ledger.migrate_arena(&mut pool,g,arena,&mut store,1,&signed(&changed),&changed).is_err());
            assert_eq!(pool.pin().unwrap(),before);
            assert!(ledger.migrate_arena(&mut pool,g,arena,&mut store,1,&signed(&p),&next).is_err());
            assert_eq!(pool.pin().unwrap(),before);
            assert_eq!(ledger.migrate_arena(&mut pool,g,arena,&mut store,1,&signed(&next),&next).unwrap(),2);
            assert_eq!(ledger.recover(&mut pool).unwrap(),(2,next.clone()));
            assert!(ledger.migrate_arena(&mut pool,g,arena,&mut store,1,&signed(&next),&next).is_err());
        }
        assert_eq!(old_disk.data(),old.as_slice());
    }

    #[test]
    fn pooled_capacity_arena_migration_uses_same_nv_and_keeps_source(){
        use crate::capacity::{ArenaLease,Ledger,RegistryArena};
        use soso_storage_pool::device::lease::DeviceLease;
        for fail in [0,1,2]{
            let mut disk=MemBlockDevice::new(512);
            let mut map=Nv::new(Domain::PoolMap,MAP);
            let mut cap=Nv::new(Domain::Capacity,CAP);
            let g=geometry();
            let raw=Pool{blocks:300,..reservations()};
            let arena=RegistryArena::new(raw,428,20,448).unwrap();
            let r=Registry::new(raw,(1..=45).map(entry).collect()).unwrap();
            let loc=arena.initial_region(45).unwrap();
            // The same disk has independent pool, arena and NV regions.
            {
                let mut lease=DeviceLease::new(&mut disk,512).unwrap();
                let (pool_dev,views)=lease.split(g,&[(428,20),(448,2),(450,2)]).unwrap();
                let mut views=views.into_iter();
                let mut legacy_dev=views.next().unwrap().into_absolute();
                let mut cap_dev=views.next().unwrap();
                let mut map_dev=views.next().unwrap();
                let mut adapter=Adapter::new(pool_dev,g).unwrap();
                let alloc=Allocator::new(g.data_start(),g.data_blocks()).unwrap();
                adapter.initialize_empty(&alloc).unwrap();
                let mut ms=BlockSlots::new(&mut map_dev).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut ms,Domain::PoolMap,MAP).unwrap();
                let mut auth=Authority::new(j,POOL).unwrap();
                let pin=commit::authenticated::initial_pin(&auth,POOL,&alloc,g.payload_capacity()).unwrap();
                auth.initialize(INITIAL,digest(&pin.encode().unwrap()),pin).unwrap();
                let mut cs=BlockSlots::new(&mut cap_dev).unwrap();
                let j=nv_checkpoint::Journal::new(&mut cap,&mut cs,Domain::Capacity,CAP).unwrap();
                let mut arena_lease=ArenaLease::new(arena,&mut legacy_dev).unwrap();
                let mut store=arena_lease.open(loc).unwrap();
                let mut legacy=Ledger::new_external(j,raw,&mut store).unwrap();
                legacy.initialize(INITIAL,digest(&r.encode().unwrap()),&r).unwrap();
            }
            let old=disk.data()[428*BLOCK_SIZE..448*BLOCK_SIZE].to_vec();
            cap.fail=fail;
            {
                let mut lease=DeviceLease::new(&mut disk,512).unwrap();
                let (pool_dev,views)=lease.split(g,&[(428,20),(448,2),(450,2)]).unwrap();
                let mut views=views.into_iter();
                let mut legacy_dev=views.next().unwrap().into_absolute();
                let mut cap_dev=views.next().unwrap();
                let mut map_dev=views.next().unwrap();
                let mut ms=BlockSlots::new(&mut map_dev).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut ms,Domain::PoolMap,MAP).unwrap();
                let mut pool=AuthenticatedSession::open(Adapter::new(pool_dev,g).unwrap(),
                    Authority::new(j,POOL).unwrap(),POOL,g.data_start(),g.data_blocks()).unwrap();
                let mut cs=BlockSlots::new(&mut cap_dev).unwrap();
                let j=nv_checkpoint::Journal::new(&mut cap,&mut cs,Domain::Capacity,CAP).unwrap();
                let mut ledger=PoolLedger::new(j,POOL,raw,g).unwrap();
                let mut arena_lease=ArenaLease::new(arena,&mut legacy_dev).unwrap();
                let mut store=arena_lease.open(loc).unwrap();
                assert_eq!(ledger.migrate_arena(&mut pool,arena,&mut store,1).is_ok(),fail==0);
                if fail!=0{assert!(ledger.reclaim(&mut pool).is_err());}
            }
            cap.fail=0;
            {
                let mut lease=DeviceLease::new(&mut disk,512).unwrap();
                let (pool_dev,views)=lease.split(g,&[(428,20),(448,2),(450,2)]).unwrap();
                let mut views=views.into_iter();
                let mut legacy_dev=views.next().unwrap().into_absolute();
                let mut cap_dev=views.next().unwrap();
                let mut map_dev=views.next().unwrap();
                let mut ms=BlockSlots::new(&mut map_dev).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut ms,Domain::PoolMap,MAP).unwrap();
                let mut pool=AuthenticatedSession::open(Adapter::new(pool_dev,g).unwrap(),
                    Authority::new(j,POOL).unwrap(),POOL,g.data_start(),g.data_blocks()).unwrap();
                let mut cs=BlockSlots::new(&mut cap_dev).unwrap();
                let j=nv_checkpoint::Journal::new(&mut cap,&mut cs,Domain::Capacity,CAP).unwrap();
                let mut ledger=PoolLedger::new(j,POOL,raw,g).unwrap();
                let mut arena_lease=ArenaLease::new(arena,&mut legacy_dev).unwrap();
                let mut store=arena_lease.open(loc).unwrap();
                if fail==1{
                    // The old NV still selects the arena. Only an explicit
                    // reauthenticated migration can discard the orphan.
                    assert_eq!(ledger.migrate_arena(&mut pool,arena,&mut store,1).unwrap(),2);
                }
                assert_eq!(ledger.recover(&mut pool).unwrap(),(2,r.clone()));
                assert!(ledger.migrate_arena(&mut pool,arena,&mut store,1).is_err());
                assert_eq!(owner_count(&pool.snapshot().unwrap(),CAP),1);
            }
            assert_eq!(&disk.data()[428*BLOCK_SIZE..448*BLOCK_SIZE],old.as_slice());
        }
    }

    #[test]
    fn pooled_registries_recover_across_both_nv_domains_and_reclaim_only_owner(){
        // cut 1/2: pool map extend before/after; cut 3/4: quota extend
        // before/after; 0: both succeed. No reclaim before recovery.
        for cut in 0..=4{
            let mut disk=MemBlockDevice::new(512);
            disk.data_mut().fill(0xa5);
            // Adapter initialization requires the exact marker pair blank.
            disk.data_mut()[..4*BLOCK_SIZE].fill(0);
            let mut map=Nv::new(Domain::PoolMap,MAP);
            let mut cap=Nv::new(Domain::Capacity,CAP);
            let mut quota=Nv::new(Domain::Quota,QUOTA);
            let mut map_slots=MemBlockDevice::new(2);
            let mut cap_slots=MemBlockDevice::new(2);
            let mut quota_slots=MemBlockDevice::new(2);
            initialize_pool(&mut disk,&mut map,&mut map_slots);
            let old_quota;
            let old_cap;
            {
                let mut m=BlockSlots::new(&mut map_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut m,Domain::PoolMap,MAP).unwrap();
                let a=Authority::new(j,POOL).unwrap();
                let g=geometry();
                let mut pool=AuthenticatedSession::open(Adapter::new(Borrowed(&mut disk),g).unwrap(),
                    a,POOL,g.data_start(),g.data_blocks()).unwrap();
                let mut c=BlockSlots::new(&mut cap_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut cap,&mut c,Domain::Capacity,CAP).unwrap();
                let mut ledger=PoolLedger::new(j,POOL,reservations(),g).unwrap();
                let r=Registry::new(reservations(),(1..=45).map(entry).collect()).unwrap();
                let auth=ledger.prepare_initial(&r).unwrap();
                ledger.initialize(&mut pool,INITIAL,auth,&r).unwrap();
                // 45 -> 46 entries crosses one physical page.
                assert_eq!(ledger.register(&mut pool,1,entry(46)).unwrap().revision(),2);
                assert_eq!(ledger.reclaim(&mut pool).unwrap(),1);
                old_cap=locator(&pool.snapshot().unwrap(),CAP);
                assert_eq!(old_cap.blocks,2);
                let mut q=BlockSlots::new(&mut quota_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut quota,&mut q,Domain::Quota,QUOTA).unwrap();
                let mut ledger=PoolQuota::new(j,POOL,ID,verify).unwrap();
                let p=policy(1,101);let sig=signed(&p);
                let auth=ledger.prepare_initial(&sig,&p).unwrap();
                ledger.initialize(&mut pool,INITIAL,auth,&sig,&p).unwrap();
                old_quota=locator(&pool.snapshot().unwrap(),QUOTA);
                assert_eq!(old_quota.blocks,1);
            }
            if cut<=2{map.fail=cut;}else{quota.fail=cut-2;}
            {
                let mut m=BlockSlots::new(&mut map_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut m,Domain::PoolMap,MAP).unwrap();
                let a=Authority::new(j,POOL).unwrap();
                let g=geometry();
                let mut pool=AuthenticatedSession::open(Adapter::new(Borrowed(&mut disk),g).unwrap(),
                    a,POOL,g.data_start(),g.data_blocks()).unwrap();
                let mut q=BlockSlots::new(&mut quota_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut quota,&mut q,Domain::Quota,QUOTA).unwrap();
                let mut ledger=PoolQuota::new(j,POOL,ID,verify).unwrap();
                let p=policy(2,102);
                let result=ledger.publish(&mut pool,1,&signed(&p),&p,|_|Ok(()));
                assert_eq!(result.is_ok(),cut==0,"cut={cut}");
                if cut!=0{assert!(ledger.reclaim(&mut pool).is_err());}
            }
            map.fail=0;quota.fail=0;
            {
                let mut m=BlockSlots::new(&mut map_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut map,&mut m,Domain::PoolMap,MAP).unwrap();
                let a=Authority::new(j,POOL).unwrap();
                let g=geometry();
                let mut pool=AuthenticatedSession::open(Adapter::new(Borrowed(&mut disk),g).unwrap(),
                    a,POOL,g.data_start(),g.data_blocks()).unwrap();
                let mut q=BlockSlots::new(&mut quota_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut quota,&mut q,Domain::Quota,QUOTA).unwrap();
                let mut ledger=PoolQuota::new(j,POOL,ID,verify).unwrap();
                let committed=matches!(cut,0|4);
                assert_eq!(ledger.recover(&mut pool).unwrap(),
                    if committed{(2,policy(2,102))}else{(1,policy(1,101))});
                let snapshot=pool.snapshot().unwrap();
                assert_eq!(owner_count(&snapshot,QUOTA),if cut==1{1}else{2});
                assert_eq!(pool.read_registry(old_quota,policy(1,101).encode().unwrap().len()).unwrap(),
                    policy(1,101).encode().unwrap());
                let reclaimed=ledger.reclaim(&mut pool).unwrap();
                assert_eq!(reclaimed,if cut==1{0}else if committed{1}else{2});
                let snapshot=pool.snapshot().unwrap();
                assert_eq!(owner_count(&snapshot,QUOTA),1);
                assert_eq!(locator(&snapshot,CAP),old_cap);
                assert_eq!(pool.read_registry(old_quota,policy(1,101).encode().unwrap().len()).is_err(),committed);
                let mut out=[0;BLOCK_SIZE];
                pool.read(1,0,&mut out).unwrap();assert_eq!(out,[0xa6;BLOCK_SIZE]);
                let p=policy(if committed{3}else{2},103);
                ledger.publish(&mut pool,p.revision()-1,&signed(&p),&p,|_|Ok(())).unwrap();
                ledger.reclaim(&mut pool).unwrap();
                let live=locator(&pool.snapshot().unwrap(),QUOTA);
                assert_ne!(live.birth,old_quota.birth);
                assert!(pool.read_registry(old_quota,policy(1,101).encode().unwrap().len()).is_err());
                // Both domains still independently recover their selected
                // record after unrelated allocation/reclamation commits.
                let mut c=BlockSlots::new(&mut cap_slots).unwrap();
                let j=nv_checkpoint::Journal::new(&mut cap,&mut c,Domain::Capacity,CAP).unwrap();
                let mut ledger=PoolLedger::new(j,POOL,reservations(),g).unwrap();
                assert_eq!(ledger.grant(&mut pool,[46;16]).unwrap().revision(),2);
            }
            assert!(disk.data()[128*BLOCK_SIZE..].iter().all(|b|*b==0xa5));
        }
    }
}
