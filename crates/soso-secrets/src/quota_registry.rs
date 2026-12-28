//! Located quota registry with hybrid-signed policy and independent NV
//! freshness. This is a new explicitly provisioned profile, not a
//! fallback for the legacy signed-anchor journal. Trusted setup binds
//! the physical device, quota keyring, arena and separate quota NV index.
//! All operations require exclusive device, NV and filesystem leases;
//! fence writers until they reload the confirmed policy.
extern crate alloc;
use alloc::vec::Vec;
use crate::{digest,Error,capacity::{ArenaLease,RegistryArena,RegistryLocation,RegistrySlots},
    nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use sosofs::shared_policy::{SharedVolumePolicy,journal::{PolicyAnchor,journal_blocks_for_entries,
    authority::{SignedAnchor,ANCHOR_BYTES,HYBRID_SIGNATURE_BYTES}}};
use block_dev::{BlockDevice,BLOCK_SIZE};
mod pooled;
pub use pooled::PoolQuota;

const MAGIC:&[u8;8]=b"SOSOQL01";
const HEADER:usize=96;
const PAYLOAD_BYTES:usize=HEADER+ANCHOR_BYTES+HYBRID_SIGNATURE_BYTES;

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Selection{location:RegistryLocation,signed:SignedAnchor,len:usize}
impl Selection{
    pub fn location(&self)->RegistryLocation{self.location}
    pub fn anchor(&self)->Result<PolicyAnchor,Error>{self.signed.anchor().map_err(|_|Error::Authentication)}
    pub fn signed(&self)->&SignedAnchor{&self.signed}
}

fn encode(arena:RegistryArena,selection:&Selection)->Result<Checkpoint,Error>{
    let loc=selection.location;
    let a=selection.anchor()?;
    if arena.quota_volume()!=Some(a.volume_id) || loc.quota_volume()!=Some(a.volume_id)
        || loc.arena_binding()!=arena.binding() || a.digest==[0;32] ||
        a.slot!=((a.revision-1)&1) as u8 || selection.len<44 ||
        selection.len.div_ceil(BLOCK_SIZE) as u64>loc.blocks()/2{
        return Err(Error::InvalidContext);
    }
    let mut payload=Vec::new();
    payload.try_reserve_exact(PAYLOAD_BYTES).map_err(|_|Error::InvalidContext)?;
    payload.extend_from_slice(MAGIC);
    payload.extend_from_slice(&arena.binding());
    payload.extend_from_slice(&loc.binding());
    payload.extend_from_slice(&loc.start().to_le_bytes());
    payload.extend_from_slice(&loc.blocks().to_le_bytes());
    // HEADER includes the length field.
    payload.extend_from_slice(&u64::try_from(selection.len).map_err(|_|Error::InvalidContext)?.to_le_bytes());
    payload.extend_from_slice(selection.signed.record());
    payload.extend_from_slice(selection.signed.signature());
    Ok(Checkpoint{revision:a.revision,payload})
}

fn decode(arena:RegistryArena,checkpoint:&Checkpoint,verify:&impl Fn(&[u8],&[u8])->bool)
    ->Result<Selection,Error>{
    let p=&checkpoint.payload;
    if p.len()!=PAYLOAD_BYTES || &p[..8]!=MAGIC || p[8..40]!=arena.binding(){
        return Err(Error::Authentication);
    }
    let loc=arena.region(u64::from_le_bytes(p[72..80].try_into().unwrap()),
        u64::from_le_bytes(p[80..88].try_into().unwrap()))?;
    if p[40..72]!=loc.binding(){return Err(Error::Authentication);}
    let len=usize::try_from(u64::from_le_bytes(p[88..96].try_into().unwrap()))
        .map_err(|_|Error::InvalidEnvelope)?;
    let signed=SignedAnchor::new(p[HEADER..HEADER+ANCHOR_BYTES].try_into().unwrap(),
        p[HEADER+ANCHOR_BYTES..].to_vec()).map_err(|_|Error::Authentication)?;
    let selection=Selection{location:loc,signed,len};
    if !verify(selection.signed.record(),selection.signed.signature()) ||
        encode(arena,&selection)?!=*checkpoint{return Err(Error::Authentication);}
    Ok(selection)
}

fn check_store(selection:&Selection,store:&dyn RegistrySlots)->Result<(),Error>{
    if store.location()!=Some(selection.location) ||
        store.binding()!=selection.location.binding() ||
        store.slot_blocks()!=selection.location.blocks()/2{return Err(Error::Authentication);}
    Ok(())
}
fn policy_bytes(selection:&Selection,policy:&SharedVolumePolicy)->Result<Vec<u8>,Error>{
    let bytes=policy.encode().map_err(|_|Error::InvalidContext)?;
    let a=selection.anchor()?;
    if bytes.len()!=selection.len || digest(&bytes)!=a.digest ||
        SharedVolumePolicy::decode(&bytes,a.volume_id,a.revision).map_err(|_|Error::Authentication)?!=*policy{
        return Err(Error::Authentication);
    }
    Ok(bytes)
}
fn read(selection:&Selection,store:&mut dyn RegistrySlots)->Result<SharedVolumePolicy,Error>{
    check_store(selection,store)?;
    let a=selection.anchor()?;
    let bytes=store.read(a.slot,selection.len)?;
    if bytes.len()!=selection.len || digest(&bytes)!=a.digest{return Err(Error::Authentication);}
    SharedVolumePolicy::decode(&bytes,a.volume_id,a.revision).map_err(|_|Error::Authentication)
}
fn stage(selection:&Selection,store:&mut dyn RegistrySlots,policy:&SharedVolumePolicy)
    ->Result<(),Error>{
    check_store(selection,store)?;
    let bytes=policy_bytes(selection,policy)?;
    let a=selection.anchor()?;
    store.write(a.slot,&bytes)?;
    store.flush()?;
    if store.read(a.slot,bytes.len())?!=bytes || read(selection,store)?!=*policy{
        return Err(Error::Authentication);
    }
    Ok(())
}

pub struct QuotaRegistry<'a,N,S,V>{journal:nv_checkpoint::Journal<'a,N,S>,arena:RegistryArena,verify:V,fenced:bool}
impl<'a,N:NvDigest,S:Slots,V:Fn(&[u8],&[u8])->bool> QuotaRegistry<'a,N,S,V>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,arena:RegistryArena,verify:V)->Result<Self,Error>{
        if journal.domain()!=Domain::Quota || arena.quota_volume().is_none(){
            return Err(Error::InvalidContext);
        }
        Ok(Self{journal,arena,verify,fenced:false})
    }
    pub fn initial_region(&self,entries:usize)->Result<RegistryLocation,Error>{
        self.arena.initial_blocks(journal_blocks_for_entries(entries).map_err(|_|Error::InvalidContext)?)
    }
    pub fn current(&mut self)->Result<Selection,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=self.journal.current().and_then(|c|decode(self.arena,&c,&self.verify));
        if result.is_err(){self.fenced=true;}
        result
    }
    pub fn recover(&mut self,store:&mut dyn RegistrySlots)->Result<(Selection,SharedVolumePolicy),Error>{
        let result=(||{let selected=self.current()?;let policy=read(&selected,store)?;Ok((selected,policy))})();
        if result.is_err(){self.fenced=true;}
        result
    }
    fn candidate(&self,location:RegistryLocation,signed:SignedAnchor,policy:&SharedVolumePolicy)
        ->Result<Selection,Error>{
        if ! (self.verify)(signed.record(),signed.signature()){return Err(Error::Authentication);}
        let len=policy.encode().map_err(|_|Error::InvalidContext)?.len();
        let selection=Selection{location,signed,len};
        encode(self.arena,&selection)?;
        policy_bytes(&selection,policy)?;
        Ok(selection)
    }
    /// Explicit genesis, including independent authorization of the exact
    /// location and policy commitment; never infer unused from missing disk.
    pub fn prepare_initial(&self,location:RegistryLocation,signed:SignedAnchor,
        policy:&SharedVolumePolicy)->Result<[u8;32],Error>{
        let candidate=self.candidate(location,signed,policy)?;
        let c=encode(self.arena,&candidate)?;
        if c.revision!=1{return Err(Error::InvalidContext);}
        Ok(digest(&c.payload))
    }
    pub fn initialize(&mut self,initial:[u8;32],authorized:[u8;32],location:RegistryLocation,
        signed:SignedAnchor,policy:&SharedVolumePolicy,store:&mut dyn RegistrySlots)->Result<(),Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let next=self.candidate(location,signed,policy)?;
            let c=encode(self.arena,&next)?;
            if c.revision!=1 || digest(&c.payload)!=authorized{return Err(Error::Authentication);}
            self.journal.check_unused(initial)?;
            stage(&next,store,policy)?;
            self.journal.initialize(initial,&c)?;
            if self.recover(store)?!=(next,policy.clone()){return Err(Error::Authentication);}
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    /// Read authenticated mapping first; callers acquire the corresponding
    /// source/target lease pair. No arbitrary count ceiling.
    pub fn plan_growth(&mut self,entries:usize)->Result<(Selection,RegistryLocation),Error>{
        let source=self.current()?;
        let blocks=journal_blocks_for_entries(entries).map_err(|_|Error::InvalidContext)?;
        let target=self.arena.growth_target(source.location,blocks)?;
        Ok((source,target))
    }
    fn successor(&self,old:&Selection,location:RegistryLocation,signed:SignedAnchor,
        policy:&SharedVolumePolicy)->Result<Selection,Error>{
        let next=self.candidate(location,signed,policy)?;
        if old.anchor()?.revision.checked_add(1)!=Some(next.anchor()?.revision){
            return Err(Error::Authentication);
        }
        Ok(next)
    }
    /// Recover the current policy without trusting a caller-selected
    /// location or scanning arbitrary candidate regions.
    pub fn recover_auto<D:BlockDevice>(&mut self,lease:&mut ArenaLease<'_,D>)
        ->Result<(Selection,SharedVolumePolicy),Error>{
        let selected=self.current()?;
        let mut store=lease.open(selected.location)?;
        self.recover(&mut store)
    }

    /// Choose in-place update or disjoint growth from the authenticated
    /// current location and the actual encoded policy size. The caller
    /// still authorizes the exact successor and validates filesystem state.
    pub fn publish_auto<D:BlockDevice>(&mut self,expected:&Selection,lease:&mut ArenaLease<'_,D>,
        signed:SignedAnchor,policy:&SharedVolumePolicy,
        validate:impl FnOnce(&SharedVolumePolicy)->Result<(),Error>)->Result<Selection,Error>{
        let old=self.current()?;
        if &old!=expected{return Err(Error::Authentication);}
        let required=journal_blocks_for_entries(policy.entries().len()).map_err(|_|Error::InvalidContext)?;
        if required<=old.location.blocks(){
            let mut store=lease.open(old.location)?;
            self.publish(&old,&mut store,signed,policy,validate)
        }else{
            let target=self.arena.growth_target(old.location,required)?;
            let (mut from,mut to)=lease.relocation(old.location,target)?;
            self.publish_grown(&old,&mut from,&mut to,signed,policy,validate)
        }
    }

    /// Open a restricted filesystem only after recovering the exact
    /// signed policy from its independently selected physical region.
    /// Setup must authenticate the volume device and keep all competing
    /// writers fenced. The data device and arena lease must be disjoint.
    pub fn open_filesystem<D:BlockDevice,A:BlockDevice>(&mut self,dev:D,limit:usize,
        lease:&mut ArenaLease<'_,A>)->Result<sosofs::migration::RestrictedV12<D>,sosofs::FsError>{
        let (selected,policy)=self.recover_auto(lease).map_err(|_|sosofs::FsError::Corrupt)?;
        let anchor=selected.anchor().map_err(|_|sosofs::FsError::Corrupt)?;
        let bytes=policy.encode()?;
        sosofs::migration::RestrictedV12::open_streaming_with_shared_policy(
            dev,limit,&bytes,anchor.volume_id,anchor.revision)
    }

    /// Validate actual committed inode ownership, links and quota usage
    /// before the NV commit. No restricted writable handle escapes on
    /// failure, even if the NV update was durable but its reply was lost.
    pub fn update_filesystem_offline<D:BlockDevice,A:BlockDevice>(&mut self,dev:D,limit:usize,
        lease:&mut ArenaLease<'_,A>,expected:&Selection,signed:SignedAnchor,
        next:&SharedVolumePolicy)->Result<sosofs::migration::RestrictedV12<D>,sosofs::FsError>{
        let (old,current)=self.recover_auto(lease).map_err(|_|sosofs::FsError::Corrupt)?;
        if &old!=expected{return Err(sosofs::FsError::Corrupt);}
        sosofs::migration::RestrictedV12::update_authenticated_shared_policy_offline(
            dev,limit,current,next,|candidate|{
                self.publish_auto(&old,lease,signed,candidate,|_|Ok(()))
                    .map_err(|_|sosofs::FsError::Io)?;
                Ok(())
            })
    }

    /// Regular update, inactive slot only. The validation callback must
    /// check the actual locked filesystem (usage, owner, aliases, identity).
    pub fn publish(&mut self,expected:&Selection,store:&mut dyn RegistrySlots,
        signed:SignedAnchor,policy:&SharedVolumePolicy,
        validate:impl FnOnce(&SharedVolumePolicy)->Result<(),Error>)->Result<Selection,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let (old,_)=self.recover(store)?;
            if &old!=expected{return Err(Error::Authentication);}
            let next=self.successor(&old,old.location,signed,policy)?;
            validate(policy)?;
            let before=encode(self.arena,&old)?;let after=encode(self.arena,&next)?;
            if self.journal.current()?!=before{return Err(Error::Authentication);}
            stage(&next,store,policy)?;
            self.journal.compare_exchange(&before,&after)?;
            if self.recover(store)?!=(next.clone(),policy.clone()){return Err(Error::Authentication);}
            Ok(next)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    /// Growth and policy update in a single NV publication. The old
    /// region must survive until authenticated recovery resolves CAS.
    pub fn publish_grown(&mut self,expected:&Selection,source:&mut dyn RegistrySlots,
        target:&mut dyn RegistrySlots,signed:SignedAnchor,policy:&SharedVolumePolicy,
        validate:impl FnOnce(&SharedVolumePolicy)->Result<(),Error>)->Result<Selection,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let (old,_)=self.recover(source)?;
            if &old!=expected{return Err(Error::Authentication);}
            let location=target.location().ok_or(Error::InvalidContext)?;
            let required=journal_blocks_for_entries(policy.entries().len()).map_err(|_|Error::InvalidContext)?;
            if location!=self.arena.growth_target(old.location,required)?{
                return Err(Error::InvalidContext);
            }
            let next=self.successor(&old,location,signed,policy)?;
            validate(policy)?;
            let before=encode(self.arena,&old)?;let after=encode(self.arena,&next)?;
            if self.journal.current()?!=before{return Err(Error::Authentication);}
            stage(&next,target,policy)?;
            self.journal.compare_exchange(&before,&after)?;
            if self.recover(target)?!=(next.clone(),policy.clone()){return Err(Error::Authentication);}
            Ok(next)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
}


