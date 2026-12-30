//! Capacity registry whose bytes live in the authenticated dynamic pool.
//! The existing Reservation format still describes exclusive raw encrypted
//! volume ranges. Until encrypted volume allocation is unified, those
//! ranges must be outside the ENTIRE dynamic pool (including metadata)
//! under independently verified geometry. This is not a second allocator
//! of the same physical extents.
use super::*;
use crate::pool_records::{Records,Selected};
use soso_storage_pool::{device::{Geometry,lease::{IncrementalGeometry,DynamicGeometry}},commit::authenticated::classified::{RegistryPool,PoolSelector}};

#[derive(Clone,Copy)]
enum Placement{Legacy(Geometry),Incremental(IncrementalGeometry),Primary(DynamicGeometry)}
impl Placement{
    fn data_start(self)->u64{match self{Self::Legacy(g)=>g.data_start(),Self::Incremental(g)=>g.data_start(),Self::Primary(g)=>g.data_start()}}
    fn data_blocks(self)->u64{match self{Self::Legacy(g)=>g.data_blocks(),Self::Incremental(g)=>g.data_blocks(),Self::Primary(g)=>g.data_blocks()}}
    fn overlaps(self,start:u64,end:u64)->bool{
        match self{
            Self::Legacy(g)=>{let r=g.region();start<r.end && r.start<end},
            Self::Incremental(g)=>g.ranges().iter().any(|&(s,n)|start<s+n && s<end),
            Self::Primary(g)=>g.ranges().iter().any(|&(s,n)|start<s+n && s<end),
        }
    }
}

