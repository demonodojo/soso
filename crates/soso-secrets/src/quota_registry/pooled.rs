//! Quota policy backed by immutable allocations in the authenticated pool.
//! The independent quota NV checkpoint binds the pool locator and the
//! original hybrid-signed canonical PolicyAnchor. No physical arena,
//! static entry count or implicit downgrade to the legacy profile.
use super::*;
use crate::pool_records::{Records,Selected};
use soso_storage_pool::commit::authenticated::classified::RegistryPool;

pub struct PoolQuota<'a,N,S,V>{records:Records<'a,N,S>,volume:[u8;16],verify:V}
impl<'a,N:NvDigest,S:Slots,V:Fn(&[u8],&[u8])->bool> PoolQuota<'a,N,S,V>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,pool_binding:[u8;32],
        volume:[u8;16],verify:V)->Result<Self,Error>{
        if volume==[0;16]{return Err(Error::InvalidContext);}
        Ok(Self{records:Records::new(journal,Domain::Quota,pool_binding)?,volume,verify})
    }
    fn validate(&self,revision:u64,bytes:&[u8],signed:&SignedAnchor)->Result<SharedVolumePolicy,Error>{
        let a=signed.anchor().map_err(|_|Error::Authentication)?;
        if a.volume_id!=self.volume || a.revision!=revision ||
            a.slot!=((revision.checked_sub(1).ok_or(Error::Authentication)?)&1) as u8 ||
            a.digest!=digest(bytes) || !(self.verify)(signed.record(),signed.signature()){
            return Err(Error::Authentication);
        }
        SharedVolumePolicy::decode(bytes,self.volume,revision).map_err(|_|Error::Authentication)
    }
    fn auth(signed:&SignedAnchor)->Result<Vec<u8>,Error>{
        let mut auth=Vec::new();
        auth.try_reserve_exact(ANCHOR_BYTES+HYBRID_SIGNATURE_BYTES).map_err(|_|Error::InvalidContext)?;
        auth.extend_from_slice(signed.record());auth.extend_from_slice(signed.signature());
        Ok(auth)
    }
    fn current(&mut self,pool:&mut impl RegistryPool)
        ->Result<(Selected,SharedVolumePolicy),Error>{
        let (s,bytes)=self.records.recover(pool)?;
        if s.authorization.len()!=ANCHOR_BYTES+HYBRID_SIGNATURE_BYTES{return Err(Error::Authentication);}
        let signed=SignedAnchor::new(s.authorization[..ANCHOR_BYTES].try_into().unwrap(),
            s.authorization[ANCHOR_BYTES..].to_vec()).map_err(|_|Error::Authentication)?;
        let policy=self.validate(s.revision,&bytes,&signed)?;
        Ok((s,policy))
    }
    pub fn prepare_initial(&self,signed:&SignedAnchor,policy:&SharedVolumePolicy)->Result<[u8;32],Error>{
        let bytes=policy.encode().map_err(|_|Error::InvalidContext)?;
        self.validate(1,&bytes,signed)?;
        Ok(self.records.genesis_digest(&bytes,&Self::auth(signed)?))
    }
    pub fn initialize(&mut self,pool:&mut impl RegistryPool,
        initial:[u8;32],authorized:[u8;32],signed:&SignedAnchor,policy:&SharedVolumePolicy)
        ->Result<(),Error>{
        if self.prepare_initial(signed,policy)?!=authorized{return Err(Error::Authentication);}
        self.records.initialize(pool,initial,authorized,&policy.encode().map_err(|_|Error::InvalidContext)?,
            &Self::auth(signed)?)?;
        Ok(())
    }
    /// One-way migration of an authenticated arena selection, requiring
    /// a fresh hybrid signature over the identical entries at revision+1.
    /// No policy change is bundled with relocation. Source is read-only
    /// and must remain reserved until independent NV recovery succeeds.
    pub fn migrate_arena(&mut self,pool:&mut impl RegistryPool,
        geometry:soso_storage_pool::device::Geometry,arena:RegistryArena,source:&mut dyn RegistrySlots,
        expected_revision:u64,signed:&SignedAnchor,next:&SharedVolumePolicy)->Result<u64,Error>{
        // These entrypoints authenticate only legacy/fixed-bank layout.
        // Primary requires the explicit complete-geometry path.
        pool.selector().map_err(|_|Error::Authentication)?.canonical().map_err(|_|Error::Authentication)?;
        let map=pool.snapshot().map_err(|_|Error::Authentication)?;
        if map.start!=geometry.data_start() || map.blocks!=geometry.data_blocks(){
            return Err(Error::InvalidContext);
        }
        let region=geometry.region();
        // Legacy geometry does not retain the device size. The source
        // locator and trusted physical setup still bind that size.
        let old=self.records.legacy_checkpoint()?;
        let selected=super::decode(arena,&old,&self.verify)?;
        arena.check_migration_regions(selected.location().pool().device_blocks,
            &[(region.start,region.end-region.start)])?;
        self.migrate_selected(pool,arena,source,expected_revision,signed,next,old)
    }
    /// Explicit migration to a rotating incremental pool. All three
    /// provisioned ranges, including the inactive bank, must be outside
    /// the raw reservations, whole source arena and its quota NV slots.
    /// Caller holds the same exclusive physical lease and authenticates
    /// the supplied geometry and the bank/pool bindings independently.
    pub fn migrate_arena_incremental(&mut self,pool:&mut impl RegistryPool,
        geometry:soso_storage_pool::device::lease::IncrementalGeometry,
        arena:RegistryArena,source:&mut dyn RegistrySlots,expected_revision:u64,
        signed:&SignedAnchor,next:&SharedVolumePolicy)->Result<u64,Error>{
        // These entrypoints authenticate only legacy/fixed-bank layout.
        // Primary requires the explicit complete-geometry path.
        pool.selector().map_err(|_|Error::Authentication)?.canonical().map_err(|_|Error::Authentication)?;
        let map=pool.snapshot().map_err(|_|Error::Authentication)?;
        if map.start!=geometry.data_start() || map.blocks!=geometry.data_blocks(){
            return Err(Error::InvalidContext);
        }
        arena.check_migration_regions(geometry.device_blocks(),&geometry.ranges())?;
        let old=self.records.legacy_checkpoint()?;
        self.migrate_selected(pool,arena,source,expected_revision,signed,next,old)
    }
    /// Explicit migration to a primary pool under the complete
    /// single-selector geometry. Preserve the selected quota entries
    /// and require a fresh signature; never overlap the source arena
    /// with the dynamic metadata region or its map NV slots.
    pub fn migrate_arena_primary(&mut self,pool:&mut impl RegistryPool,
        geometry:soso_storage_pool::device::lease::DynamicGeometry,
        arena:RegistryArena,source:&mut dyn RegistrySlots,expected_revision:u64,
        signed:&SignedAnchor,next:&SharedVolumePolicy)->Result<u64,Error>{
        use soso_storage_pool::commit::authenticated::classified::PoolSelector;
        let PoolSelector::Primary(pin)=pool.selector().map_err(|_|Error::Authentication)? else{
            return Err(Error::Authentication);
        };
        geometry.check_primary(pin).map_err(|_|Error::Authentication)?;
        arena.check_migration_regions(geometry.device_blocks(),&geometry.ranges())?;
        let old=self.records.legacy_checkpoint()?;
        self.migrate_selected(pool,arena,source,expected_revision,signed,next,old)
    }
    fn migrate_selected(&mut self,pool:&mut impl RegistryPool,arena:RegistryArena,
        source:&mut dyn RegistrySlots,expected_revision:u64,signed:&SignedAnchor,
        next:&SharedVolumePolicy,old:Checkpoint)->Result<u64,Error>{
        if old.revision!=expected_revision || arena.quota_volume()!=Some(self.volume){
            return Err(Error::Authentication);
        }
        let selected=super::decode(arena,&old,&self.verify)?;
        let current=super::read(&selected,source)?;
        let revision=old.revision.checked_add(1).ok_or(Error::InvalidContext)?;
        let bytes=next.encode().map_err(|_|Error::InvalidContext)?;
        self.validate(revision,&bytes,signed)?;
        if current.entries()!=next.entries(){return Err(Error::Authentication);}
        Ok(self.records.migrate(pool,&old,&bytes,&Self::auth(signed)?)?.revision)
    }
    pub fn recover(&mut self,pool:&mut impl RegistryPool)
        ->Result<(u64,SharedVolumePolicy),Error>{
        let (s,p)=self.current(pool)?;Ok((s.revision,p))
    }
    /// Caller validates actual committed filesystem under the exclusive
    /// volume lease. No root removal or ownership transfer in this profile.
    pub fn publish(&mut self,pool:&mut impl RegistryPool,
        expected_revision:u64,signed:&SignedAnchor,next:&SharedVolumePolicy,
        validate:impl FnOnce(&SharedVolumePolicy)->Result<(),Error>)->Result<u64,Error>{
        let (old,current)=self.current(pool)?;
        if old.revision!=expected_revision{return Err(Error::Authentication);}
        let revision=old.revision.checked_add(1).ok_or(Error::InvalidContext)?;
        let bytes=next.encode().map_err(|_|Error::InvalidContext)?;
        self.validate(revision,&bytes,signed)?;
        for entry in current.entries(){
            let index=next.entries().binary_search_by_key(&entry.root_inode,|e|e.root_inode)
                .map_err(|_|Error::Authentication)?;
            if next.entries()[index].owner_uid!=entry.owner_uid{return Err(Error::Authentication);}
        }
        validate(next)?;
        let s=self.records.publish(pool,&old,&bytes,&Self::auth(signed)?)?;
        Ok(s.revision)
    }
    pub fn open_filesystem<F:BlockDevice>(&mut self,pool:&mut impl RegistryPool,
        dev:F,limit:usize)->Result<sosofs::migration::RestrictedV12<F>,sosofs::FsError>{
        let (rev,policy)=self.recover(pool).map_err(|_|sosofs::FsError::Corrupt)?;
        sosofs::migration::RestrictedV12::open_streaming_with_shared_policy(
            dev,limit,&policy.encode()?,self.volume,rev)
    }
    pub fn update_filesystem_offline<F:BlockDevice>(&mut self,
        pool:&mut impl RegistryPool,dev:F,limit:usize,expected_revision:u64,
        signed:&SignedAnchor,next:&SharedVolumePolicy)
        ->Result<sosofs::migration::RestrictedV12<F>,sosofs::FsError>{
        let (rev,current)=self.recover(pool).map_err(|_|sosofs::FsError::Corrupt)?;
        if rev!=expected_revision{return Err(sosofs::FsError::Corrupt);}
        sosofs::migration::RestrictedV12::update_authenticated_shared_policy_offline(
            dev,limit,current,next,|candidate|{
                self.publish(pool,rev,signed,candidate,|_|Ok(()))
                    .map_err(|_|sosofs::FsError::Io)?;
                Ok(())
            })
    }
    pub fn reclaim(&mut self,pool:&mut impl RegistryPool)
        ->Result<u64,Error>{
        let (s,_)=self.current(pool)?;
        self.records.reclaim(pool,&s)
    }
}