#[cfg(test)]
mod tests{
    use super::*;
    use crate::{capacity::{ArenaLease,Pool},nv_checkpoint::BlockSlots};
    use block_dev::{Block,BlockDevice,BlockError,MemBlockDevice};
    use sosofs::{FsError,permissions::SharedVolumeLimits,
        shared_policy::SharedVolumePolicyEntry,
        shared_policy::journal::authority::nv_extend::NvDigest as WireNv};
    const ID:[u8;16]=[7;16];
    const BINDING:[u8;32]=[6;32];
    const INITIAL:[u8;32]=[5;32];
    fn pool()->Pool{Pool{identity:[8;32],device_blocks:128,start:2,blocks:80}}
    fn arena()->RegistryArena{RegistryArena::new_quota(pool(),82,46,0,ID).unwrap()}
    fn policy(rev:u64,n:usize)->SharedVolumePolicy{
        SharedVolumePolicy::new(ID,rev,(2..2+n as u64).map(|ino|
            SharedVolumePolicyEntry{root_inode:ino,owner_uid:1000,limits:SharedVolumeLimits{
                logical_bytes:rev,data_blocks:1,metadata_items:8}}).collect()).unwrap()
    }
    // Test-only signature oracle; real callers supply the independent
    // hybrid quota-keyring verifier. Digest alone is NOT authorization.
    fn verify(record:&[u8],sig:&[u8])->bool{
        sig.len()==HYBRID_SIGNATURE_BYTES && sig[..32]==digest(record) &&
            sig[32..].iter().all(|&b|b==0)
    }
    fn signed(p:&SharedVolumePolicy,revision:u64)->SignedAnchor{
        let record=PolicyAnchor{volume_id:ID,revision,slot:((revision-1)&1) as u8,
            digest:digest(&p.encode().unwrap())}.encode().unwrap();
        let mut signature=alloc::vec![0;HYBRID_SIGNATURE_BYTES];
        signature[..32].copy_from_slice(&digest(&record));
        SignedAnchor::new(record,signature).unwrap()
    }
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    enum Cut{None,TornWrite,Flush,BeforeNv,AfterNv}
    struct Nv{value:[u8;32],cut:Cut,writes:usize}
    impl WireNv for Nv{
        fn read_authenticated(&mut self)->Result<[u8;32],FsError>{Ok(self.value)}
        fn extend_once(&mut self,old:[u8;32],commitment:[u8;32])->Result<[u8;32],FsError>{
            if old!=self.value || self.cut==Cut::BeforeNv{return Err(FsError::Io);}
            let mut input=[0;64];
            input[..32].copy_from_slice(&old);
            input[32..].copy_from_slice(&commitment);
            self.value=digest(&input);self.writes+=1;
            if self.cut==Cut::AfterNv{return Err(FsError::Io);}
            Ok(self.value)
        }
    }
    impl NvDigest for Nv{
        fn domain(&self)->Domain{Domain::Quota}
        fn binding(&self)->[u8;32]{BINDING}
    }
    // The block-dev trait has no blanket implementation for &mut D.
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
    struct Medium{disk:MemBlockDevice,cut:Cut}
    impl BlockDevice for Medium{
        fn block_count(&self)->u64{self.disk.block_count()}
        fn read_block(&mut self,b:u64,out:&mut Block)->Result<(),BlockError>{self.disk.read_block(b,out)}
        fn write_block(&mut self,b:u64,data:&Block)->Result<(),BlockError>{
            if self.cut==Cut::TornWrite{
                let mut torn=[0;BLOCK_SIZE];
                self.disk.read_block(b,&mut torn)?;
                torn[..BLOCK_SIZE/2].copy_from_slice(&data[..BLOCK_SIZE/2]);
                self.disk.write_block(b,&torn)?;
                return Err(BlockError::Io);
            }
            self.disk.write_block(b,data)
        }
        fn flush(&mut self)->Result<(),BlockError>{
            if self.cut==Cut::Flush{return Err(BlockError::Io);}
            self.disk.flush()
        }
    }
    fn initialize(nv:&mut Nv,checkpoint:&mut MemBlockDevice,disk:&mut Medium)->RegistryLocation{
        let mut slots=BlockSlots::new(checkpoint).unwrap();
        let journal=nv_checkpoint::Journal::new(nv,&mut slots,Domain::Quota,BINDING).unwrap();
        let mut quota=QuotaRegistry::new(journal,arena(),verify).unwrap();
        let p=policy(1,101);
        let location=quota.initial_region(p.entries().len()).unwrap();
        assert_eq!(location.blocks(),2);
        let auth=quota.prepare_initial(location,signed(&p,1),&p).unwrap();
        let mut lease=ArenaLease::new(arena(),disk).unwrap();
        let mut store=lease.open(location).unwrap();
        quota.initialize(INITIAL,auth,location,signed(&p,1),&p,&mut store).unwrap();
        location
    }
    #[test]
    fn located_quota_growth_cut_recovery_selects_only_authenticated_region(){
        for cut in [Cut::None,Cut::TornWrite,Cut::Flush,Cut::BeforeNv,Cut::AfterNv]{
            let mut nv=Nv{value:INITIAL,cut:Cut::None,writes:0};
            let mut checkpoint=MemBlockDevice::new(2);
            let mut disk=Medium{disk:MemBlockDevice::new(128),cut:Cut::None};
            disk.disk.data_mut().fill(0xa5);
            let source=initialize(&mut nv,&mut checkpoint,&mut disk);
            let old_disk=disk.disk.clone();let old_checkpoint=checkpoint.clone();
            nv.cut=cut;disk.cut=cut;
            let target;
            {
                let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
                let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Quota,BINDING).unwrap();
                let mut quota=QuotaRegistry::new(journal,arena(),verify).unwrap();
                assert!(quota.plan_growth(101).is_err());
                assert!(quota.plan_growth(1_000_000).is_err());
                let (old,next)=quota.plan_growth(102).unwrap();
                target=next;
                assert_eq!(old.location(),source);assert_eq!(target.blocks(),4);
                let mut lease=ArenaLease::new(arena(),&mut disk).unwrap();
                let (mut from,mut to)=lease.relocation(source,target).unwrap();
                let p=policy(2,102);
                let result=quota.publish_grown(&old,&mut from,&mut to,signed(&p,2),&p,|_|Ok(()));
                assert_eq!(result.is_ok(),cut==Cut::None,"{cut:?}");
                if cut!=Cut::None{assert!(quota.current().is_err());}
            }
            nv.cut=Cut::None;disk.cut=Cut::None;
            let committed=matches!(cut,Cut::None|Cut::AfterNv);
            assert_eq!(nv.writes,if committed{2}else{1});
            assert_eq!(&disk.disk.data()[..84*BLOCK_SIZE],&old_disk.data()[..84*BLOCK_SIZE]);
            assert_eq!(&disk.disk.data()[88*BLOCK_SIZE..],&old_disk.data()[88*BLOCK_SIZE..]);
            {
                let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
                let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Quota,BINDING).unwrap();
                let mut quota=QuotaRegistry::new(journal,arena(),verify).unwrap();
                let selected=quota.current().unwrap();
                assert_eq!(selected.location(),if committed{target}else{source});
                let mut lease=ArenaLease::new(arena(),&mut disk).unwrap();
                let mut store=lease.open(selected.location()).unwrap();
                assert_eq!(quota.recover(&mut store).unwrap().1,
                    if committed{policy(2,102)}else{policy(1,101)});
            }
            if committed{
                let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
                let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Quota,BINDING).unwrap();
                let mut quota=QuotaRegistry::new(journal,arena(),verify).unwrap();
                let mut lease=ArenaLease::new(arena(),&mut disk).unwrap();
                let mut store=lease.open(source).unwrap();
                assert!(quota.recover(&mut store).is_err());
                drop(quota);
                let mut replay=old_checkpoint;
                let mut slots=BlockSlots::new(&mut replay).unwrap();
                let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Quota,BINDING).unwrap();
                let mut quota=QuotaRegistry::new(journal,arena(),verify).unwrap();
                assert!(quota.current().is_err());
            }
        }
    }

    #[test]
    fn located_quota_filesystem_validates_before_nv_and_enforces_after_reopen(){
        extern crate std;
        use sosofs::{Sosofs,builder::build_image,layout::{ROOT_INODE,InodePermissions,FT_DIR},
            migration::{publish_copy,OfflineV12},permissions::{Identity,AuthorizationError}};
        let dir=std::env::temp_dir().join(alloc::format!("soso-located-quota-{}",std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut src=MemBlockDevice::new(512);
        build_image(&dir,&mut src).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        let mut fs=Sosofs::mount(src).unwrap();
        let root=fs.mkdir(ROOT_INODE,"quota",1).unwrap();
        fs.create_file(root,"one",b"x",1).unwrap();
        fs.create_file(root,"two",b"",1).unwrap();
        let mut src=fs.into_device();
        let mut dst=MemBlockDevice::new(512);
        publish_copy(&mut src,&mut dst,1024,|ino,i|Ok(InodePermissions{
            uid:if ino==ROOT_INODE{0}else{1000},gid:1000,
            mode:if i.file_type==FT_DIR{0o755}else{0o600}
        })).unwrap();
        // Confirm the physical root identity used by the policy.
        let mut offline=OfflineV12::open(dst,1024).unwrap();
        assert_eq!(offline.fs().resolve("/quota").unwrap(),root);
        let mut dst=offline.into_device();
        let p=|rev,blocks|SharedVolumePolicy::new(ID,rev,alloc::vec![SharedVolumePolicyEntry{
            root_inode:root,owner_uid:1000,limits:SharedVolumeLimits{
                logical_bytes:4096,data_blocks:blocks,metadata_items:32,
            }}]).unwrap();
        let mut nv=Nv{value:INITIAL,cut:Cut::None,writes:0};
        let mut checkpoint=MemBlockDevice::new(2);
        // Registry on a separately provisioned backing device. The
        // physical identity/range is trusted setup in this fixture.
        let mut disk=Medium{disk:MemBlockDevice::new(128),cut:Cut::None};
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Quota,BINDING).unwrap();
            let mut quota=QuotaRegistry::new(journal,arena(),verify).unwrap();
            let initial=p(1,1);
            let location=quota.initial_region(1).unwrap();
            let auth=quota.prepare_initial(location,signed(&initial,1),&initial).unwrap();
            let mut lease=ArenaLease::new(arena(),&mut disk).unwrap();
            {
                let mut store=lease.open(location).unwrap();
                quota.initialize(INITIAL,auth,location,signed(&initial,1),&initial,&mut store).unwrap();
            }
            let id=Identity{uid:1000,gid:1000,groups:&[]};
            {
                let mut mounted=quota.open_filesystem(Borrowed(&mut dst),1024,&mut lease).unwrap();
                assert_eq!(mounted.authorized(id,0o022).replace("/quota/two",b"y",0),
                    Err(AuthorizationError::Filesystem(FsError::NoSpace)));
            }
            let old=quota.current().unwrap();
            let lower=p(2,0);
            assert!(matches!(quota.update_filesystem_offline(Borrowed(&mut dst),1024,&mut lease,&old,
                signed(&lower,2),&lower),Err(FsError::NoSpace)));
            assert_eq!(quota.current().unwrap(),old);
            let higher=p(2,2);
            let mut mounted=quota.update_filesystem_offline(Borrowed(&mut dst),1024,&mut lease,&old,
                signed(&higher,2),&higher).unwrap();
            mounted.authorized(id,0o022).replace("/quota/two",b"y",0).unwrap();
        }
        assert_eq!(nv.writes,2);
        {
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Quota,BINDING).unwrap();
            let mut quota=QuotaRegistry::new(journal,arena(),verify).unwrap();
            let mut lease=ArenaLease::new(arena(),&mut disk).unwrap();
            assert_eq!(quota.recover_auto(&mut lease).unwrap().1,p(2,2));
            let mut mounted=quota.open_filesystem(Borrowed(&mut dst),1024,&mut lease).unwrap();
            let id=Identity{uid:1000,gid:1000,groups:&[]};
            assert_eq!(mounted.authorized(id,0o022).create("/quota/three",b"z",0,0o600,false),
                Err(AuthorizationError::Filesystem(FsError::NoSpace)));
        }
    }

    #[test]
    fn located_quota_refuses_wrong_domain_arena_signature_and_validation_before_write(){
        let mut nv=Nv{value:INITIAL,cut:Cut::None,writes:0};
        let mut checkpoint=MemBlockDevice::new(2);
        let mut disk=Medium{disk:MemBlockDevice::new(128),cut:Cut::None};
        let location=initialize(&mut nv,&mut checkpoint,&mut disk);
        let before=disk.disk.clone();
        let other=RegistryArena::new_quota(pool(),82,46,0,[9;16]).unwrap();
        assert_ne!(other.binding(),arena().binding());
        assert_ne!(RegistryArena::new(pool(),82,46,0).unwrap().binding(),arena().binding());
        for mode in 0..4{
            let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
            let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Quota,BINDING).unwrap();
            if mode==0{
                assert!(QuotaRegistry::new(journal,RegistryArena::new(pool(),82,46,0).unwrap(),verify).is_err());
                continue;
            }
            if mode==1{
                let mut quota=QuotaRegistry::new(journal,other,verify).unwrap();
                assert!(quota.current().is_err());continue;
            }
            let mut quota=QuotaRegistry::new(journal,arena(),verify).unwrap();
            let old=quota.current().unwrap();
            let mut lease=ArenaLease::new(arena(),&mut disk).unwrap();
            let mut store=lease.open(location).unwrap();
            let next=policy(2,101);
            let sig=signed(&next,2);
            if mode==2{
                let mut bad=sig.signature().to_vec();bad[0]^=1;
                let bad=SignedAnchor::new(*sig.record(),bad).unwrap();
                assert!(quota.publish(&old,&mut store,bad,&next,|_|panic!("invalid signature")).is_err());
            }else{
                assert!(quota.publish(&old,&mut store,sig,&next,|_|Err(Error::Authentication)).is_err());
            }
        }
        assert_eq!(nv.writes,1);
        assert_eq!(disk.disk.data(),before.data());
        let mut slots=BlockSlots::new(&mut checkpoint).unwrap();
        let journal=nv_checkpoint::Journal::new(&mut nv,&mut slots,Domain::Quota,BINDING).unwrap();
        let mut quota=QuotaRegistry::new(journal,arena(),verify).unwrap();
        let old=quota.current().unwrap();
        let mut lease=ArenaLease::new(arena(),&mut disk).unwrap();
        let mut store=lease.open(location).unwrap();
        let next=policy(2,101);
        let selected=quota.publish(&old,&mut store,signed(&next,2),&next,|_|Ok(())).unwrap();
        assert_eq!(selected.location(),location);
        assert_eq!(quota.recover(&mut store).unwrap().1,next);
    }
}