pub struct PoolLedger<'a,N,S>{records:Records<'a,N,S>,reservations:Pool,geometry:Placement}
impl<'a,N:NvDigest,S:Slots> PoolLedger<'a,N,S>{
    /// Same independently authenticated physical coordinate space for
    /// both pools. Geometry must be the full provisioned geometry of the
    /// authenticated DataIo, including its metadata and marker regions.
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,pool_binding:[u8;32],reservations:Pool,
        geometry:Geometry)->Result<Self,Error>{
        let end=reservations.end()?;
        let region=geometry.region();
        if region.end>reservations.device_blocks ||
            (region.start<end && reservations.start<region.end){
            return Err(Error::InvalidContext);
        }
        Ok(Self{records:Records::new(journal,Domain::Capacity,pool_binding)?,reservations,geometry:Placement::Legacy(geometry)})
    }
    pub fn new_incremental(journal:nv_checkpoint::Journal<'a,N,S>,pool_binding:[u8;32],
        reservations:Pool,geometry:IncrementalGeometry)->Result<Self,Error>{
        let end=reservations.end()?;
        let placement=Placement::Incremental(geometry);
        if geometry.device_blocks()!=reservations.device_blocks || placement.overlaps(reservations.start,end){
            return Err(Error::InvalidContext);
        }
        Ok(Self{records:Records::new(journal,Domain::Capacity,pool_binding)?,reservations,geometry:placement})
    }
    /// Primary-only placement. The whole dynamic pool and its original
    /// map checkpoint are excluded from raw encrypted reservations.
    /// Additional independent authorities remain provisioner exclusions.
    pub fn new_primary(journal:nv_checkpoint::Journal<'a,N,S>,pool_binding:[u8;32],
        reservations:Pool,geometry:DynamicGeometry)->Result<Self,Error>{
        let end=reservations.end()?;
        let placement=Placement::Primary(geometry);
        if geometry.device_blocks()!=reservations.device_blocks || placement.overlaps(reservations.start,end){
            return Err(Error::InvalidContext);
        }
        Ok(Self{records:Records::new(journal,Domain::Capacity,pool_binding)?,reservations,geometry:placement})
    }
    fn check_geometry(&self,pool:&impl RegistryPool)->Result<(),Error>{
        // Primary's entire physical range includes its private metadata.
        // Never accept equal data coordinates as proof of the old
        // fixed-bank placement, or use a legacy backend as primary.
        match (self.geometry,pool.selector().map_err(|_|Error::Authentication)?){
            (Placement::Primary(g),PoolSelector::Primary(pin))=>g.check_primary(pin).map_err(|_|Error::Authentication)?,
            (Placement::Primary(_),_)|(_,PoolSelector::Primary(_))=>return Err(Error::Authentication),
            _=>{},
        }
        let map=pool.snapshot().map_err(|_|Error::Authentication)?;
        // Compare the independently provisioned data geometry on
        // every access. Setup also excludes NV checkpoint regions and
        // authenticates the real backing device and full geometry.
        if map.start!=self.geometry.data_start() || map.blocks!=self.geometry.data_blocks(){
            return Err(Error::InvalidContext);
        }
        Ok(())
    }
    fn current(&mut self,pool:&mut impl RegistryPool)
        ->Result<(Selected,Registry),Error>{
        self.check_geometry(pool)?;
        let (s,bytes)=self.records.recover(pool)?;
        if !s.authorization.is_empty(){return Err(Error::Authentication);}
        Ok((s,Registry::decode(self.reservations,&bytes)?))
    }
    pub fn prepare_initial(&self,registry:&Registry)->Result<[u8;32],Error>{
        if registry.pool!=self.reservations{return Err(Error::InvalidContext);}
        Ok(self.records.genesis_digest(&registry.encode()?,&[]))
    }
    pub fn initialize(&mut self,pool:&mut impl RegistryPool,
        initial:[u8;32],authorized:[u8;32],registry:&Registry)->Result<(),Error>{
        self.check_geometry(pool)?;
        if self.prepare_initial(registry)?!=authorized{return Err(Error::Authentication);}
        self.records.initialize(pool,initial,authorized,&registry.encode()?,&[])?;
        Ok(())
    }
    /// Explicit one-way migration of the selected arena record. Preserve
    /// every reservation and advance the existing independent NV exactly
    /// once. The trusted administrator retains the arena until recovery.
    pub fn migrate_arena(&mut self,pool:&mut impl RegistryPool,
        arena:RegistryArena,source:&mut dyn RegistrySlots,expected_revision:u64)
        ->Result<u64,Error>{
        self.check_geometry(pool)?;
        let old=self.records.legacy_checkpoint()?;
        if old.revision!=expected_revision{return Err(Error::Authentication);}
        let loc=external::located_region(arena,&old)?;
        if loc.pool()!=self.reservations || loc.quota_volume().is_some() ||
            source.location()!=Some(loc){
            return Err(Error::Authentication);
        }
        // Keep the entire legacy arena and its two NV checkpoint slots
        // disjoint from all destination regions, not just the active
        // source record. Geometry and device identity are trusted setup.
        match self.geometry{
            Placement::Legacy(g)=>{
                let r=g.region();
                arena.check_migration_regions(self.reservations.device_blocks,
                    &[(r.start,r.end-r.start)])?;
            },
            Placement::Incremental(g)=>{
                arena.check_migration_regions(g.device_blocks(),&g.ranges())?;
            },
            Placement::Primary(g)=>{
                arena.check_migration_regions(g.device_blocks(),&g.ranges())?;
            },
        }
        let bytes=external::recover(source,&old)?;
        let registry=Registry::decode(self.reservations,&bytes)?;
        let next=self.records.migrate(pool,&old,&registry.encode()?,&[])?;
        Ok(next.revision)
    }
    pub fn recover(&mut self,pool:&mut impl RegistryPool)
        ->Result<(u64,Registry),Error>{
        let (s,r)=self.current(pool)?;Ok((s.revision,r))
    }
    pub fn grant(&mut self,pool:&mut impl RegistryPool,device:[u8;16])
        ->Result<Grant,Error>{
        let (s,r)=self.current(pool)?;
        let reservation=*r.entries.iter().find(|e|e.device==device).ok_or(Error::Authentication)?;
        Ok(Grant{pool:self.reservations,revision:s.revision,reservation})
    }
    pub fn register(&mut self,pool:&mut impl RegistryPool,
        expected_revision:u64,entry:Reservation)->Result<Grant,Error>{
        let (old,mut r)=self.current(pool)?;
        if old.revision!=expected_revision{return Err(Error::Authentication);}
        r.entries.try_reserve(1).map_err(|_|Error::InvalidContext)?;
        r.entries.push(entry);r.entries.sort_by_key(|e|e.device);
        let r=Registry::new(self.reservations,r.entries)?;
        let next=self.records.publish(pool,&old,&r.encode()?,&[])?;
        Ok(Grant{pool:self.reservations,revision:next.revision,reservation:entry})
    }
    pub fn change_floor(&mut self,pool:&mut impl RegistryPool,
        grant:Grant,authority:&mut impl RootAuthority,graph:&VerifiedGraph,floor:u64)->Result<(),Error>{
        if self.grant(pool,grant.reservation.device)?!=grant{return Err(Error::Authentication);}
        let pin=authority.current()?;
        let root=graph.root();
        let r=grant.reservation;
        if !r.matches_root(root,r.blocks) || !r.matches_pin(pin) ||
            pin.generation!=root.generation || pin.digest!=digest(&root.encode()?){
            return Err(Error::Authentication);
        }
        let geometry=crate::encrypted_storage::Geometry::with_layout(r.blocks,r.layout)?;
        if floor>geometry.capacity(graph)?.allocatable_physical_blocks{return Err(Error::InvalidContext);}
        let (old,mut registry)=self.current(pool)?;
        if old.revision!=grant.revision{return Err(Error::Authentication);}
        registry.entries.iter_mut().find(|e|e.device==r.device).ok_or(Error::Authentication)?.floor=floor;
        let registry=Registry::new(self.reservations,registry.entries)?;
        self.records.publish(pool,&old,&registry.encode()?,&[])?;
        Ok(())
    }
    /// Reclaim predecessors/orphans only after recovering the exact
    /// committed registry and validating its canonical reservation set.
    pub fn reclaim(&mut self,pool:&mut impl RegistryPool)
        ->Result<u64,Error>{
        let (current,_)=self.current(pool)?;
        self.records.reclaim(pool,&current)
    }
}
