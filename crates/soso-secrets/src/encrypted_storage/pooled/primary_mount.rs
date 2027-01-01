//! Experimental installed-primary mount boundary. Provisioned physical
//! identity, geometry, seven independent TPM definitions and unused
//! digests are authenticated by the caller before opening any region.
//! No GPT discovery, implicit provisioning, legacy fallback or EFI permission.
//! This is an offline/maintenance integration entry, not yet a kernel
//! VFS dispatcher. All handles are scoped to one exclusive device lease.
use super::*;
pub mod provision;
pub mod ota;
use crate::{nv_checkpoint::{self,Domain,NvDigest,BlockSlots},
    tpm_authority::{Definition,validate_independent_definitions}};
use soso_storage_pool::{device::lease::{DeviceLease,DynamicGeometry},
    commit::authenticated::dynamic::primary::Primary};
use relocation::{Config,Relocation,retention::Retention};

/// Ordered slots: map, root, location, retention, retirement grant,
/// reclaim journal, legacy role migration journal. Every slot pair is
/// on the same independently identified namespace, outside the pool.
pub const DOMAINS:[Domain;7]=[Domain::DynamicPool,Domain::Root,Domain::VolumeLocation,
    Domain::OtaRetention,Domain::OtaRetire,Domain::OtaReclaim,Domain::OtaRetentionRole];

#[derive(Clone,Debug)]
pub struct AuthorityPlacement{
    pub definition:Definition,
    pub slot_start:u64,
    pub initial:[u8;32],
}
#[derive(Clone,Debug)]
pub struct Profile{
    pub device:[u8;32],
    pub geometry:DynamicGeometry,
    pub config:Config,
    pub transaction:[u8;32],
    pub authorities:[AuthorityPlacement;7],
}
/// A signing/authorization candidate, not an authorization. The
/// trusted caller durably retains the sealed plan before any reservation.
/// No key or plaintext credential escapes the custody scope.
pub struct PreparedDirectCatalog{
    pub plan:CatalogGenesisPlan,
    pub reservation:[u8;32],
}

/// Persistible candidate for approval of the exact selected allocation.
/// No secret material or self-authorization; commitment is pinned
/// independently before the root or location can advance.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct DirectPlacement{
    pub allocation:EncryptedAllocation,
    pub plan_digest:[u8;32],
    pub reservation:[u8;32],
    pub location:[u8;32],
}
impl DirectPlacement{
    pub fn encode(self,profile:&Profile)->Result<[u8;240],Error>{
        if !profile.config.is_direct() || self.plan_digest==[0;32] ||
            self.reservation==[0;32] || self.location==[0;32]{
            return Err(Error::Authentication);
        }
        let a=self.allocation;
        profile.config.check_allocation(a)?;
        let mut bytes=[0;240];bytes[..8].copy_from_slice(b"SOSODP01");
        bytes[8..40].copy_from_slice(&profile.commitment()?);
        bytes[40..72].copy_from_slice(&self.plan_digest);
        bytes[72..104].copy_from_slice(&self.reservation);
        bytes[104..136].copy_from_slice(&self.location);
        bytes[136..168].copy_from_slice(&a.pool);
        bytes[168..200].copy_from_slice(&a.owner);
        for (i,n) in [a.birth,a.volume,a.blocks,a.floor,a.guarantee].into_iter().enumerate(){
            bytes[200+8*i..208+8*i].copy_from_slice(&n.to_le_bytes());
        }
        Ok(bytes)
    }
    pub fn commitment(self,profile:&Profile)->Result<[u8;32],Error>{
        Ok(crate::digest(&self.encode(profile)?))
    }
    pub fn decode(profile:&Profile,bytes:&[u8],authorized:[u8;32])->Result<Self,Error>{
        if bytes.len()!=240 || authorized==[0;32] || crate::digest(bytes)!=authorized ||
            &bytes[..8]!=b"SOSODP01" || bytes[8..40]!=profile.commitment()?{
            return Err(Error::Authentication);
        }
        let n=|at:usize|u64::from_le_bytes(bytes[at..at+8].try_into().unwrap());
        let candidate=Self{
            plan_digest:bytes[40..72].try_into().unwrap(),
            reservation:bytes[72..104].try_into().unwrap(),
            location:bytes[104..136].try_into().unwrap(),
            allocation:EncryptedAllocation{
                pool:bytes[136..168].try_into().unwrap(),owner:bytes[168..200].try_into().unwrap(),
                birth:n(200),volume:n(208),blocks:n(216),floor:n(224),guarantee:n(232)},
        };
        if candidate.encode(profile)?.as_slice()!=bytes{return Err(Error::Authentication);}
        Ok(candidate)
    }
}

/// Explicit, independently authorized maintenance phase. A reservation
/// failure is resolved by Inspect, never by creating a second allocation.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum DirectCatalogStep{
    Reserve{authorized:[u8;32]},
    Inspect{authorized:[u8;32]},
    RecoverReservation{authorized:[u8;32]},
    ResumePlacement{placement:DirectPlacement,authorized:[u8;32]},
    Resume{allocation:EncryptedAllocation,authorized:[u8;32]},
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum DirectCatalogResult{
    Reserved(EncryptedAllocation),
    Unreserved,
    Placement(DirectPlacement),
    Selected(RootPin),
}

/// Exact, externally retained transition plan for the initially
/// selected direct catalog. Migrate before capturing retention so the
/// Primary allocator can create a native typed historical allocation.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct DirectMigration{
    pub prior:soso_storage_pool::commit::authenticated::dynamic::LocationPin,
    pub next:soso_storage_pool::commit::authenticated::dynamic::primary::PrimaryPin,
    pub anchor:relocation::OtaAnchor,
}
impl DirectMigration{
    /// Persist only public authenticated commitments and map locators.
    /// No keys, NV authorizations or plaintext catalog data are encoded.
    /// The independent authorization is retained separately from bytes.
    pub fn encode(self,profile:&Profile)->Result<Vec<u8>,Error>{
        self.commitment(profile)?;
        let prior=self.prior.encode().map_err(|_|Error::Authentication)?;
        let next=self.next.encode().map_err(|_|Error::Authentication)?;
        let mut bytes=Vec::new();
        bytes.try_reserve_exact(8+32+prior.len()+next.len()+160)
            .map_err(|_|Error::InvalidContext)?;
        bytes.extend_from_slice(b"SOSODM01");
        bytes.extend_from_slice(&profile.commitment()?);
        bytes.extend_from_slice(&prior);bytes.extend_from_slice(&next);
        bytes.extend_from_slice(&self.anchor.transaction);
        bytes.extend_from_slice(&self.anchor.location);
        let root=self.anchor.root;
        bytes.extend_from_slice(&root.device);bytes.extend_from_slice(&root.binding);
        bytes.extend_from_slice(&root.key_epoch.to_le_bytes());
        bytes.extend_from_slice(&root.generation.to_le_bytes());
        bytes.extend_from_slice(&root.digest);
        Ok(bytes)
    }

    /// Canonical bounded decoder. An untrusted plan cannot authorize
    /// itself: check the profile and independently pinned commitment.
    pub fn decode(profile:&Profile,bytes:&[u8],authorized:[u8;32])->Result<Self,Error>{
        use soso_storage_pool::commit::authenticated::dynamic::{
            LocationPin,PIN_SIZE,primary::{PrimaryPin,PRIMARY_PIN_BYTES}};
        const P:usize=40+PIN_SIZE;
        const A:usize=P+PRIMARY_PIN_BYTES;
        if authorized==[0;32] || bytes.len()!=A+160 || &bytes[..8]!=b"SOSODM01" ||
            bytes[8..40]!=profile.commitment()?{
            return Err(Error::Authentication);
        }
        let root=RootPin{
            device:bytes[A+64..A+80].try_into().map_err(|_|Error::Authentication)?,
            binding:bytes[A+80..A+112].try_into().map_err(|_|Error::Authentication)?,
            key_epoch:u64::from_le_bytes(bytes[A+112..A+120].try_into().map_err(|_|Error::Authentication)?),
            generation:u64::from_le_bytes(bytes[A+120..A+128].try_into().map_err(|_|Error::Authentication)?),
            digest:bytes[A+128..A+160].try_into().map_err(|_|Error::Authentication)?,
        };
        let plan=Self{
            prior:LocationPin::decode(&bytes[40..P]).map_err(|_|Error::Authentication)?,
            next:PrimaryPin::decode(&bytes[P..A]).map_err(|_|Error::Authentication)?,
            anchor:relocation::OtaAnchor{
                transaction:bytes[A..A+32].try_into().map_err(|_|Error::Authentication)?,
                location:bytes[A+32..A+64].try_into().map_err(|_|Error::Authentication)?,root},
        };
        if plan.commitment(profile)?!=authorized || plan.encode(profile)?.as_slice()!=bytes{
            return Err(Error::Authentication);
        }
        Ok(plan)
    }

    pub fn commitment(self,profile:&Profile)->Result<[u8;32],Error>{
        let p=self.prior;let n=self.next;
        let r=profile.config.request;let root=self.anchor.root;
        if root.device!=r.device || root.binding!=r.binding || root.key_epoch!=r.key_epoch ||
            root.digest==[0;32]{return Err(Error::Authentication);}
        if !profile.config.is_direct() || self.anchor.transaction!=profile.transaction ||
            self.anchor.root.generation!=1 || p.device!=profile.device ||
            p.map.binding!=profile.config.pool || p.start!=profile.geometry.data_start() ||
            p.blocks!=profile.geometry.data_blocks() || n.device!=p.device || n.pool!=p.map.binding ||
            n.start!=p.start || n.blocks!=p.blocks || n.metadata_volume!=p.bank_volume ||
            p.map.generation.checked_add(1)!=Some(n.generation) ||
            n.migration!=crate::digest(&p.encode().map_err(|_|Error::Authentication)?){
            return Err(Error::Authentication);
        }
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();h.update(b"soso installed direct catalog primary migration v1\0");
        h.update(profile.commitment()?);h.update(self.anchor.commitment()?);
        h.update(p.encode().map_err(|_|Error::Authentication)?);
        h.update(n.encode().map_err(|_|Error::Authentication)?);Ok(h.finalize().into())
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum DirectMigrationStep{
    Preview{root:RootPin},
    Resume{plan:DirectMigration,authorized:[u8;32]},
}

impl Profile{
    /// Canonical commitment for independent provisioning. The expected
    /// value must be selected by the trusted boot/maintenance policy,
    /// never read from this disk or computed from untrusted discovery.
    pub fn commitment(&self)->Result<[u8;32],Error>{
        let config=self.config.binding()?;
        if self.device==[0;32] || self.device==self.config.pool || self.transaction==[0;32]{
            return Err(Error::InvalidContext);
        }
        let [pool,journal]=self.geometry.ranges();
        if self.authorities[0].slot_start!=journal.0{return Err(Error::InvalidContext);}
        let mut definitions=Vec::new();
        definitions.try_reserve_exact(DOMAINS.len()).map_err(|_|Error::InvalidContext)?;
        let mut bindings=[[0;32];7];
        let reserved=[self.device,config,self.config.pool,self.config.source,
            self.config.request.binding,[0;32]];
        for (i,p) in self.authorities.iter().enumerate(){
            let end=p.slot_start.checked_add(2).ok_or(Error::InvalidContext)?;
            if p.definition.domain!=DOMAINS[i] || p.initial==[0;32] ||
                end>self.geometry.device_blocks() ||
                (p.slot_start<pool.0+pool.1 && pool.0<end) ||
                self.authorities[..i].iter().any(|q|p.slot_start<q.slot_start+2 && q.slot_start<end){
                return Err(Error::InvalidContext);
            }
            let binding=p.definition.binding()?;
            if reserved.contains(&binding) || bindings[..i].contains(&binding) ||
                p.definition.tpm_identity!=self.authorities[0].definition.tpm_identity{
                return Err(Error::InvalidContext);
            }
            bindings[i]=binding;definitions.push(p.definition.clone());
        }
        validate_independent_definitions(&definitions)?;
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso installed primary role-guarded mount v1\0");
        h.update(self.device);h.update(config);h.update(self.transaction);
        for n in [self.geometry.device_blocks(),pool.0,pool.1,journal.0,journal.1]{
            h.update(n.to_le_bytes());
        }
        for (i,p) in self.authorities.iter().enumerate(){
            h.update([DOMAINS[i] as u8]);h.update(bindings[i]);
            h.update(p.slot_start.to_le_bytes());h.update(p.initial);
        }
        Ok(h.finalize().into())
    }

    /// The actual driver/custodian verifies the physical identity and
    /// constructs the authenticated clients; neither capacity nor NV
    /// bindings supplied by an untrusted adapter establish hardware
    /// identity. Validate the entire profile before the first I/O.
    pub fn check<N:NvDigest>(&self,observed_device:[u8;32],authorized:[u8;32],
        clients:&[N;7])->Result<(),Error>{
        if authorized==[0;32] || observed_device!=self.device || self.commitment()?!=authorized{
            return Err(Error::Authentication);
        }
        for (p,nv) in self.authorities.iter().zip(clients){
            if nv.domain()!=p.definition.domain || nv.binding()!=p.definition.binding()?{
                return Err(Error::Authentication);
            }
        }
        Ok(())
    }

    /// Prepare a deterministic initial empty SOSPDY04 map and a separate
    /// genesis commitment bound to the entire authorized Profile.
    /// This is a candidate for independent authorization, not authority
    /// derived from the target disk. No disk or TPM access occurs.
    pub fn preview_empty_map(&self)->Result<(soso_storage_pool::commit::authenticated::dynamic::LocationPin,[u8;32]),Error>{
        use soso_storage_pool::{Allocator,commit::{CommitError,
            authenticated::dynamic::{self,LocationAuthority,LocationPin}}};
        struct HashOnly;
        impl LocationAuthority for HashOnly{
            fn current(&mut self)->Result<LocationPin,CommitError>{Err(CommitError::Conflict)}
            fn compare_exchange(&mut self,_:LocationPin,_:LocationPin)->Result<(),CommitError>{
                Err(CommitError::Conflict)
            }
            fn sha256(&self,bytes:&[u8])->[u8;32]{crate::digest(bytes)}
        }
        let profile=self.commitment()?;
        let allocator=Allocator::new(self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::InvalidContext)?;
        let pin=dynamic::initial_pin(&HashOnly,self.device,self.config.pool,&allocator)
            .map_err(|_|Error::InvalidContext)?;
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso installed empty pool genesis v1\0");
        h.update(profile);h.update(pin.encode().map_err(|_|Error::InvalidContext)?);
        Ok((pin,h.finalize().into()))
    }

    /// Explicit first payload provisioning step. All six non-map
    /// selectors must still be unused; the map must be unused or
    /// select the exact generation-one authorized empty map. A selected
    /// map is only verified, never repaired or rewritten. This does
    /// not initialize a catalog, publish Primary migration, or mount.
    /// The caller holds exclusive physical and TPM leases throughout.
    pub fn initialize_empty_map<D:BlockDevice,N:NvDigest>(&self,device:&mut D,
        observed_device:[u8;32],authorized:[u8;32],authorized_genesis:[u8;32],
        clients:&mut [N;7])->Result<(),Error>{
        self.check(observed_device,authorized,clients)?;
        let (pin,expected)=self.preview_empty_map()?;
        if authorized_genesis!=expected{return Err(Error::Authentication);}
        let (map_nv,others)=clients.split_first_mut().ok_or(Error::InvalidContext)?;
        for (nv,p) in others.iter_mut().zip(&self.authorities[1..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        let mut lease=DeviceLease::new(device,self.geometry.device_blocks()).map_err(|_|Error::Authentication)?;
        let extra=core::array::from_fn::<_,6,_>(|i|(self.authorities[i+1].slot_start,2));
        let (mut region,mut map_region,_regions)=lease.split_primary(self.geometry,&extra)
            .map_err(|_|Error::Authentication)?;
        let mut slots=BlockSlots::new(&mut map_region)?;
        let p=&self.authorities[0];
        let journal=nv_checkpoint::Journal::new(map_nv,&mut slots,DOMAINS[0],p.definition.binding()?)?;
        let mut map=crate::nv_dynamic::Authority::new(journal,self.device,self.config.pool,
            self.geometry.data_start(),self.geometry.data_blocks()).map_err(|_|Error::Authentication)?;
        let allocator=soso_storage_pool::Allocator::new(self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::InvalidContext)?;
        map.resume_initial_on_device(&mut region,p.initial,
            crate::digest(&pin.encode().map_err(|_|Error::Authentication)?),pin,&allocator)
            .map_err(|_|Error::Authentication)?;
        for (nv,p) in others.iter_mut().zip(&self.authorities[1..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        Ok(())
    }

    /// Generate a fresh encrypted plan using the recovered DataKey.
    /// Only the exact authenticated empty map and unused non-map NV
    /// selectors permit preparation. No writes or NV advances occur.
    /// A caller must persist the result and obtain independent approval
    /// before reservation; do not generate another plan after mutation.
    pub fn prepare_direct_catalog<D:BlockDevice,N:NvDigest>(&self,device:&mut D,
        observed_device:[u8;32],authorized:[u8;32],clients:&mut [N;7],
        key:&DataKey,permissions:layout::InodePermissions)->Result<PreparedDirectCatalog,Error>{
        use soso_storage_pool::commit::authenticated::dynamic::Dynamic;
        self.check(observed_device,authorized,clients)?;
        if !self.config.is_direct(){return Err(Error::Authentication);}
        let (expected,_)=self.preview_empty_map()?;
        let (map_nv,remaining)=clients.split_first_mut().ok_or(Error::InvalidContext)?;
        for (nv,p) in remaining.iter_mut().zip(&self.authorities[1..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        let mut lease=DeviceLease::new(device,self.geometry.device_blocks()).map_err(|_|Error::Authentication)?;
        let extra=core::array::from_fn::<_,6,_>(|i|(self.authorities[i+1].slot_start,2));
        let (region,mut map_region,_regions)=lease.split_primary(self.geometry,&extra)
            .map_err(|_|Error::Authentication)?;
        let mut ms=BlockSlots::new(&mut map_region)?;
        let map=crate::nv_dynamic::Authority::new(nv_checkpoint::Journal::new(map_nv,&mut ms,
            DOMAINS[0],self.authorities[0].definition.binding()?)?,self.device,self.config.pool,
            self.geometry.data_start(),self.geometry.data_blocks()).map_err(|_|Error::Authentication)?;
        let pool=Dynamic::open_leased(region,map,self.device,self.config.pool,
            self.geometry.device_blocks(),self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        if pool.pin().map_err(|_|Error::Authentication)?!=expected{return Err(Error::Authentication);}
        let g=validate_floor(self.config.request,self.config.floor)?;
        let mut plan=CatalogGenesisPlan::prepare(key,self.config.request,g.slots(),permissions)?;
        let (_,_,records)=plan.verify(key,self.config.request,g.slots(),permissions)?;
        if self.config.floor>g.physical_blocks()-2-g.physical_cost(records)?{
            return Err(Error::InvalidContext);
        }
        let reservation=Relocation::<N,BlockSlots<'_,D>>::prepare_direct_reservation(self.config,&plan)?;
        for (nv,p) in remaining.iter_mut().zip(&self.authorities[1..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        Ok(PreparedDirectCatalog{plan,reservation})
    }

    /// Installed-profile direct catalog provisioning, after exact empty
    /// map genesis and before retention or Primary migration. No mounted
    /// handles or arbitrary consumer callbacks escape. All regions and
    /// clients remain bound to the independently authorized profile.
    pub fn direct_catalog<D:BlockDevice,N:NvDigest>(&self,device:&mut D,
        observed_device:[u8;32],authorized:[u8;32],clients:&mut [N;7],
        key:&DataKey,plan:&mut CatalogGenesisPlan,permissions:layout::InodePermissions,
        step:DirectCatalogStep)->Result<DirectCatalogResult,Error>{
        use soso_storage_pool::commit::authenticated::dynamic::Dynamic;
        self.check(observed_device,authorized,clients)?;
        if !self.config.is_direct(){return Err(Error::Authentication);}
        let [map_nv,root_nv,location_nv,remaining @ ..]=clients;
        for (nv,p) in remaining.iter_mut().zip(&self.authorities[3..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        let mut lease=DeviceLease::new(device,self.geometry.device_blocks()).map_err(|_|Error::Authentication)?;
        let extra=core::array::from_fn::<_,6,_>(|i|(self.authorities[i+1].slot_start,2));
        let (region,mut map_region,regions)=lease.split_primary(self.geometry,&extra)
            .map_err(|_|Error::Authentication)?;
        let [mut root_region,mut location_region,_,_,_,_]=regions.try_into().map_err(|_|Error::InvalidContext)?;
        let mut ms=BlockSlots::new(&mut map_region)?;
        let mut rs=BlockSlots::new(&mut root_region)?;
        let mut ls=BlockSlots::new(&mut location_region)?;
        macro_rules! journal{
            ($nv:ident,$slots:ident,$i:expr)=>{
                nv_checkpoint::Journal::new($nv,&mut $slots,DOMAINS[$i],
                    self.authorities[$i].definition.binding()?)?
            }
        }
        let map=crate::nv_dynamic::Authority::new(journal!(map_nv,ms,0),self.device,
            self.config.pool,self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        let mut pool=Dynamic::open_leased(region,map,self.device,self.config.pool,
            self.geometry.device_blocks(),self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        let mut root=crate::nv_root::Authority::new(journal!(root_nv,rs,1),
            crate::nv_root::Config{request:self.config.request,initial:self.authorities[1].initial})?;
        let mut location=Relocation::new(journal!(location_nv,ls,2),self.config)?;
        let initial=self.authorities[2].initial;
        let result=match step{
            DirectCatalogStep::Reserve{authorized}=>{
                if pool.pin().map_err(|_|Error::Authentication)?!=self.preview_empty_map()?.0{
                    return Err(Error::Authentication);
                }
                DirectCatalogResult::Reserved(location.reserve_direct(
                    &mut pool,&mut root,key,initial,plan,authorized,permissions)?)
            },
            DirectCatalogStep::RecoverReservation{authorized}=>{
                match location.recover_direct_reservation(&pool,&mut root,key,initial,
                    plan,authorized,permissions)?{
                    None=>{
                        if pool.pin().map_err(|_|Error::Authentication)?!=self.preview_empty_map()?.0{
                            return Err(Error::Authentication);
                        }
                        DirectCatalogResult::Unreserved
                    },
                    Some(allocation)=>{
                        // The only reachable selected reservation at this
                        // stage is the first transition of the empty map,
                        // with one fresh, still unmapped catalog allocation.
                        // Reject unrelated pool growth before approving it.
                        let prior=self.preview_empty_map()?.0;
                        let current=pool.pin().map_err(|_|Error::Authentication)?;
                        if prior.map.generation.checked_add(1)!=Some(current.map.generation) ||
                            allocation.birth!=current.map.generation ||
                            allocation.volume==current.bank_volume{
                            return Err(Error::Authentication);
                        }
                        let snapshot=pool.snapshot().map_err(|_|Error::Authentication)?;
                        if !snapshot.volumes.iter().any(|v|v.id==allocation.volume && v.extents.is_empty()) ||
                            snapshot.volumes.iter().any(|v|v.id!=current.bank_volume && v.id!=allocation.volume){
                            return Err(Error::Authentication);
                        }
                        let placement=DirectPlacement{allocation,plan_digest:plan.commitment()?,
                            reservation:authorized,
                            location:Relocation::<N,BlockSlots<'_,D>>::prepare_direct(
                                self.config,allocation,plan,key,permissions)?};
                        placement.commitment(self)?;
                        DirectCatalogResult::Placement(placement)
                    },
                }
            },
            DirectCatalogStep::ResumePlacement{placement,authorized}=>{
                if placement.commitment(self)?!=authorized || placement.plan_digest!=plan.commitment()? ||
                    placement.reservation!=Relocation::<N,BlockSlots<'_,D>>::prepare_direct_reservation(self.config,plan)?{
                    return Err(Error::Authentication);
                }
                DirectCatalogResult::Selected(location.resume_direct(&mut pool,&mut root,key,initial,
                    placement.allocation,plan,placement.location,permissions)?)
            },
            DirectCatalogStep::Inspect{authorized}=>DirectCatalogResult::Reserved(
                location.inspect_direct_reservation(&pool,plan,authorized)?),
            DirectCatalogStep::Resume{allocation,authorized}=>DirectCatalogResult::Selected(
                location.resume_direct(&mut pool,&mut root,key,initial,allocation,plan,authorized,permissions)?),
        };
        for (nv,p) in remaining.iter_mut().zip(&self.authorities[3..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        Ok(result)
    }

    /// Explicit migration of an already selected initial direct catalog.
    /// No retention/role/retirement/reclaim state may yet exist. Use the
    /// authenticated map format discriminant, never a failed open as
    /// permission to fall back. Preview is read-only. On a committed
    /// successor, Resume audits it and the exact catalog without writes.
    pub fn direct_primary_migration<D:BlockDevice,N:NvDigest>(&self,device:&mut D,
        observed_device:[u8;32],authorized:[u8;32],clients:&mut [N;7],
        key:&DataKey,step:DirectMigrationStep)->Result<DirectMigration,Error>{
        use crate::nv_dynamic::SelectedMap;
        use soso_storage_pool::commit::authenticated::dynamic::Dynamic;
        self.check(observed_device,authorized,clients)?;
        if !self.config.is_direct(){return Err(Error::Authentication);}
        if let DirectMigrationStep::Resume{plan,authorized}=step{
            if plan.commitment(self)?!=authorized{return Err(Error::Authentication);}
        }
        let [map_nv,root_nv,location_nv,remaining @ ..]=clients;
        for (nv,p) in remaining.iter_mut().zip(&self.authorities[3..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        let mut lease=DeviceLease::new(device,self.geometry.device_blocks()).map_err(|_|Error::Authentication)?;
        let extra=core::array::from_fn::<_,6,_>(|i|(self.authorities[i+1].slot_start,2));
        let (region,mut map_region,regions)=lease.split_primary(self.geometry,&extra)
            .map_err(|_|Error::Authentication)?;
        let [mut rr,mut lr,_,_,_,_]=regions.try_into().map_err(|_|Error::InvalidContext)?;
        let mut ms=BlockSlots::new(&mut map_region)?;
        let mut rs=BlockSlots::new(&mut rr)?;
        let mut ls=BlockSlots::new(&mut lr)?;
        macro_rules! journal{
            ($nv:ident,$slots:ident,$i:expr)=>{
                nv_checkpoint::Journal::new($nv,&mut $slots,DOMAINS[$i],
                    self.authorities[$i].definition.binding()?)?
            }
        }
        let mut map=crate::nv_dynamic::Authority::new(journal!(map_nv,ms,0),self.device,
            self.config.pool,self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        let mut root=crate::nv_root::Authority::new(journal!(root_nv,rs,1),
            crate::nv_root::Config{request:self.config.request,initial:self.authorities[1].initial})?;
        let mut location=Relocation::new(journal!(location_nv,ls,2),self.config)?;
        let result=match map.selected_map().map_err(|_|Error::Authentication)?{
            SelectedMap::Dynamic(prior)=>{
                let mut pool=Dynamic::open_leased(region,map,self.device,self.config.pool,
                    self.geometry.device_blocks(),self.geometry.data_start(),self.geometry.data_blocks())
                    .map_err(|_|Error::Authentication)?;
                if pool.pin().map_err(|_|Error::Authentication)?!=prior{return Err(Error::Authentication);}
                let expected=match step{DirectMigrationStep::Preview{root}=>root,
                    DirectMigrationStep::Resume{plan,..}=>plan.anchor.root};
                let anchor=location.ota_anchor(&mut pool,&mut root,key,self.transaction,expected)?;
                let next=pool.preview_primary_migration().map_err(|_|Error::Authentication)?;
                let candidate=DirectMigration{prior,next,anchor};
                candidate.commitment(self)?;
                if let DirectMigrationStep::Resume{plan,..}=step{
                    if plan!=candidate{return Err(Error::Authentication);}
                    if pool.migrate_primary(crate::digest(&next.encode().map_err(|_|Error::Authentication)?))
                        .map_err(|_|Error::Authentication)?!=next{
                        return Err(Error::Authentication);
                    }
                }
                candidate
            },
            SelectedMap::Primary(current)=>{
                let DirectMigrationStep::Resume{plan,..}=step else{return Err(Error::Authentication);};
                if current!=plan.next{return Err(Error::Authentication);}
                let mut pool=Primary::open_leased(region,map,self.device,self.config.pool,
                    self.geometry.device_blocks(),self.geometry.data_start(),self.geometry.data_blocks())
                    .map_err(|_|Error::Authentication)?;
                pool.audit().map_err(|_|Error::Authentication)?;
                if pool.pin().map_err(|_|Error::Authentication)?!=plan.next ||
                    location.ota_anchor(&mut pool,&mut root,key,self.transaction,plan.anchor.root)?!=plan.anchor{
                    return Err(Error::Authentication);
                }
                plan
            },
        };
        if root.current()?!=result.anchor.root{return Err(Error::Authentication);}
        for (nv,p) in remaining.iter_mut().zip(&self.authorities[3..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        Ok(result)
    }

    /// Explicit initial retention after the authorized direct migration.
    /// Only a native Primary historical allocation is permitted. The
    /// exact migration identity and initial root/location remain pinned;
    /// map revisions may advance to stage the retained ciphertext.
    /// A selected retention record is recovered read-only. This is
    /// provisioning, not OTA activation or a writable mount callback.
    pub fn direct_initial_retention<D:BlockDevice,N:NvDigest>(&self,device:&mut D,
        observed_device:[u8;32],authorized:[u8;32],clients:&mut [N;7],
        key:&DataKey,migration:DirectMigration,authorized_migration:[u8;32],
        authorized_anchor:[u8;32],copy_memory_bytes:usize)
        ->Result<relocation::retention::RetainedRoot,Error>{
        self.check(observed_device,authorized,clients)?;
        if migration.commitment(self)?!=authorized_migration ||
            migration.anchor.commitment()?!=authorized_anchor{return Err(Error::Authentication);}
        let [map_nv,root_nv,location_nv,retention_nv,remaining @ ..]=clients;
        for (nv,p) in remaining.iter_mut().zip(&self.authorities[4..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        let mut lease=DeviceLease::new(device,self.geometry.device_blocks()).map_err(|_|Error::Authentication)?;
        let extra=core::array::from_fn::<_,6,_>(|i|(self.authorities[i+1].slot_start,2));
        let (region,mut map_region,regions)=lease.split_primary(self.geometry,&extra)
            .map_err(|_|Error::Authentication)?;
        let [mut rr,mut lr,mut tr,_,_,_]=regions.try_into().map_err(|_|Error::InvalidContext)?;
        let mut ms=BlockSlots::new(&mut map_region)?;
        let mut rs=BlockSlots::new(&mut rr)?;
        let mut ls=BlockSlots::new(&mut lr)?;
        let mut ts=BlockSlots::new(&mut tr)?;
        macro_rules! journal{
            ($nv:ident,$slots:ident,$i:expr)=>{
                nv_checkpoint::Journal::new($nv,&mut $slots,DOMAINS[$i],
                    self.authorities[$i].definition.binding()?)?
            }
        }
        let map=crate::nv_dynamic::Authority::new(journal!(map_nv,ms,0),self.device,
            self.config.pool,self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        let mut pool=Primary::open_leased(region,map,self.device,self.config.pool,
            self.geometry.device_blocks(),self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        let selected=pool.pin().map_err(|_|Error::Authentication)?;
        let n=migration.next;
        if selected.device!=n.device || selected.pool!=n.pool || selected.start!=n.start ||
            selected.blocks!=n.blocks || selected.metadata_volume!=n.metadata_volume ||
            selected.migration!=n.migration || selected.generation<n.generation ||
            (selected.generation==n.generation && selected!=n){
            return Err(Error::Authentication);
        }
        let mut root=crate::nv_root::Authority::new(journal!(root_nv,rs,1),
            crate::nv_root::Config{request:self.config.request,initial:self.authorities[1].initial})?;
        let mut location=Relocation::new(journal!(location_nv,ls,2),self.config)?;
        let mut retention=Retention::new(journal!(retention_nv,ts,3),self.config,self.transaction)?;
        let record=retention.resume_initial_direct(&mut location,&mut pool,&mut root,key,
            self.authorities[3].initial,migration.anchor,authorized_anchor,copy_memory_bytes)?;
        pool.audit().map_err(|_|Error::Authentication)?;
        if root.current()?!=migration.anchor.root{return Err(Error::Authentication);}
        for (nv,p) in remaining.iter_mut().zip(&self.authorities[4..]){
            if nv.read_authenticated().map_err(|_|Error::Authentication)?!=p.initial{
                return Err(Error::Authentication);
            }
        }
        Ok(record)
    }

    /// Reopen only an already selected primary catalog, with mandatory
    /// role/reclaim gates. No direct raw or unguarded mount handle is
    /// issued. The callback receives verified Storage and its exact
    /// independently selected root authority; it cannot outlive this
    /// lease. Trusted filesystem consumer only, not a user-facing API.
    pub fn with_mount<D:BlockDevice,N:NvDigest,C:Consumer>(&self,device:&mut D,
        observed_device:[u8;32],authorized:[u8;32],clients:&mut [N;7],
        key:&DataKey,consumer:&mut C)->Result<C::Output,Error>{
        self.check(observed_device,authorized,clients)?;
        let mut lease=DeviceLease::new(device,self.geometry.device_blocks()).map_err(|_|Error::Authentication)?;
        let extra=core::array::from_fn::<_,6,_>(|i|(self.authorities[i+1].slot_start,2));
        let (region,mut map_region,regions)=lease.split_primary(self.geometry,&extra)
            .map_err(|_|Error::Authentication)?;
        let [mut root_region,mut location_region,mut retention_region,mut grant_region,
            mut reclaim_region,mut role_region]=regions.try_into().map_err(|_|Error::InvalidContext)?;
        let [map_nv,root_nv,location_nv,retention_nv,grant_nv,reclaim_nv,role_nv]=clients;
        let mut map_slots=BlockSlots::new(&mut map_region)?;
        let mut root_slots=BlockSlots::new(&mut root_region)?;
        let mut location_slots=BlockSlots::new(&mut location_region)?;
        let mut retention_slots=BlockSlots::new(&mut retention_region)?;
        let mut grant_slots=BlockSlots::new(&mut grant_region)?;
        let mut reclaim_slots=BlockSlots::new(&mut reclaim_region)?;
        let mut role_slots=BlockSlots::new(&mut role_region)?;
        macro_rules! journal{
            ($nv:ident,$slots:ident,$i:expr)=>{
                nv_checkpoint::Journal::new($nv,&mut $slots,DOMAINS[$i],
                    self.authorities[$i].definition.binding()?)?
            }
        }
        let map=crate::nv_dynamic::Authority::new(journal!(map_nv,map_slots,0),self.device,
            self.config.pool,self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        let mut pool=Primary::open_leased(region,map,self.device,self.config.pool,
            self.geometry.device_blocks(),self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        let mut root=crate::nv_root::Authority::new(journal!(root_nv,root_slots,1),
            crate::nv_root::Config{request:self.config.request,initial:self.authorities[1].initial})?;
        let mut location=Relocation::new(journal!(location_nv,location_slots,2),self.config)?;
        let mut retention=Retention::new(journal!(retention_nv,retention_slots,3),self.config,self.transaction)?;
        let mut grant=journal!(grant_nv,grant_slots,4);
        let mut reclaim=journal!(reclaim_nv,reclaim_slots,5);
        let mut role=journal!(role_nv,role_slots,6);
        let (mut device,mut root)=retention.open_primary_role_guarded(&mut location,&mut pool,
            &mut root,key,&mut grant,self.authorities[4].initial,&mut reclaim,self.authorities[5].initial,
            &mut role,self.authorities[6].initial)?;
        let mut storage=Storage::attach_current(&mut device,&mut root)?;
        let slots=validate_floor(self.config.request,self.config.floor)?.slots();
        storage.verify_current(key,slots)?;
        if root.current()?!=storage.active_pin{return Err(Error::Authentication);}
        let output=consumer.consume(&mut storage,&mut root,key,slots)?;
        storage.verify_current(key,slots)?;
        if root.current()?!=storage.active_pin{return Err(Error::Authentication);}
        Ok(output)
    }
}

/// Scoped trusted consumer, with an independently authenticated current
/// catalog. Implementations must not grant raw user writes or bypass DAC.
/// The generic method prevents returning a borrowed device/root handle.
pub trait Consumer{
    type Output;
    fn consume<D:BlockDevice,A:RootAuthority>(&mut self,storage:&mut Storage<'_,D>,
        root:&mut A,key:&DataKey,slots:u64)->Result<Self::Output,Error>;
}

#[cfg(test)]
mod tests{
    use super::*;
    use soso_hw::tpm::nv;
    use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;
    struct NoIo{domain:Domain,binding:[u8;32]}
    impl WireNvDigest for NoIo{
        fn read_authenticated(&mut self)->Result<[u8;32],sosofs::FsError>{panic!("unexpected NV I/O")}
        fn extend_once(&mut self,_:[u8;32],_:[u8;32])->Result<[u8;32],sosofs::FsError>{
            panic!("unexpected NV mutation")
        }
    }
    impl NvDigest for NoIo{
        fn domain(&self)->Domain{self.domain}
        fn binding(&self)->[u8;32]{self.binding}
    }
    fn profile()->Profile{
        let request=GenesisRequest{device:[2;16],binding:[3;32],key_epoch:1,
            layout:Layout::Pairs,physical_blocks:64};
        Profile{device:[11;32],geometry:DynamicGeometry::new(544,(16,512),(0,2)).unwrap(),
            config:Config{source:[4;32],pool:[5;32],request,guarantee:64,floor:0},
            transaction:[6;32],authorities:core::array::from_fn(|i|{
                let mut name=[i as u8+1;34];
                name[..2].copy_from_slice(&nv::SHA256.to_be_bytes());
                AuthorityPlacement{definition:Definition{device:[2;16],tpm_identity:[9;32],
                    domain:DOMAINS[i],index:0x01501240+i as u32,name,
                    attributes:nv::AUTHREAD|nv::WRITTEN|(1<<2)|0x40,policy:Vec::new()},
                    slot_start:2*i as u64,initial:[i as u8+10;32]}
            })}
    }
    struct GenesisNv{domain:Domain,binding:[u8;32],value:[u8;32],fail:u8,writes:usize}
    impl WireNvDigest for GenesisNv{
        fn read_authenticated(&mut self)->Result<[u8;32],sosofs::FsError>{Ok(self.value)}
        fn extend_once(&mut self,old:[u8;32],c:[u8;32])->Result<[u8;32],sosofs::FsError>{
            if old!=self.value || self.fail==1{return Err(sosofs::FsError::Io);}
            let mut input=[0;64];input[..32].copy_from_slice(&old);input[32..].copy_from_slice(&c);
            self.value=crate::digest(&input);self.writes+=1;
            if self.fail==2{return Err(sosofs::FsError::Io);}
            Ok(self.value)
        }
    }
    impl NvDigest for GenesisNv{
        fn domain(&self)->Domain{self.domain}
        fn binding(&self)->[u8;32]{self.binding}
    }
    #[test]
    fn primary_ota_placement_is_independent_and_genesis_and_begin_resume(){
        use ota::{Placement,Phase,ResultState};
        use block_dev::MemBlockDevice;
        let mut p=profile();p.config.source=[0;32];
        p.geometry=DynamicGeometry::new(2064,(16,2048),(0,2)).unwrap();
        let profile_pin=p.commitment().unwrap();
        let (_,map_genesis)=p.preview_empty_map().unwrap();
        let request=p.config.request;
        let key=DataKey::generate(request.device,request.binding,request.key_epoch).unwrap();
        let permissions=layout::InodePermissions{uid:0,gid:0,mode:0o755};
        let mut clients=core::array::from_fn(|i|GenesisNv{domain:DOMAINS[i],
            binding:p.authorities[i].definition.binding().unwrap(),
            value:p.authorities[i].initial,fail:0,writes:0});
        let mut disk=MemBlockDevice::new(p.geometry.device_blocks());
        p.initialize_empty_map(&mut disk,p.device,profile_pin,map_genesis,&mut clients).unwrap();
        let prepared=p.prepare_direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,permissions).unwrap();
        let mut plan=prepared.plan;
        let reserved=prepared.reservation;
        p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,&mut plan,
            permissions,DirectCatalogStep::Reserve{authorized:reserved}).unwrap();
        let DirectCatalogResult::Placement(placement)=p.direct_catalog(&mut disk,p.device,profile_pin,
            &mut clients,&key,&mut plan,permissions,DirectCatalogStep::RecoverReservation{authorized:reserved})
            .unwrap() else{panic!("placement expected");};
        let DirectCatalogResult::Selected(initial_root)=p.direct_catalog(&mut disk,p.device,profile_pin,
            &mut clients,&key,&mut plan,permissions,DirectCatalogStep::ResumePlacement{
                placement,authorized:placement.commitment(&p).unwrap()}).unwrap()
            else{panic!("root expected");};
        let migration=p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
            DirectMigrationStep::Preview{root:initial_root}).unwrap();
        let authorized=migration.commitment(&p).unwrap();
        p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
            DirectMigrationStep::Resume{plan:migration,authorized}).unwrap();
        p.direct_initial_retention(&mut disk,p.device,profile_pin,&mut clients,&key,
            migration,authorized,migration.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap();


        let mut definition=p.authorities[0].definition.clone();
        definition.domain=Domain::OtaInventory;
        definition.index+=7;
        definition.name[2..].fill(42);
        let placement=Placement{authority:AuthorityPlacement{definition,slot_start:14,initial:[83;32]}};
        let placement_pin=placement.commitment(&p).unwrap();
        let mut nv=GenesisNv{domain:Domain::OtaInventory,
            binding:placement.authority.definition.binding().unwrap(),
            value:placement.authority.initial,fail:0,writes:0};
        let mut wrong=placement.clone();wrong.authority.slot_start=12;
        assert!(wrong.commitment(&p).is_err());
        wrong=placement.clone();wrong.authority.slot_start=16;
        assert!(wrong.commitment(&p).is_err());
        wrong=placement.clone();wrong.authority.definition.index=p.authorities[1].definition.index;
        assert!(wrong.commitment(&p).is_err());
        wrong=placement.clone();wrong.authority.definition.tpm_identity=[99;32];
        assert!(wrong.commitment(&p).is_err());
        let before=disk.clone();
        assert!(p.ota_inventory_phase(&mut disk,p.device,profile_pin,&mut clients,&key,
            &placement,[0;32],&mut nv,Phase::Inspect).is_err());
        assert_eq!(disk.data(),before.data());
        macro_rules! phase{
            ($step:expr)=>{p.ota_inventory_phase(&mut disk,p.device,profile_pin,&mut clients,&key,
                &placement,placement_pin,&mut nv,$step)}
        }
        let ResultState::Genesis(authorized)=phase!(Phase::PreviewGenesis).unwrap()
            else{panic!("genesis expected");};
        assert_eq!(disk.data(),before.data());
        assert!(phase!(Phase::Inspect).is_err());
        assert!(phase!(Phase::InspectRecovery).is_err());
        assert_eq!(disk.data(),before.data());
        assert!(phase!(Phase::Initialize{authorized:[0;32]}).is_err());
        assert_eq!(disk.data(),before.data());
        // A failed extend before selection leaves staged registry
        // bytes, not authority to replace any selected history.
        nv.fail=1;
        assert!(phase!(Phase::Initialize{authorized}).is_err());
        assert_eq!(nv.writes,0);
        nv.fail=0;
        let staged=disk.clone();
        assert_eq!(phase!(Phase::PreviewGenesis).unwrap(),ResultState::Genesis(authorized));
        assert_eq!(disk.data(),staged.data());
        nv.fail=2;
        assert!(phase!(Phase::Initialize{authorized}).is_err());
        nv.fail=0;
        let selected=disk.clone();
        let ResultState::Status{root,history}=phase!(Phase::Initialize{authorized}).unwrap()
            else{panic!("status expected");};
        assert_eq!(root,initial_root);assert!(history.entries().is_empty());
        assert_eq!(nv.writes,1);assert_eq!(disk.data(),selected.data());
        assert_eq!(phase!(Phase::PreviewGenesis).unwrap(),ResultState::Genesis(authorized));
        assert_eq!(disk.data(),selected.data());
        use relocation::inventory::recovery::{Action,Status};
        assert_eq!(phase!(Phase::InspectRecovery).unwrap(),ResultState::Recovery(Status{
            root:initial_root,revision:1,transaction:None,action:Action::VerifyBaseline}));
        assert_eq!(nv.writes,1);assert_eq!(disk.data(),selected.data());
        let transaction=[90;32];let release=[91;32];
        let authorities=core::array::from_fn(|i|[100+i as u8;32]);
        let ResultState::Candidate{transaction,plan,commitment}=phase!(Phase::PreviewBegin{
            transaction,release,authorities}).unwrap() else{panic!("candidate expected");};
        assert_eq!(disk.data(),selected.data());
        nv.fail=2;
        let begin=Phase::Begin{transaction,plan,authorized:commitment};
        assert!(phase!(begin).is_err());
        nv.fail=0;
        let selected=disk.clone();
        let ResultState::Status{root,history}=phase!(begin).unwrap()
            else{panic!("status expected");};
        assert_eq!(root,initial_root);assert_eq!(history.pending().unwrap().transaction,transaction);
        assert_eq!(nv.writes,2);assert_eq!(disk.data(),selected.data());
        assert!(phase!(Phase::Initialize{authorized}).is_err());
        assert!(phase!(Phase::PreviewGenesis).is_err());
        assert!(phase!(Phase::PreviewBegin{transaction:[120;32],release:[121;32],
            authorities:core::array::from_fn(|i|[122+i as u8;32])}).is_err());
        assert_eq!(phase!(Phase::Inspect).unwrap(),ResultState::Status{root,history});
        assert_eq!(phase!(Phase::InspectRecovery).unwrap(),ResultState::Recovery(Status{
            root:initial_root,revision:2,transaction:Some(transaction.anchor.transaction),
            action:Action::ResumePreparation}));
        assert_eq!(nv.writes,2);
        assert_eq!(disk.data(),selected.data());
    }

    #[cfg(feature="a2-confirmation")]
    #[test]
    fn primary_prepared_ota_applies_and_recovers_every_selected_root(){
        primary_prepared_ota_fixture(false,false,false);
    }

    #[cfg(feature="a2-confirmation")]
    #[test]
    fn primary_prepared_ota_reverts_partial_apply_from_detached_archive(){
        primary_prepared_ota_fixture(true,false,false);
    }

    #[cfg(feature="a2-confirmation")]
    #[test]
    fn primary_trial_response_loss_never_reissues_launch_permit(){
        primary_prepared_ota_fixture(false,true,false);
    }

    #[cfg(feature="a2-confirmation")]
    #[test]
    fn primary_multiplexed_ota_reaches_trial_with_one_auxiliary_selector(){
        primary_prepared_ota_fixture(false,false,true);
    }

    #[cfg(feature="a2-confirmation")]
    #[test]
    fn primary_multiplexed_trial_response_loss_never_reissues_permit(){
        primary_prepared_ota_fixture(false,true,true);
    }

    #[cfg(feature="a2-confirmation")]
    #[test]
    fn primary_multiplexed_partial_apply_selects_reversal_before_firmware(){
        primary_prepared_ota_fixture(true,false,true);
    }

    /// Directory `name` of `parent`, created only when it does not exist:
    /// a second operation shares the parents of the first one.
    #[cfg(feature="a2-confirmation")]
    fn fixture_directory<D:block_dev::BlockDevice>(storage:&mut Storage<'_,D>,authority:&mut impl RootAuthority,
        key:&DataKey,parent:u64,name:&str,slots:u64)->u64{
        use sosofs::encrypted_catalog::Value;
        let found=storage.ota_scope_items(authority,key,slots).unwrap().iter().find_map(|i|match &i.value{
            Value::Dirent{child,name:n} if i.key.inode==parent && n.as_slice()==name.as_bytes()=>Some(*child),
            _=>None,
        });
        found.unwrap_or_else(||storage.create_catalog_directory(authority,key,parent,name,
            layout::InodePermissions{uid:0,gid:0,mode:0o755},1,slots,0).unwrap().0)
    }

    #[cfg(feature="a2-confirmation")]
    fn primary_prepared_ota_fixture(revert:bool,lose_trial:bool,multiplexed:bool){
        // Every scenario is expanded in one unoptimized function, whose
        // frame alone exceeds the 2 MiB of a test thread. This says nothing
        // about the kernel stack, which these tests do not measure.
        extern crate std;
        let run=std::thread::Builder::new().stack_size(32*1024*1024)
            .spawn(move||primary_prepared_ota_scenario(revert,lose_trial,multiplexed)).unwrap().join();
        if let Err(panic)=run{std::panic::resume_unwind(panic);}
    }

    #[cfg(feature="a2-confirmation")]
    fn primary_prepared_ota_scenario(revert:bool,lose_trial:bool,multiplexed:bool){
        use relocation::inventory::{Inventory,Transaction,Transition,preparation,confirmation,Outcome,
            auxiliary::{Auxiliary,Identity as LogicalIdentity}};
        use crate::encrypted_storage::read_view::ReadView;
        use block_dev::MemBlockDevice;
        use soso_update_core::{sha256,hex_sha256,txn::{
            TxnId,TxnState,TxnEvent,bootrec::{BootRecord,BoundBootRecord,Decision,
                NATIVE_SLOT_SIZE,NATIVE_BOOTREC_SIZE},
            kernel_pair::{self,Phase},journal::{Contenido,Progreso},
            metadata::{FileMetadata,release::ReleaseMetadata},
            native_plan::{self,FileImage},punto::Punto}};
        let mut p=profile();p.config.source=[0;32];
        p.geometry=DynamicGeometry::new(8208,(16,8192),(0,2)).unwrap();
        p.config.request.physical_blocks=1022;p.config.guarantee=1022;
        let profile_pin=p.commitment().unwrap();
        let (_,map_genesis)=p.preview_empty_map().unwrap();
        let request=p.config.request;
        let key=DataKey::generate(request.device,request.binding,request.key_epoch).unwrap();
        let permissions=layout::InodePermissions{uid:0,gid:0,mode:0o755};
        let slots=validate_floor(request,p.config.floor).unwrap().slots();
        let mut clients=core::array::from_fn(|i|GenesisNv{domain:DOMAINS[i],
            binding:p.authorities[i].definition.binding().unwrap(),
            value:p.authorities[i].initial,fail:0,writes:0});
        let mut disk=MemBlockDevice::new(p.geometry.device_blocks());
        p.initialize_empty_map(&mut disk,p.device,profile_pin,map_genesis,&mut clients).unwrap();
        let prepared=p.prepare_direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,permissions).unwrap();
        let mut plan=prepared.plan;
        let reserved=prepared.reservation;
        p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,&mut plan,
            permissions,DirectCatalogStep::Reserve{authorized:reserved}).unwrap();
        let DirectCatalogResult::Placement(placement)=p.direct_catalog(&mut disk,p.device,profile_pin,
            &mut clients,&key,&mut plan,permissions,DirectCatalogStep::RecoverReservation{authorized:reserved})
            .unwrap() else{panic!("placement expected");};
        let DirectCatalogResult::Selected(initial_root)=p.direct_catalog(&mut disk,p.device,profile_pin,
            &mut clients,&key,&mut plan,permissions,DirectCatalogStep::ResumePlacement{
                placement,authorized:placement.commitment(&p).unwrap()}).unwrap()
            else{panic!("root expected");};
        let migration=p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
            DirectMigrationStep::Preview{root:initial_root}).unwrap();
        let authorized=migration.commitment(&p).unwrap();
        p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
            DirectMigrationStep::Resume{plan:migration,authorized}).unwrap();
        p.direct_initial_retention(&mut disk,p.device,profile_pin,&mut clients,&key,
            migration,authorized,migration.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap();

        // Separate disposable inventory authority/slots. No changes to
        // the seven baseline profile authorities or to firmware.
        let mut nv=GenesisNv{domain:Domain::OtaInventory,binding:[80;32],value:[81;32],fail:0,writes:0};
        let mut nv_disk=MemBlockDevice::new(2);
        macro_rules! open{
            ($inventory:ident,$pool:ident,$root:ident,$location:ident,$body:block)=>{{
                let mut lease=DeviceLease::new(&mut disk,p.geometry.device_blocks()).unwrap();
                let (region,mut map_region,regions)=lease.split_primary(p.geometry,&[
                    (2,2),(4,2),(6,2),(8,2),(10,2),(12,2)]).unwrap();
                let [mut rr,mut lr,_,_,_,_]=regions.try_into().ok().unwrap();
                let [map_nv,root_nv,location_nv,_,_,_,_]=&mut clients;
                let mut ms=BlockSlots::new(&mut map_region).unwrap();
                let mut rs=BlockSlots::new(&mut rr).unwrap();
                let mut ls=BlockSlots::new(&mut lr).unwrap();
                let map=crate::nv_dynamic::Authority::new(nv_checkpoint::Journal::new(map_nv,&mut ms,
                    DOMAINS[0],p.authorities[0].definition.binding().unwrap()).unwrap(),p.device,
                    p.config.pool,p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                let mut $pool=Primary::open_leased(region,map,p.device,p.config.pool,p.geometry.device_blocks(),
                    p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                let mut $root=crate::nv_root::Authority::new(nv_checkpoint::Journal::new(root_nv,&mut rs,
                    DOMAINS[1],p.authorities[1].definition.binding().unwrap()).unwrap(),
                    crate::nv_root::Config{request,initial:p.authorities[1].initial}).unwrap();
                let mut $location=Relocation::new(nv_checkpoint::Journal::new(location_nv,&mut ls,
                    DOMAINS[2],p.authorities[2].definition.binding().unwrap()).unwrap(),p.config).unwrap();
                let mut is=BlockSlots::new(&mut nv_disk).unwrap();
                let mut $inventory=Inventory::new(nv_checkpoint::Journal::new(&mut nv,&mut is,
                    Domain::OtaInventory,[80;32]).unwrap(),&p).unwrap();
                $body
            }}
        }

        let mut logical_nv=GenesisNv{domain:Domain::OtaAuxiliary,binding:[84;32],
            value:[85;32],fail:0,writes:0};
        let mut logical_disk=MemBlockDevice::new(2);
        // Every operation reopens the two independent physical
        // selectors. No per-transaction logical cell is an NvDigest.
        macro_rules! with_mux{
            ($inventory:ident,$pool:ident,$root:ident,$location:ident,$aux:ident,$body:block)=>{
                open!($inventory,$pool,$root,$location,{
                    let mut slots=BlockSlots::new(&mut logical_disk).unwrap();
                    let mut $aux=Auxiliary::new(nv_checkpoint::Journal::new(&mut logical_nv,
                        &mut slots,Domain::OtaAuxiliary,[84;32]).unwrap(),&p,[80;32]).unwrap();
                    $body
                })
            }
        }
        let image=|b:&[u8],mode:u16,mtime:u64|FileImage{
            content:Contenido::de(b),metadata:FileMetadata{uid:0,gid:0,mode,mtime}};
        let old_kernel=b"old kernel";
        let new_kernel=b"new kernel";
        let old_release=b"version=1.0.0\n";
        let kh=hex_sha256(new_kernel);
        let app=hex_sha256(b"new");
        let add=hex_sha256(b"added");
        let pack=hex_sha256(b"newadded");
        let manifest=alloc::format!("SOSOREL v1\nversion=1.1.0\nbuild=test\nfecha=now\nkernel {kh} 10\npack {pack} 8\nf {app} 0 3 bin/app\nf {add} 3 5 bin/add\n");
        let release_identity=alloc::format!("version=1.1.0\nbuild=test\nfecha=now\nkernel={kh}\n");
        let before:BTreeMap<alloc::string::String,FileImage>=BTreeMap::from([
            ("bin/app".into(),image(b"old",0o644,2)),
            ("bin/remove".into(),image(b"remove",0o644,2)),
            ("bin/empty".into(),image(b"",0o644,2)),
            ("etc/soso-release".into(),image(old_release,0o644,2))]);
        let after:BTreeMap<alloc::string::String,FileImage>=BTreeMap::from([
            ("bin/app".into(),image(b"new",0o755,3)),
            ("bin/add".into(),image(b"added",0o644,2)),
            ("bin/empty".into(),before["bin/empty"].clone()),
            ("etc/soso-release".into(),image(release_identity.as_bytes(),0o644,2))]);
        let release=ReleaseMetadata::new(manifest.as_bytes(),after.iter()
            .filter(|(path,_)|path.as_str()!="bin/empty")
            .map(|(path,img)|(path.clone(),img.metadata)).collect()).unwrap();
        let release_raw=release.format(manifest.as_bytes()).unwrap();
        let id=TxnId::from_manifest(manifest.as_bytes());
        let plan=native_plan::build(id,"1.1.0","1.0.0",Contenido::de(new_kernel),
            Contenido::de(old_kernel),&before,&after).unwrap();
        let mut j=plan.journal;j.estado=TxnState::Preparado;j.seq=1;
        for e in &mut j.entradas{e.progreso=Progreso::Respaldado;}
        let metadata_raw=plan.metadata.format(&j).unwrap();
        let mut entries=j.entradas.clone();
        for e in &mut entries{e.nuevo=None;}
        let point=Punto::nuevo(id,"1.0.0","fixture","esp",Contenido::de(old_kernel),entries);
        let mut armed=BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",1).con_punto(id);
        armed.elevar_suelo("1.0.0").unwrap();
        let bound=BoundBootRecord::new(armed.clone(),sha256(&release_raw),sha256(&metadata_raw)).unwrap();
        let mut boot=alloc::vec![0;NATIVE_BOOTREC_SIZE];
        // The approved bound record is prospective until the EFI
        // publisher observes the selected prepared root.
        let mut pair=kernel_pair::Record::new(id,"1.1.0","1.0.0",
            Contenido::de(new_kernel),Contenido::de(old_kernel)).unwrap();
        let mut pair_image=alloc::vec![0;kernel_pair::IMAGE_SIZE];
        let transaction=with_mux!(inventory,pool,root,location,logical,{
            let approval=inventory.genesis_commitment().unwrap();
            inventory.initialize(&mut pool,[81;32],approval).unwrap();
            {
                let (mut device,mut authority)=location.attach_pooled(&mut pool,&mut root).unwrap();
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let file=layout::InodePermissions{uid:0,gid:0,mode:0o644};
                let bin=storage.create_catalog_directory(&mut authority,&key,1,"bin",permissions,1,slots,0).unwrap().0;
                let etc=storage.create_catalog_directory(&mut authority,&key,1,"etc",permissions,1,slots,0).unwrap().0;
                storage.create_catalog_directory(&mut authority,&key,1,"lib",permissions,1,slots,0).unwrap();
                for (parent,name,bytes) in [(bin,"app",b"old".as_slice()),(bin,"remove",b"remove".as_slice()),
                    (bin,"empty",b"".as_slice()),(etc,"soso-release",old_release.as_slice()),
                    (etc,"wifi.conf",b"private".as_slice())]{
                    storage.create_catalog_file(&mut authority,&key,parent,name,file,2,bytes,slots,0).unwrap();
                }
            };
            let live=root.current().unwrap();
            let anchor=location.ota_anchor(&mut pool,&mut root,&key,id.0,live).unwrap();
            let release=sha256(&release_raw);
            let authorities=if multiplexed{
                let approval=logical.preview_genesis(&mut pool,[85;32]).unwrap();
                logical.initialize(&mut pool,[85;32],approval).unwrap();
                logical.authorities(LogicalIdentity::new(anchor,release).unwrap()).unwrap()
            }else{core::array::from_fn(|i|[100+i as u8;32])};
            let transaction=Transaction{anchor,release,authorities};
            let transition=Transition::Begin(transaction);
            let (plan,approval)=inventory.preview(&mut pool,transition).unwrap();
            inventory.publish(&mut location,&mut pool,&mut root,&key,transition,plan,approval).unwrap();
            transaction
        });
        let mut retain_nv=GenesisNv{domain:Domain::OtaRetention,binding:transaction.authorities[0],
            value:[82;32],fail:0,writes:0};
        let mut retain_disk=MemBlockDevice::new(2);
        let domains=[Domain::OtaRestore,Domain::OtaCoordinator,Domain::OtaRetire,Domain::OtaReclaim];
        let initials=[[83;32],[84;32],[85;32],[86;32]];
        let mut auxiliary:[GenesisNv;4]=core::array::from_fn(|i|GenesisNv{domain:domains[i],
            binding:transaction.authorities[i+1],value:initials[i],fail:0,writes:0});
        let mut aux_disks:[MemBlockDevice;4]=core::array::from_fn(|_|MemBlockDevice::new(2));
        // Recreate every journal handle for each operation; the bytes
        // and NV selectors, not Rust state, survive the injected cut.
        macro_rules! with_txn{
            ($inventory:ident,$pool:ident,$root:ident,$location:ident,$retention:ident,$journals:ident,$body:block)=>{
                open!($inventory,$pool,$root,$location,{
                    let mut ts=BlockSlots::new(&mut retain_disk).unwrap();
                    let mut $retention=Retention::new(nv_checkpoint::Journal::new(&mut retain_nv,&mut ts,
                        Domain::OtaRetention,transaction.authorities[0]).unwrap(),p.config,id.0).unwrap();
                    let [a,b,c,d]=&mut auxiliary;
                    let [da,db,dc,dd]=&mut aux_disks;
                    let mut sa=BlockSlots::new(da).unwrap();let mut sb=BlockSlots::new(db).unwrap();
                    let mut sc=BlockSlots::new(dc).unwrap();let mut sd=BlockSlots::new(dd).unwrap();
                    let mut ja=nv_checkpoint::Journal::new(a,&mut sa,domains[0],transaction.authorities[1]).unwrap();
                    let mut jb=nv_checkpoint::Journal::new(b,&mut sb,domains[1],transaction.authorities[2]).unwrap();
                    let mut jc=nv_checkpoint::Journal::new(c,&mut sc,domains[2],transaction.authorities[3]).unwrap();
                    let mut jd=nv_checkpoint::Journal::new(d,&mut sd,domains[3],transaction.authorities[4]).unwrap();
                    let mut $journals=[&mut ja,&mut jb,&mut jc,&mut jd];
                    $body
                })
            }
        }
        if multiplexed{
            let logical_id=LogicalIdentity::new(transaction.anchor,transaction.release).unwrap();
            let (enroll,approval)=with_mux!(inventory,pool,root,location,logical,{
                logical.preview_enrollment(&mut pool,&mut inventory,logical_id).unwrap()
            });
            with_mux!(inventory,pool,root,location,logical,{
                logical.select_enrollment(&mut pool,&mut inventory,logical_id,enroll,approval).unwrap();
            });
            let record=with_mux!(inventory,pool,root,location,logical,{
                logical.stage_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                    logical_id,transaction.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap()
            });
            let (plan,approval)=with_mux!(inventory,pool,root,location,logical,{
                logical.preview_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                    logical_id,record).unwrap()
            });
            with_mux!(inventory,pool,root,location,logical,{
                logical.select_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                    logical_id,record,plan,approval).unwrap();
                let (plan,approval)=inventory.preview(&mut pool,Transition::BindRetention(record)).unwrap();
                logical.bind_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                    logical_id,record,plan,approval).unwrap();
                assert_eq!(inventory.verify_ready_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,id.0,transaction.release).unwrap(),record);
            });
            assert_eq!(logical_nv.writes,3);
        }else{
            with_txn!(inventory,pool,root,location,retention,journals,{
                let record=inventory.capture_pending(&mut location,&mut pool,&mut root,&key,&mut retention,
                    [82;32],id.0,transaction.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap();
                let (plan,approval)=inventory.preview(&mut pool,Transition::BindRetention(record)).unwrap();
                inventory.bind_retention(&mut location,&mut pool,&mut root,&key,&mut retention,
                    record,plan,approval).unwrap();
                assert_eq!(inventory.verify_ready(&mut location,&mut pool,&mut root,&key,&mut retention,
                    id.0,transaction.release).unwrap(),record);
            });
        }
        open!(inventory,pool,root,location,{
            let (mut device,mut authority)=location.attach_pooled(&mut pool,&mut root).unwrap();
            let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
            macro_rules! dir{
                ($p:expr,$n:expr)=>{storage.create_catalog_directory(&mut authority,&key,$p,$n,
                    permissions,1,slots,0).unwrap().0}
            }
            macro_rules! file{
                ($p:expr,$n:expr,$b:expr)=>{storage.create_catalog_file(&mut authority,&key,$p,$n,
                    layout::InodePermissions{uid:0,gid:0,mode:0o644},2,$b,slots,0).unwrap()}
            }
            let var=dir!(1,"var");let lib=dir!(var,"lib");let base=dir!(lib,"soso-update");
            let op=dir!(base,&id.dir());
            file!(op,"diario.1",&j.format());
            file!(op,"punto.rec",&point.format());
            file!(op,"manifest.native.rec",manifest.as_bytes());
            file!(op,"metadata.release.rec",&release_raw);
            file!(op,"metadata.native.rec",&metadata_raw);
            let stage=dir!(op,"etapa");let backup=dir!(op,"respaldo");
            let sb=dir!(stage,"bin");let se=dir!(stage,"etc");
            let bb=dir!(backup,"bin");let be=dir!(backup,"etc");
            file!(sb,"app",b"new");file!(sb,"add",b"added");
            file!(se,"soso-release",release_identity.as_bytes());
            file!(bb,"app",b"old");file!(bb,"remove",b"remove");file!(be,"soso-release",old_release);
        });
        let evidence=preparation::Evidence{bound:&bound,esp_guid:"esp",exclusion:[88;32]};
        let (prepared,publication,approval)=if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            let prepared=inventory.verified_preparation_multiplexed(&mut location,&mut pool,&mut root,&key,
                &mut retention,&evidence).unwrap();
            let (publication,approval)=inventory.preview(&mut pool,Transition::Prepare(prepared)).unwrap();
            (prepared,publication,approval)
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            let prepared=inventory.verified_preparation(&mut location,&mut pool,&mut root,&key,
                &mut retention,&evidence).unwrap();
            let (publication,approval)=inventory.preview(&mut pool,Transition::Prepare(prepared)).unwrap();
            (prepared,publication,approval)
        })};
        nv.fail=2;
        if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            assert!(inventory.publish_preparation_multiplexed(&mut location,&mut pool,&mut root,&key,
                &mut retention,&evidence,publication,approval).is_err());
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            assert!(inventory.publish_preparation(&mut location,&mut pool,&mut root,&key,
                &mut retention,&evidence,publication,approval).is_err());
        })};
        nv.fail=0;let nv_writes=nv.writes;
        if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            let before=pool.pin().unwrap();
            let h=inventory.publish_preparation_multiplexed(&mut location,&mut pool,&mut root,&key,
                &mut retention,&evidence,publication,approval).unwrap();
            assert_eq!(h.pending().unwrap().prepared,Some(prepared));
            assert_eq!(pool.pin().unwrap(),before);
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            let before=pool.pin().unwrap();
            let h=inventory.publish_preparation(&mut location,&mut pool,&mut root,&key,
                &mut retention,&evidence,publication,approval).unwrap();
            assert_eq!(h.pending().unwrap().prepared,Some(prepared));
            assert_eq!(pool.pin().unwrap(),before);
        })};
        assert_eq!(nv.writes,nv_writes);
        let running=Contenido::de(new_kernel);
        let read_new=|offset:u64,out:&mut [u8]|{
            let at=offset as usize;out.copy_from_slice(&new_kernel[at..at+out.len()]);Ok(())
        };
        let read_old=|offset:u64,out:&mut [u8]|{
            let at=offset as usize;out.copy_from_slice(&old_kernel[at..at+out.len()]);Ok(())
        };
        // Model the restricted physical EFI writer, including a write
        // which succeeds on the medium but loses its response. Reopen
        // after any error; never clear a live session's fence.
        struct EfiIo<'a>{image:&'a mut Vec<u8>,lose:bool,writes:usize,fenced:bool}
        impl soso_update_core::txn::native_publish::DecisionIo for EfiIo<'_>{
            fn read_image(&mut self)->Result<Vec<u8>,()>{Ok(self.image.clone())}
            fn write_slot(&mut self,index:usize,bytes:&[u8;NATIVE_SLOT_SIZE])->Result<(),()>{
                if self.fenced{return Err(());}
                let at=index.checked_mul(NATIVE_SLOT_SIZE).ok_or(())?;
                self.image.get_mut(at..at+NATIVE_SLOT_SIZE).ok_or(())?.copy_from_slice(bytes);
                self.writes+=1;
                if self.lose{Err(())}else{Ok(())}
            }
            fn flush(&mut self)->Result<(),()>{if self.fenced{Err(())}else{Ok(())}}
            fn fence_uncertain(&mut self){self.fenced=true;}
        }
        let running_old=Contenido::de(old_kernel);
        struct StageDisk<'a>{pair:&'a mut Vec<u8>,stage:&'a mut [u8],
            lose:bool,data_writes:usize,pair_writes:usize,fenced:bool}
        impl kernel_pair::StageIo for StageDisk<'_>{
            fn read_pair(&mut self)->Result<Vec<u8>,()>{Ok(self.pair.clone())}
            fn read_stage(&mut self,offset:u64,out:&mut [u8])->Result<(),()>{
                let at=offset as usize;out.copy_from_slice(self.stage.get(at..at+out.len()).ok_or(())?);Ok(())
            }
            fn write_stage(&mut self,offset:u64,bytes:&[u8])->Result<(),()>{
                if self.fenced{return Err(());}
                let at=offset as usize;
                self.stage.get_mut(at..at+bytes.len()).ok_or(())?.copy_from_slice(bytes);
                self.data_writes+=1;Ok(())
            }
            fn write_pair_slot(&mut self,index:usize,bytes:&[u8;kernel_pair::SLOT_SIZE])->Result<(),()>{
                if self.fenced{return Err(());}
                let at=index*kernel_pair::SLOT_SIZE;
                self.pair[at..at+kernel_pair::SLOT_SIZE].copy_from_slice(bytes);
                self.pair_writes+=1;
                if self.lose{Err(())}else{Ok(())}
            }
            fn flush(&mut self)->Result<(),()>{if self.fenced{Err(())}else{Ok(())}}
            fn fence_uncertain(&mut self){self.fenced=true;}
        }
        let mut staged=[0xa5;4096];
        let root_writes=clients[1].writes;
        for lose in [true,false]{
            let mut io=StageDisk{pair:&mut pair_image,stage:&mut staged,lose,
                data_writes:0,pair_writes:0,fenced:false};
            if multiplexed{with_mux!(inventory,pool,root,location,retention,{
                let map=pool.pin().unwrap();
                let result=inventory.stage_prepared_kernel_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&evidence,&running_old,
                    4096,65536,4096,||Ok(boot.clone()),&mut io,read_old,read_new);
                if lose{assert!(result.is_err());}
                else{assert_eq!(result.unwrap(),pair);assert_eq!(pool.pin().unwrap(),map);}
            })}else{with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                let result=inventory.stage_prepared_kernel(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&evidence,&running_old,
                    4096,65536,4096,||Ok(boot.clone()),&mut io,read_old,read_new);
                if lose{assert!(result.is_err());}
                else{assert_eq!(result.unwrap(),pair);assert_eq!(pool.pin().unwrap(),map);}
            })};
            assert_eq!(io.data_writes,if lose{1}else{0});
            assert_eq!(io.pair_writes,if lose{1}else{0});
            assert_eq!(io.fenced,lose);
        }
        assert_eq!(clients[1].writes,root_writes);
        assert!(boot.iter().all(|&b|b==0));
        assert_eq!(kernel_pair::pick(&pair_image).unwrap(),pair);
        assert_eq!(&staged[..new_kernel.len()],new_kernel);
        let read_staged=|offset:u64,out:&mut [u8]|{
            let at=offset as usize;out.copy_from_slice(&staged[at..at+out.len()]);Ok(())
        };
        // Reject a substituted staged kernel without any EFI write.
        {
            let observed=boot.clone();
            let evidence=preparation::firmware::ArmEvidence{boot:&observed,pair:&pair_image,
                prepared:&evidence,running:&running_old};
            let mut io=EfiIo{image:&mut boot,lose:false,writes:0,fenced:false};
            let wrong=|_:u64,out:&mut [u8]|{out.fill(0);Ok(())};
            if multiplexed{with_mux!(inventory,pool,root,location,retention,{
                assert!(inventory.publish_prepared_arm_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&evidence,4096,4096,&mut io,read_old,wrong).is_err());
            })}else{with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(inventory.publish_prepared_arm(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&evidence,4096,4096,&mut io,read_old,wrong).is_err());
            })};
            assert_eq!(io.writes,0);assert!(io.fenced);drop(io);
            assert_eq!(boot,observed);
        }
        let root_writes=clients[1].writes;
        for lose in [true,false]{
            let observed=boot.clone();
            let evidence=preparation::firmware::ArmEvidence{boot:&observed,pair:&pair_image,
                prepared:&evidence,running:&running_old};
            let mut io=EfiIo{image:&mut boot,lose,writes:0,fenced:false};
            if multiplexed{with_mux!(inventory,pool,root,location,retention,{
                let map=pool.pin().unwrap();
                let result=inventory.publish_prepared_arm_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&evidence,4096,4096,&mut io,read_old,read_staged);
                if lose{assert!(result.is_err());}
                else{assert_eq!(result.unwrap(),bound);assert_eq!(pool.pin().unwrap(),map);}
            })}else{with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                let result=inventory.publish_prepared_arm(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&evidence,4096,4096,&mut io,read_old,read_staged);
                if lose{assert!(result.is_err());}
                else{assert_eq!(result.unwrap(),bound);assert_eq!(pool.pin().unwrap(),map);}
            })};
            assert_eq!(io.writes,if lose{1}else{0});assert_eq!(io.fenced,lose);
        }
        assert_eq!(clients[1].writes,root_writes);
        assert_eq!(BoundBootRecord::pick(&boot).unwrap(),bound);
        // Only now emulate the existing UEFI kernel installation.
        for phase in [Phase::BackupReady,Phase::Applying,Phase::Installed,Phase::Booted]{
            pair=pair.advance(phase).unwrap();
            let next=kernel_pair::Publication::prepare(&pair_image,pair.clone()).unwrap();
            pair_image[next.offset()..next.offset()+next.slot().len()].copy_from_slice(next.slot());
        }
        let apply=preparation::ApplyEvidence{boot:&boot,pair:&pair_image,running:&running,
            esp_guid:"esp",exclusion:[88;32]};
        // Prepared is not a completed trial. The publisher must fail
        // before any EFI write even with a valid Armado and kernel pair.
        {
            let observed=boot.clone();let mut trial_image=observed.clone();
            let evidence=preparation::ApplyEvidence{boot:&observed,pair:&pair_image,running:&running,
                esp_guid:"esp",exclusion:[88;32]};
            let mut io=EfiIo{image:&mut trial_image,lose:false,writes:0,fenced:false};
            if multiplexed{with_mux!(inventory,pool,root,location,retention,{
                assert!(inventory.publish_prepared_trial_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&evidence,4096,4096,&mut io,read_new,read_old).is_err());
            })}else{with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(inventory.publish_prepared_trial(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&evidence,4096,4096,&mut io,read_new,read_old).is_err());
            })};
            assert_eq!(io.writes,0);assert!(io.fenced);drop(io);
            assert_eq!(trial_image,observed);
        }
        let count=j.entradas.len();
        // Reopen after every successful root NV_Extend whose response
        // was lost, including the final root journal Probando.
        for _ in 0..if revert{3}else{2*count+3}{
            clients[1].fail=2;let writes=clients[1].writes;
            if multiplexed{with_mux!(inventory,pool,root,location,retention,{
                assert!(inventory.apply_prepared_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&apply,read_new,read_old).is_err());
            })}else{with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(inventory.apply_prepared(&mut location,&mut pool,&mut root,&key,&mut retention,
                    &mut journals,initials,&apply,read_new,read_old).is_err());
            })};
            assert_eq!(clients[1].writes,writes+1);
            clients[1].fail=0;
        }
        // Retire the retained copy of the closed transaction and release
        // its blocks. Every selector is reopened after each cut.
        macro_rules! multiplexed_retire{($id:expr,$index:expr,$outcome:expr)=>{{
            use relocation::inventory::{recovery::Action,retirement::{Retirement,Step}};
            let exclusion=[90;32];
            let (inventory_writes,root_writes,logical_writes)=(nv.writes,clients[1].writes,logical_nv.writes);
            let (retained,live)=with_mux!(inventory,pool,root,location,logical,{
                let retained=inventory.current(&mut pool).unwrap().entries()[$index].retained.unwrap().allocation;
                assert_eq!(pool.encrypted_allocation(retained.owner).unwrap(),retained);
                assert_eq!(inventory.retirement_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,$id,exclusion).unwrap(),Retirement::Unstarted);
                (retained,root.current().unwrap())
            });
            for (n,step) in [Step::Grant,Step::Intent,Step::Receipt].into_iter().enumerate(){
                // The archive outlives the copy: not before the receipt.
                with_mux!(inventory,pool,root,location,logical,{
                    let map=pool.pin().unwrap();
                    assert!(inventory.release_archive_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,$id,exclusion).is_err());
                    assert_eq!(pool.pin().unwrap(),map);
                });
                // No later step is admitted before its turn.
                for early in [Step::Intent,Step::Receipt].into_iter().skip(n){
                    with_mux!(inventory,pool,root,location,logical,{
                        assert!(inventory.preview_retirement_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,$id,exclusion,early).is_err());
                    });
                }
                if step==Step::Receipt{
                    // The pool map moves, but its response is lost. The
                    // retry sees the copy gone and writes nothing.
                    with_mux!(inventory,pool,root,location,logical,{
                        assert!(inventory.preview_retirement_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,$id,exclusion,step).is_err());
                    });
                    let map_writes=clients[0].writes;
                    clients[0].fail=2;
                    with_mux!(inventory,pool,root,location,logical,{
                        assert!(inventory.release_retired_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,$id,exclusion).is_err());
                    });
                    clients[0].fail=0;
                    assert_eq!(clients[0].writes,map_writes+1);
                    with_mux!(inventory,pool,root,location,logical,{
                        let blocks=inventory.release_retired_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,$id,exclusion).unwrap();
                        assert!(blocks>0 && blocks<=retained.blocks);
                        assert!(pool.encrypted_allocation(retained.owner).is_err());
                        assert_eq!(inventory.retirement_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,$id,exclusion).unwrap(),Retirement::Released{blocks});
                    });
                    assert_eq!(clients[0].writes,map_writes+1);
                }else{
                    // Nothing is released without a selected intent.
                    with_mux!(inventory,pool,root,location,logical,{
                        let map=pool.pin().unwrap();
                        assert!(inventory.release_retired_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,$id,exclusion).is_err());
                        assert_eq!(pool.pin().unwrap(),map);
                    });
                }
                let (plan,authorized)=with_mux!(inventory,pool,root,location,logical,{
                    let map=pool.pin().unwrap();
                    let plan=inventory.preview_retirement_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,$id,exclusion,step).unwrap();
                    assert_eq!(pool.pin().unwrap(),map);
                    plan
                });
                for lose in [true,false]{
                    logical_nv.fail=if lose{2}else{0};
                    with_mux!(inventory,pool,root,location,logical,{
                        assert_eq!(inventory.select_retirement_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,$id,exclusion,step,plan,authorized).is_ok(),!lose);
                    });
                    assert_eq!(logical_nv.writes,logical_writes+n+1);
                }
                // The grant fixes the exclusion policy.
                with_mux!(inventory,pool,root,location,logical,{
                    assert!(inventory.retirement_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,$id,[91;32]).is_err());
                });
            }
            with_mux!(inventory,pool,root,location,logical,{
                let map=pool.pin().unwrap();
                let blocks=inventory.release_retired_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,$id,exclusion).unwrap();
                assert_eq!(inventory.retirement_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,$id,exclusion).unwrap(),Retirement::Completed{blocks});
                assert_eq!(pool.pin().unwrap(),map);
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,Action::VerifyClosed($outcome));
                assert_eq!(status.root,live);
                pool.audit().unwrap();
            });
            assert_eq!(nv.writes,inventory_writes);assert_eq!(clients[1].writes,root_writes);
        }}}
        // Release the encrypted archive of a retired reversal. A confirmed
        // transaction has none, and then nothing is written.
        macro_rules! release_archive{($id:expr,$index:expr,$outcome:expr)=>{{
            use relocation::inventory::{recovery::Action,retirement::Retirement};
            let exclusion=[90;32];
            let (inventory_writes,root_writes,logical_writes)=(nv.writes,clients[1].writes,logical_nv.writes);
            let archive=with_mux!(inventory,pool,root,location,logical,{
                let archive=inventory.current(&mut pool).unwrap().entries()[$index].archive.map(|a|a.allocation);
                assert_eq!(archive.is_some(),$outcome==Outcome::Reverted);
                // A candidate staged for it and never selected.
                if let Some(a)=archive{pool.stage_registry(a.owner,b"abandoned").unwrap();}
                archive
            });
            // Only under the exclusion policy which the grant fixed.
            with_mux!(inventory,pool,root,location,logical,{
                let map=pool.pin().unwrap();
                assert!(inventory.release_archive_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,$id,[91;32]).is_err());
                assert_eq!(pool.pin().unwrap(),map);
            });
            let map_writes=clients[0].writes;
            if let Some(a)=archive{
                // Without a response to the map CAS nothing is released;
                // if only the response is lost, both allocations are gone.
                for (fail,left,writes) in [(1,2,0),(2,0,1)]{
                    clients[0].fail=fail;
                    with_mux!(inventory,pool,root,location,logical,{
                        assert!(inventory.release_archive_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,$id,exclusion).is_err());
                    });
                    clients[0].fail=0;
                    assert_eq!(clients[0].writes,map_writes+writes);
                    with_mux!(inventory,pool,root,location,logical,{
                        assert_eq!(pool.snapshot().unwrap().volumes.iter()
                            .filter(|v|v.registry.is_some_and(|tag|tag.owner==a.owner)).count(),left);
                    });
                }
            }
            let released=clients[0].writes;
            with_mux!(inventory,pool,root,location,logical,{
                assert_eq!(inventory.release_archive_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,$id,exclusion).unwrap(),0);
                assert!(matches!(inventory.retirement_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,$id,exclusion).unwrap(),Retirement::Completed{..}));
                assert_eq!(inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap().action,
                    Action::VerifyClosed($outcome));
                assert_eq!(inventory.current(&mut pool).unwrap().entries()[$index].archive.map(|a|a.allocation),archive);
                pool.audit().unwrap();
            });
            assert_eq!(clients[0].writes,released);
            assert_eq!(nv.writes,inventory_writes);assert_eq!(clients[1].writes,root_writes);
            assert_eq!(logical_nv.writes,logical_writes);
        }}}
        // A complete second update from the state which a closed one
        // leaves behind: same selectors, EFI files and kernel slots.
        macro_rules! release_1_2{($empty:expr)=>{{
            let kernel:&[u8]=b"next kernel";
            let kh=hex_sha256(kernel);let app=hex_sha256(b"newer");
            let manifest=alloc::format!("SOSOREL v1\nversion=1.2.0\nbuild=test\nfecha=now\nkernel {kh} 11\npack {app} 5\nf {app} 0 5 bin/app\n");
            let identity=alloc::format!("version=1.2.0\nbuild=test\nfecha=now\nkernel={kh}\n");
            let after=BTreeMap::from([
                ("bin/app".into(),image(b"newer",0o755,4)),
                ("bin/empty".into(),$empty),
                ("etc/soso-release".into(),image(identity.as_bytes(),0o644,2))]);
            ("1.2.0",manifest,identity,after,kernel)
        }}}
        macro_rules! next_update{($release:expr,$attempt:expr,$from:expr,$before:expr,$installed:expr,$pair:ident)=>{{
            use relocation::inventory::{trial as second_trial,Health};
            use soso_update_core::txn::kernel_pair::ShimAction;
            let old_kernel:&[u8]=$installed;
            let before:BTreeMap<alloc::string::String,FileImage>=$before.clone();
            let (version,manifest,identity,after,next_kernel):(&str,alloc::string::String,alloc::string::String,
                BTreeMap<alloc::string::String,FileImage>,&[u8])=$release;
            let release_raw=ReleaseMetadata::new(manifest.as_bytes(),after.iter()
                .filter(|(path,_)|path.as_str()!="bin/empty")
                .map(|(path,img)|(path.clone(),img.metadata)).collect()).unwrap()
                .format(manifest.as_bytes()).unwrap();
            let release=sha256(&release_raw);
            let plan=native_plan::build_attempt(manifest.as_bytes(),$attempt,version,$from,Contenido::de(next_kernel),
                Contenido::de(old_kernel),&before,&after).unwrap();
            let id=plan.journal.id;
            let mut j=plan.journal;j.estado=TxnState::Preparado;j.seq=1;
            for e in &mut j.entradas{e.progreso=Progreso::Respaldado;}
            let metadata_raw=plan.metadata.format(&j).unwrap();
            let mut entries=j.entradas.clone();
            for e in &mut entries{e.nuevo=None;}
            let point=Punto::nuevo(id,$from,"fixture","esp",Contenido::de(old_kernel),entries);
            let closed=BoundBootRecord::pick(&boot).unwrap();
            let mut armed=BootRecord::nuevo(Decision::Armado,id,version,$from,closed.decision().seq+1).con_punto(id);
            armed.elevar_suelo("1.0.0").unwrap();
            let bound=BoundBootRecord::new(armed,release,sha256(&metadata_raw)).unwrap();
            let read_next=|offset:u64,out:&mut [u8]|{
                let at=offset as usize;out.copy_from_slice(&next_kernel[at..at+out.len()]);Ok(())
            };
            let read_old=|offset:u64,out:&mut [u8]|{
                let at=offset as usize;out.copy_from_slice(&old_kernel[at..at+out.len()]);Ok(())
            };
            let logical_writes=logical_nv.writes;
            let (earlier,revision,logical_id)=with_mux!(inventory,pool,root,location,logical,{
                let history=inventory.current(&mut pool).unwrap();
                let earlier=history.entries().to_vec();
                // The inventory gives the attempt: an unused identity.
                assert_eq!(inventory.next_attempt(&mut pool,manifest.as_bytes()).unwrap(),($attempt,id));
                let live=root.current().unwrap();
                // A closed transaction cannot be begun again.
                for e in &earlier{
                    assert!(inventory.preview(&mut pool,Transition::Begin(e.transaction)).is_err());
                }
                let anchor=location.ota_anchor(&mut pool,&mut root,&key,id.0,live).unwrap();
                let logical_id=LogicalIdentity::new(anchor,release).unwrap();
                let transition=Transition::Begin(Transaction{anchor,release,
                    authorities:logical.authorities(logical_id).unwrap()});
                let (plan,approval)=inventory.preview(&mut pool,transition).unwrap();
                inventory.publish(&mut location,&mut pool,&mut root,&key,transition,plan,approval).unwrap();
                (earlier,history.revision(),logical_id)
            });
            with_mux!(inventory,pool,root,location,logical,{
                let (plan,approval)=logical.preview_enrollment(&mut pool,&mut inventory,logical_id).unwrap();
                logical.select_enrollment(&mut pool,&mut inventory,logical_id,plan,approval).unwrap();
                let record=logical.stage_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                    logical_id,logical_id.anchor,8*BLOCK_SIZE).unwrap();
                let (plan,approval)=logical.preview_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                    logical_id,record).unwrap();
                logical.select_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                    logical_id,record,plan,approval).unwrap();
                let (plan,approval)=inventory.preview(&mut pool,Transition::BindRetention(record)).unwrap();
                logical.bind_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                    logical_id,record,plan,approval).unwrap();
            });
            open!(inventory,pool,root,location,{
                let _=&mut inventory;
                let (mut device,mut authority)=location.attach_pooled(&mut pool,&mut root).unwrap();
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let file=layout::InodePermissions{uid:0,gid:0,mode:0o644};
                let mut base=1;
                for name in ["var","lib","soso-update"]{
                    base=fixture_directory(&mut storage,&mut authority,&key,base,name,slots);
                }
                let op=fixture_directory(&mut storage,&mut authority,&key,base,&id.dir(),slots);
                let point_raw=point.format();let journal_raw=j.format();
                for (name,bytes) in [("diario.1",&journal_raw[..]),("punto.rec",&point_raw[..]),
                    ("manifest.native.rec",manifest.as_bytes()),("metadata.release.rec",&release_raw[..]),
                    ("metadata.native.rec",&metadata_raw[..])]{
                    storage.create_catalog_file(&mut authority,&key,op,name,file,2,bytes,slots,0).unwrap();
                }
                let known:[&[u8];7]=[b"old",b"new",b"added",b"remove",b"newer",
                    release_identity.as_bytes(),identity.as_bytes()];
                let bytes_of=|want:&Contenido|known.iter().copied().chain([&old_release[..]])
                    .find(|b|Contenido::de(b)==*want).unwrap();
                for e in &j.entradas{
                    for (area,want) in [("etapa",e.nuevo.as_ref()),("respaldo",e.respaldo.as_ref())]{
                        let Some(want)=want else{continue;};
                        let (dir,name)=e.path.split_once('/').unwrap();
                        let area=fixture_directory(&mut storage,&mut authority,&key,op,area,slots);
                        let dir=fixture_directory(&mut storage,&mut authority,&key,area,dir,slots);
                        storage.create_catalog_file(&mut authority,&key,dir,name,file,2,bytes_of(want),slots,0).unwrap();
                    }
                }
            });
            let evidence=preparation::Evidence{bound:&bound,esp_guid:"esp",exclusion:[88;32]};
            let running_old=Contenido::de(old_kernel);let running=Contenido::de(next_kernel);
            let prepared=with_mux!(inventory,pool,root,location,logical,{
                let prepared=inventory.verified_preparation_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&evidence).unwrap();
                let (plan,approval)=inventory.preview(&mut pool,Transition::Prepare(prepared)).unwrap();
                inventory.publish_preparation_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&evidence,plan,approval).unwrap();
                prepared
            });
            // The pair file is full with the closed transaction. Lose the
            // response of each of its four erasures and of the new slot.
            let mut pair=kernel_pair::Record::new(id,version,$from,
                Contenido::de(next_kernel),Contenido::de(old_kernel)).unwrap();
            // The slot holds other bytes, also when the kernel is the same.
            staged.fill(0xa5);
            for attempt in 0..6{
                let lose=attempt<5;
                let mut io=StageDisk{pair:&mut $pair,stage:&mut staged,lose,
                    data_writes:0,pair_writes:0,fenced:false};
                with_mux!(inventory,pool,root,location,logical,{
                    let result=inventory.stage_prepared_kernel_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&evidence,&running_old,
                        4096,65536,4096,||Ok(boot.clone()),&mut io,read_old,read_next);
                    if lose{assert!(result.is_err());}else{assert_eq!(result.unwrap(),pair);}
                });
                assert_eq!((io.pair_writes,io.data_writes,io.fenced),
                    (usize::from(lose),usize::from(attempt==4),lose));
                // After each cut the shim still keeps the installed kernel.
                let seen=kernel_pair::pick(&$pair);
                if !kernel_pair::superseded(&closed,&seen){
                    assert!(matches!(kernel_pair::shim_action(closed.decision().decision,seen.unwrap().phase),
                        Ok(ShimAction::KeepNew|ShimAction::KeepOld)));
                }
            }
            assert_eq!(BoundBootRecord::pick(&boot).unwrap(),closed);
            let kernel=staged;
            let read_staged=|offset:u64,out:&mut [u8]|{
                let at=offset as usize;out.copy_from_slice(&kernel[at..at+out.len()]);Ok(())
            };
            {
                let observed=boot.clone();
                let arm=preparation::firmware::ArmEvidence{boot:&observed,pair:&$pair,
                    prepared:&evidence,running:&running_old};
                let mut io=EfiIo{image:&mut boot,lose:false,writes:0,fenced:false};
                with_mux!(inventory,pool,root,location,logical,{
                    assert_eq!(inventory.publish_prepared_arm_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&arm,4096,4096,&mut io,read_old,read_staged).unwrap(),bound);
                });
            }
            for phase in [Phase::BackupReady,Phase::Applying,Phase::Installed,Phase::Booted]{
                pair=pair.advance(phase).unwrap();
                let next=kernel_pair::Publication::prepare(&$pair,pair.clone()).unwrap();
                $pair[next.offset()..next.offset()+next.slot().len()].copy_from_slice(next.slot());
            }
            {
                let observed=boot.clone();
                let apply=preparation::ApplyEvidence{boot:&observed,pair:&$pair,running:&running,
                    esp_guid:"esp",exclusion:[88;32]};
                with_mux!(inventory,pool,root,location,logical,{
                    let (live,trial)=inventory.apply_prepared_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&apply,read_next,read_old).unwrap();
                    assert_eq!(trial.estado,TxnState::Probando);
                    assert_eq!(live.generation,prepared.root.generation+2*j.entradas.len() as u64+3);
                });
                let mut io=EfiIo{image:&mut boot,lose:false,writes:0,fenced:false};
                with_mux!(inventory,pool,root,location,logical,{
                    inventory.publish_prepared_trial_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&apply,4096,4096,&mut io,read_next,read_old).unwrap();
                });
            }
            {
                let application=preparation::ApplyEvidence{boot:&boot,pair:&$pair,running:&running,
                    esp_guid:"esp",exclusion:[88;32]};
                let observed=second_trial::Evidence{application:&application,session:[120+earlier.len() as u8;32],esp:[89;32]};
                let health=Health{report:[96;32],policy:[97;32]};
                with_mux!(inventory,pool,root,location,logical,{
                    let attempt=inventory.verified_trial_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&observed,read_next,read_old).unwrap();
                    let (plan,approval)=inventory.preview(&mut pool,Transition::ConsumeTrial(attempt)).unwrap();
                    let permit=inventory.consume_trial_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&observed,read_next,read_old,plan,approval).unwrap();
                    let (plan,approval)=inventory.preview(&mut pool,Transition::AccreditHealth(health)).unwrap();
                    inventory.accredit_health_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&observed,permit,health,read_next,read_old,plan,approval).unwrap();
                });
            }
            {
                let observed=boot.clone();
                let healthy=confirmation::Evidence{boot:&observed,pair:&$pair,esp:[89;32],
                    esp_guid:"esp",running:&running,exclusion:[88;32]};
                with_mux!(inventory,pool,root,location,logical,{
                    inventory.publish_healthy_journal_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&healthy,read_next,read_old).unwrap();
                });
                let mut io=EfiIo{image:&mut boot,lose:false,writes:0,fenced:false};
                with_mux!(inventory,pool,root,location,logical,{
                    inventory.publish_healthy_confirmed_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&healthy,4096,4096,&mut io,read_next,read_old).unwrap();
                });
            }
            pair=pair.advance(Phase::Confirmed).unwrap();
            let next=kernel_pair::Publication::prepare(&$pair,pair.clone()).unwrap();
            $pair[next.offset()..next.offset()+next.slot().len()].copy_from_slice(next.slot());
            let confirmed=confirmation::Evidence{boot:&boot,pair:&$pair,esp:[89;32],
                esp_guid:"esp",running:&running,exclusion:[88;32]};
            with_mux!(inventory,pool,root,location,logical,{
                let transition=inventory.verified_confirmation_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&confirmed,read_next,read_old).unwrap();
                let (plan,approval)=inventory.preview(&mut pool,transition).unwrap();
                let h=inventory.close_confirmed_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&confirmed,read_next,read_old,plan,approval).unwrap();
                assert_eq!(h.revision(),revision+6);assert_eq!(h.entries().len(),earlier.len()+1);
                // Earlier transactions' history is untouched.
                assert_eq!(&h.entries()[..earlier.len()],&earlier[..]);
                assert_eq!(h.entries()[earlier.len()].terminal.unwrap().outcome,Outcome::Confirmed);
            });
            with_mux!(inventory,pool,root,location,logical,{
                let (mut device,mut authority)=location.attach_pooled(&mut pool,&mut root).unwrap();
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                let mut view=ReadView::open(&mut storage,&mut authority,&key,identity,1,slots).unwrap();
                assert_eq!(view.ota_inventory().unwrap(),after);
                assert_eq!(view.ota_record("/etc/wifi.conf",64).unwrap().unwrap(),b"private");
            });
            assert_eq!(BoundBootRecord::pick(&boot).unwrap().decision().version_efectiva(),version);
            // Enrollment and retention: the selector already exists.
            assert_eq!(logical_nv.writes,logical_writes+2);
            id
        }}}
        // Reversal through the single auxiliary selector: archive, the
        // restricted EFI slots, root, kernel, terminal journal and close.
        macro_rules! multiplexed_request{($live:expr,$revision:expr)=>{{
            use preparation::archive::ReversalEvidence;
            use relocation::inventory::recovery::Action;
            let live=$live;
            let forward_boot=boot.clone();let forward_pair=pair_image.clone();
            let request=ReversalEvidence{boot:&forward_boot,pair:&forward_pair,esp:[89;32],
                esp_guid:"esp",exclusion_policy:[88;32]};
            let wrong=ReversalEvidence{exclusion_policy:[99;32],..request};
            let root_writes=clients[1].writes;let logical_writes=logical_nv.writes;
            with_mux!(inventory,pool,root,location,logical,{
                let map=pool.pin().unwrap();
                assert!(inventory.stage_reversal_request_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&wrong,&running,read_new,read_old).is_err());
                assert_eq!(pool.pin().unwrap(),map);
            });
            let (archive,plan,authorized)=with_mux!(inventory,pool,root,location,logical,{
                let archive=inventory.stage_reversal_request_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&request,&running,read_new,read_old).unwrap();
                assert_eq!(archive.predecessor,live);
                let (plan,authorized)=inventory.preview(&mut pool,Transition::ArchiveReversal(archive)).unwrap();
                (archive,plan,authorized)
            });
            // EFI cannot be asked to revert before the archive is selected.
            {
                let mut image=forward_boot.clone();
                let mut io=EfiIo{image:&mut image,lose:false,writes:0,fenced:false};
                with_mux!(inventory,pool,root,location,logical,{
                    assert!(inventory.publish_archived_request_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&request,&running,4096,4096,&mut io,read_new,read_old).is_err());
                });
                assert_eq!(io.writes,0);assert!(io.fenced);
            }
            nv.fail=2;
            with_mux!(inventory,pool,root,location,logical,{
                assert!(inventory.select_reversal_request_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&request,&running,read_new,read_old,archive,plan,authorized).is_err());
            });
            nv.fail=0;let writes=nv.writes;
            // The lost response is recovered with the archive selected.
            with_mux!(inventory,pool,root,location,logical,{
                let map=pool.pin().unwrap();
                let h=inventory.select_reversal_request_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&request,&running,read_new,read_old,archive,plan,authorized).unwrap();
                assert_eq!(h.pending().unwrap().archive,Some(archive));
                assert_eq!(h.revision(),$revision);
                assert_eq!(pool.pin().unwrap(),map);
            });
            with_mux!(inventory,pool,root,location,logical,{
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,Action::ResumeReversal);
                assert_eq!(status.root,live);
            });
            // The same valid forward firmware can no longer apply.
            let stale=preparation::ApplyEvidence{boot:&forward_boot,pair:&forward_pair,
                running:&running,esp_guid:"esp",exclusion:[88;32]};
            with_mux!(inventory,pool,root,location,logical,{
                assert!(inventory.apply_prepared_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&stale,read_new,read_old).is_err());
                assert_eq!(root.current().unwrap(),live);
            });
            for lose in [true,false]{
                let bytes=boot.clone();
                let evidence=ReversalEvidence{boot:&bytes,..request};
                let mut io=EfiIo{image:&mut boot,lose,writes:0,fenced:false};
                with_mux!(inventory,pool,root,location,logical,{
                    let result=inventory.publish_archived_request_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&evidence,&running,4096,4096,&mut io,read_new,read_old);
                    if lose{assert!(result.is_err());}
                    else{assert_eq!(result.unwrap().decision().decision,Decision::Revertir);}
                });
                assert_eq!(io.writes,if lose{1}else{0});assert_eq!(io.fenced,lose);
            }
            // Only the UEFI phase advance makes the archive a Binding.
            let mut reverting=forward_pair.clone();
            let next=kernel_pair::Publication::prepare(&reverting,
                kernel_pair::pick(&forward_pair).unwrap().advance(Phase::Reverting).unwrap()).unwrap();
            reverting[next.offset()..next.offset()+next.slot().len()].copy_from_slice(next.slot());
            for (pair,ready) in [(&forward_pair,false),(&reverting,true)]{
                let evidence=ReversalEvidence{boot:&boot,pair,..request};
                with_mux!(inventory,pool,root,location,logical,{
                    assert_eq!(inventory.recover_archived_binding(&mut pool,&key,&evidence,read_old).is_ok(),ready);
                });
            }
            assert_eq!(nv.writes,writes);assert_eq!(clients[1].writes,root_writes);
            assert_eq!(logical_nv.writes,logical_writes);
            use preparation::restore::Step;
            let reversal=ReversalEvidence{boot:&boot,pair:&reverting,..request};
            let approval=with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let retained=inventory.current(&mut pool).unwrap().pending().unwrap().retained.unwrap();
                binding.authorize(retained,p.config,live,transaction.authorities[1]).unwrap()
            });
            // Nothing may be staged before the intent is selected.
            with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let map=pool.pin().unwrap();
                assert!(inventory.stage_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval).is_err());
                assert_eq!(pool.pin().unwrap(),map);
            });
            let mut restored=None;
            for n in 0..3{
                if n==1{
                    // Staging is repeatable until a receipt is selected.
                    for _ in 0..2{
                        restored=Some(with_mux!(inventory,pool,root,location,logical,{
                            let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                            let r=inventory.stage_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                                &mut logical,&binding,approval).unwrap();
                            assert_eq!(root.current().unwrap(),live);
                            r
                        }));
                    }
                    assert_eq!(clients[1].writes,root_writes);
                    // No receipt, no root.
                    with_mux!(inventory,pool,root,location,logical,{
                        let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                        assert!(inventory.publish_restored_root_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,&binding,approval).is_err());
                        assert_eq!(root.current().unwrap(),live);
                    });
                }
                if n==2{
                    // The coordinator cannot run ahead of the live root.
                    with_mux!(inventory,pool,root,location,logical,{
                        let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                        assert!(inventory.preview_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,&binding,approval,Step::RootPublished,read_old).is_err());
                    });
                    for lose in [true,false]{
                        clients[1].fail=if lose{2}else{0};
                        with_mux!(inventory,pool,root,location,logical,{
                            let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                            let result=inventory.publish_restored_root_multiplexed(&mut location,&mut pool,
                                &mut root,&key,&mut logical,&binding,approval);
                            if lose{assert!(result.is_err());}else{assert_eq!(Some(result.unwrap()),restored);}
                        });
                        assert_eq!(clients[1].writes,root_writes+1);
                    }
                }
                let step=match n{0=>Step::Intent,1=>Step::Receipt(restored.unwrap()),_=>Step::RootPublished};
                let (plan,authorized)=with_mux!(inventory,pool,root,location,logical,{
                    let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                    inventory.preview_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&binding,approval,step,read_old).unwrap()
                });
                for lose in [true,false]{
                    logical_nv.fail=if lose{2}else{0};
                    with_mux!(inventory,pool,root,location,logical,{
                        let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                        assert_eq!(inventory.select_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,&binding,approval,step,read_old,plan,authorized).is_ok(),!lose);
                    });
                    assert_eq!(logical_nv.writes,logical_writes+n+1);
                }
            }
            with_mux!(inventory,pool,root,location,logical,{
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,Action::VerifyRestoredSuccessor);
                assert_eq!(status.root,restored.unwrap().successor);
                assert_eq!(status.root.generation,live.generation+1);
                // A selected restore is not an open reversal request.
                assert!(inventory.select_reversal_request_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&request,&running,read_new,read_old,archive,plan,authorized).is_err());
            });
            with_mux!(inventory,pool,root,location,logical,{
                let (mut device,mut authority)=location.attach_pooled(&mut pool,&mut root).unwrap();
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                let mut view=ReadView::open(&mut storage,&mut authority,&key,identity,1,slots).unwrap();
                assert_eq!(view.ota_inventory().unwrap(),before);
                assert_eq!(view.ota_record("/etc/wifi.conf",64).unwrap().unwrap(),b"private");
            });
            assert_eq!(nv.writes,writes);assert_eq!(clients[1].writes,root_writes+1);
            let restored=restored.unwrap().successor;
            let refuse_terminal_efi=();
            let _=refuse_terminal_efi;
            // UEFI has not restored the kernel yet: no measured stage.
            with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                assert!(inventory.preview_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,Step::KernelMeasured,read_old).is_err());
            });
            let mut old_pair=reverting.clone();
            let next=kernel_pair::Publication::prepare(&old_pair,
                kernel_pair::pick(&reverting).unwrap().advance(Phase::Restored).unwrap()).unwrap();
            old_pair[next.offset()..next.offset()+next.slot().len()].copy_from_slice(next.slot());
            let reversal=ReversalEvidence{boot:&boot,pair:&old_pair,..request};
            // A Restored phase with other installed bytes is not enough,
            // and the terminal journal cannot skip KernelMeasured.
            with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let wrong=|_offset:u64,out:&mut [u8]|{out.fill(0);Ok(())};
                assert!(inventory.preview_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,Step::KernelMeasured,wrong).is_err());
            });
            with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                assert!(inventory.verified_restored_journal_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,read_old).is_err());
            });
            let (plan,authorized)=with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                inventory.preview_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,Step::KernelMeasured,read_old).unwrap()
            });
            for lose in [true,false]{
                logical_nv.fail=if lose{2}else{0};
                with_mux!(inventory,pool,root,location,logical,{
                    let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                    assert_eq!(inventory.select_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&binding,approval,Step::KernelMeasured,read_old,plan,authorized).is_ok(),!lose);
                });
                assert_eq!(logical_nv.writes,logical_writes+4);
            }
            // PairVerified needs the selected terminal journal first.
            with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                assert!(inventory.preview_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,Step::PairVerified,read_old).is_err());
            });
            let (journal,plan,authorized)=with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let journal=inventory.verified_restored_journal_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,read_old).unwrap();
                assert_eq!(journal.root,restored);
                let (plan,authorized)=inventory.preview(&mut pool,Transition::RecordRestored(journal)).unwrap();
                (journal,plan,authorized)
            });
            for lose in [true,false]{
                nv.fail=if lose{2}else{0};
                with_mux!(inventory,pool,root,location,logical,{
                    let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                    let result=inventory.publish_restored_journal_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&binding,approval,read_old,plan,authorized);
                    if lose{assert!(result.is_err());}
                    else{assert_eq!(result.unwrap().pending().unwrap().restored_journal,Some(journal));}
                });
                assert_eq!(nv.writes,writes+1);
            }
            with_mux!(inventory,pool,root,location,logical,{
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,Action::CompleteReversal);
            });
            // The terminal decision is refused before PairVerified.
            {
                let mut image=boot.clone();
                let mut io=EfiIo{image:&mut image,lose:false,writes:0,fenced:false};
                with_mux!(inventory,pool,root,location,logical,{
                    assert!(inventory.publish_archived_reverted_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&reversal,approval,4096,4096,&mut io,read_old,read_old).is_err());
                });
                assert_eq!(io.writes,0);assert!(io.fenced);
            }
            let (plan,authorized)=with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                inventory.preview_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,Step::PairVerified,read_old).unwrap()
            });
            for lose in [true,false]{
                logical_nv.fail=if lose{2}else{0};
                with_mux!(inventory,pool,root,location,logical,{
                    let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                    assert_eq!(inventory.select_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&binding,approval,Step::PairVerified,read_old,plan,authorized).is_ok(),!lose);
                });
                assert_eq!(logical_nv.writes,logical_writes+5);
            }
            // The inventory cannot close while EFI still says Revertir.
            with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                assert!(inventory.verified_reversal_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,prepared.exclusion,read_old).is_err());
            });
            for lose in [true,false]{
                let bytes=boot.clone();
                let evidence=ReversalEvidence{boot:&bytes,pair:&old_pair,..request};
                let mut io=EfiIo{image:&mut boot,lose,writes:0,fenced:false};
                with_mux!(inventory,pool,root,location,logical,{
                    let result=inventory.publish_archived_reverted_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&evidence,approval,4096,4096,&mut io,read_old,read_old);
                    if lose{assert!(result.is_err());}
                    else{assert_eq!(result.unwrap().decision().decision,Decision::Revertido);}
                });
                assert_eq!(io.writes,if lose{1}else{0});assert_eq!(io.fenced,lose);
            }
            let reversal=ReversalEvidence{boot:&boot,pair:&old_pair,..request};
            let (transition,plan,authorized)=with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let transition=inventory.verified_reversal_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,prepared.exclusion,read_old).unwrap();
                let (plan,authorized)=inventory.preview(&mut pool,transition).unwrap();
                (transition,plan,authorized)
            });
            for lose in [true,false]{
                nv.fail=if lose{2}else{0};
                with_mux!(inventory,pool,root,location,logical,{
                    let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                    let result=inventory.close_reverted_multiplexed(&mut location,&mut pool,&mut root,&key,
                        &mut logical,&binding,approval,prepared.exclusion,read_old,plan,authorized);
                    if lose{assert!(result.is_err());}else{
                        let h=result.unwrap();
                        let terminal=h.entries()[0].terminal.unwrap();
                        assert_eq!(terminal.outcome,Outcome::Reverted);
                        assert_eq!(terminal.root,restored);
                        assert_eq!(Transition::Close{transaction:id.0,terminal},transition);
                        assert!(h.pending().is_none());assert_eq!(h.revision(),$revision+2);
                    }
                });
                assert_eq!(nv.writes,writes+2);
            }
            with_mux!(inventory,pool,root,location,logical,{
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,Action::VerifyClosed(Outcome::Reverted));
                assert_eq!(status.root,restored);
            });
            // A closed reversal accepts no further record.
            with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                assert!(inventory.preview_restore_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,Step::PairVerified,read_old).is_err());
            });
            assert_eq!(logical_nv.writes,logical_writes+5);assert_eq!(clients[1].writes,root_writes+1);
            multiplexed_retire!(id.0,0,Outcome::Reverted);
            // The retired copy no longer supports any reversal evidence.
            with_mux!(inventory,pool,root,location,logical,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                assert!(inventory.verified_reversal_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&binding,approval,prepared.exclusion,read_old).is_err());
            });
            release_archive!(id.0,0,Outcome::Reverted);
            with_mux!(inventory,pool,root,location,logical,{
                assert!(inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).is_err());
            });
            // The reverted release can be installed again, as another
            // attempt, and does not block the following one.
            let retry=next_update!(("1.1.0",manifest.clone(),release_identity.clone(),after.clone(),
                new_kernel.as_slice()),1,"1.0.0",&before,old_kernel.as_slice(),old_pair);
            assert!(retry!=id && retry==TxnId::for_attempt(manifest.as_bytes(),1));
            multiplexed_retire!(retry.0,1,Outcome::Confirmed);
            release_archive!(retry.0,1,Outcome::Confirmed);
            let next=next_update!(release_1_2!(after["bin/empty"].clone()),0,
                "1.1.0",&after,new_kernel.as_slice(),old_pair);
            multiplexed_retire!(next.0,2,Outcome::Confirmed);
            assert_eq!(retain_nv.writes,0);assert!(auxiliary.iter().all(|n|n.writes==0));
        }}}
        if revert && multiplexed{
            let live=with_mux!(inventory,pool,root,location,logical,{
                let (pin,partial)=inventory.verify_resumable_application_multiplexed(&mut location,&mut pool,
                    &mut root,&key,&mut logical,&apply,read_new,read_old).unwrap();
                assert_eq!(partial.estado,TxnState::Aplicando);
                assert!(partial.entradas.iter().all(|e|e.progreso==Progreso::Respaldado));
                pin
            });
            multiplexed_request!(live,5);
            return;
        }
        if revert{
            use relocation::retention::a2::{Recovery,coordinator::Stage};
            use preparation::archive::ReversalEvidence;
            // Cut exactly after the first changed image was selected,
            // before its journal progress. No further apply is allowed
            // once the detached archive is selected.
            let predecessor=with_txn!(inventory,pool,root,location,retention,journals,{
                let (pin,partial)=inventory.verify_resumable_application(&mut location,&mut pool,
                    &mut root,&key,&mut retention,&mut journals,initials,&apply,read_new,read_old).unwrap();
                assert_eq!(partial.estado,TxnState::Aplicando);
                assert!(partial.entradas.iter().all(|e|e.progreso==Progreso::Respaldado));
                assert_eq!(pin.generation,prepared.root.generation+3);
                pin
            });
            // Preserve the formerly valid forward firmware bytes to
            // prove that even replaying them cannot resume application.
            let forward_boot=boot.clone();let forward_pair=pair_image.clone();
            // The archive must be selected BEFORE EFI Revertir or any
            // kernel-pair phase advance. Preserve the actual old slots.
            let request=ReversalEvidence{boot:&forward_boot,pair:&forward_pair,esp:[89;32],
                esp_guid:"esp",exclusion_policy:[88;32]};
            let (archive,plan,approval)=with_txn!(inventory,pool,root,location,retention,journals,{
                let archive=inventory.stage_reversal_request(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&request,&running,read_new,read_old).unwrap();
                assert_eq!(archive.predecessor,predecessor);
                let (plan,approval)=inventory.preview(&mut pool,Transition::ArchiveReversal(archive)).unwrap();
                (archive,plan,approval)
            });
            nv.fail=2;
            with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(inventory.select_reversal_request(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&request,&running,read_new,read_old,
                    archive,plan,approval).is_err());
            });
            nv.fail=0;let writes=nv.writes;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                let h=inventory.select_reversal_request(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&request,&running,read_new,read_old,
                    archive,plan,approval).unwrap();
                assert_eq!(h.pending().unwrap().archive,Some(archive));
                assert_eq!(h.revision(),5);
                assert_eq!(pool.pin().unwrap(),map);
            });
            assert_eq!(nv.writes,writes);
            let stale=preparation::ApplyEvidence{boot:&forward_boot,pair:&forward_pair,
                running:&running,esp_guid:"esp",exclusion:[88;32]};
            let root_writes=clients[1].writes;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                assert!(inventory.apply_prepared(&mut location,&mut pool,&mut root,&key,&mut retention,
                    &mut journals,initials,&stale,read_new,read_old).is_err());
                assert_eq!(root.current().unwrap(),predecessor);
                assert_eq!(pool.pin().unwrap(),map);
            });
            assert_eq!(clients[1].writes,root_writes);
            assert_eq!(boot,forward_boot);
            assert_eq!(pair_image,forward_pair);
            // The selected prospective bytes alone cannot become a
            // durable rollback Binding while actual EFI is Armado.
            with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(inventory.recover_archived_binding(&mut pool,&key,&request,read_old).is_err());
            });
            // Simulate the invalidated commit sector of the ordered
            // EFI slot write. Its predecessor remains selected.
            let mut candidate=armed.clone();candidate.seq+=1;candidate.decision=Decision::Revertir;
            let at=candidate.ranura()*NATIVE_SLOT_SIZE;
            // Do not repair unrelated EFI bytes even if pick still
            // identifies the old record. The selected archive commits
            // every byte outside the one authorized successor slot.
            {
                let mut unrelated=boot.clone();
                let other=(at+NATIVE_SLOT_SIZE)%NATIVE_BOOTREC_SIZE;
                unrelated[other+NATIVE_SLOT_SIZE-1]^=1;
                let observed=unrelated.clone();
                let evidence=ReversalEvidence{boot:&observed,pair:&pair_image,esp:[89;32],
                    esp_guid:"esp",exclusion_policy:[88;32]};
                let mut io=EfiIo{image:&mut unrelated,lose:false,writes:0,fenced:false};
                with_txn!(inventory,pool,root,location,retention,journals,{
                    assert!(inventory.publish_archived_request(&mut location,&mut pool,&mut root,&key,
                        &mut retention,&mut journals,initials,&evidence,&running,4096,4096,&mut io,
                        read_new,read_old).is_err());
                });
                assert_eq!(io.writes,0);assert!(io.fenced);drop(io);
                assert_eq!(unrelated,observed);
            }
            boot[at..at+512].fill(b'\n');
            assert_eq!(BoundBootRecord::pick(&boot).unwrap().decision(),&armed);
            for lose in [true,false]{
                let observed=boot.clone();
                let evidence=ReversalEvidence{boot:&observed,pair:&pair_image,esp:[89;32],
                    esp_guid:"esp",exclusion_policy:[88;32]};
                let mut io=EfiIo{image:&mut boot,lose,writes:0,fenced:false};
                with_txn!(inventory,pool,root,location,retention,journals,{
                    let map=pool.pin().unwrap();
                    let result=inventory.publish_archived_request(&mut location,&mut pool,&mut root,&key,
                        &mut retention,&mut journals,initials,&evidence,&running,4096,4096,&mut io,
                        read_new,read_old);
                    if lose{assert!(result.is_err());}
                    else{assert_eq!(result.unwrap().decision(),&candidate);}
                    assert_eq!(root.current().unwrap(),predecessor);
                    assert_eq!(pool.pin().unwrap(),map);
                });
                assert_eq!(io.writes,if lose{1}else{0});assert_eq!(io.fenced,lose);
            }
            assert_eq!(clients[1].writes,root_writes);
            // Only the actual UEFI phase advance now permits Binding
            // recovery. A Booted pair is not Reverting evidence.
            let reversing=ReversalEvidence{boot:&boot,pair:&pair_image,esp:[89;32],
                esp_guid:"esp",exclusion_policy:[88;32]};
            with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(inventory.recover_archived_binding(&mut pool,&key,&reversing,read_old).is_err());
            });
            armed=BoundBootRecord::pick(&boot).unwrap().decision().clone();
            pair=pair.advance(Phase::Reverting).unwrap();
            let next=kernel_pair::Publication::prepare(&pair_image,pair.clone()).unwrap();
            pair_image[next.offset()..next.offset()+next.slot().len()].copy_from_slice(next.slot());
            let reversal=ReversalEvidence{boot:&boot,pair:&pair_image,esp:[89;32],
                esp_guid:"esp",exclusion_policy:[88;32]};
            let wrong_esp=ReversalEvidence{esp:[90;32],..reversal};
            with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(inventory.recover_archived_binding(&mut pool,&key,&wrong_esp,read_old).is_err());
            });
            let approval=with_txn!(inventory,pool,root,location,retention,journals,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let retained=inventory.current(&mut pool).unwrap().pending().unwrap().retained.unwrap();
                binding.authorize(retained,p.config,predecessor,transaction.authorities[1]).unwrap()
            });
            // Every operation below reopens pool, root and NV journals.
            // Retained kernel bytes/EFI decisions are fixture images.
            macro_rules! begin_reverse{
                ($inv:ident,$pool:ident,$root:ident,$loc:ident,$ret:ident,$js:ident)=>{{
                    let binding=$inv.recover_archived_binding(&mut $pool,&key,&reversal,read_old).unwrap();
                    let [receipt,coordinator,_,_]=&mut $js;
                    $inv.begin_prepared_reversal(&mut $loc,&mut $pool,&mut $root,&key,&mut $ret,
                        *receipt,initials[0],*coordinator,initials[1],&binding,"esp",[88;32],approval)
                }}
            }
            auxiliary[1].fail=2;
            with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(begin_reverse!(inventory,pool,root,location,retention,journals).is_err());
            });
            auxiliary[1].fail=0;let writes=auxiliary[1].writes;
            with_txn!(inventory,pool,root,location,retention,journals,{
                assert_eq!(begin_reverse!(inventory,pool,root,location,retention,journals).unwrap(),predecessor);
            });
            assert_eq!(auxiliary[1].writes,writes);
            macro_rules! restore{
                ($inv:ident,$pool:ident,$root:ident,$loc:ident,$ret:ident,$js:ident)=>{{
                    let binding=$inv.recover_archived_binding(&mut $pool,&key,&reversal,read_old).unwrap();
                    let [receipt,coordinator,_,_]=&mut $js;
                    $inv.restore_archived(&mut $loc,&mut $pool,&mut $root,&key,&mut $ret,
                        *receipt,initials[0],*coordinator,&binding,approval)
                }}
            }
            // Receipt selected, then root selected, then coordinator
            // selected: lose each response in turn, not the state.
            auxiliary[0].fail=2;
            with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(restore!(inventory,pool,root,location,retention,journals).is_err());
            });
            auxiliary[0].fail=0;let receipt_writes=auxiliary[0].writes;
            clients[1].fail=2;
            with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(restore!(inventory,pool,root,location,retention,journals).is_err());
            });
            clients[1].fail=0;let root_writes=clients[1].writes;
            auxiliary[1].fail=2;
            with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(restore!(inventory,pool,root,location,retention,journals).is_err());
            });
            auxiliary[1].fail=0;
            let restored=with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                let restored=restore!(inventory,pool,root,location,retention,journals).unwrap();
                assert_eq!(pool.pin().unwrap(),map);
                assert_eq!(root.current().unwrap(),restored.successor);
                restored.successor
            });
            assert_eq!(clients[1].writes,root_writes);
            assert_eq!(auxiliary[0].writes,receipt_writes);
            assert_eq!(restored.generation,predecessor.generation+1);
            // The root restore alone must not publish the terminal
            // EFI decision: RecordRestored is not yet selected.
            {
                let observed=boot.clone();let mut terminal_image=observed.clone();
                let evidence=ReversalEvidence{boot:&observed,pair:&pair_image,esp:[89;32],
                    esp_guid:"esp",exclusion_policy:[88;32]};
                let mut io=EfiIo{image:&mut terminal_image,lose:false,writes:0,fenced:false};
                with_txn!(inventory,pool,root,location,retention,journals,{
                    let [receipt,coordinator,_,_]=&mut journals;
                    assert!(inventory.publish_archived_reverted(&mut location,&mut pool,&mut root,&key,
                        &mut retention,*receipt,*coordinator,&evidence,approval,4096,4096,&mut io,
                        read_old,read_old).is_err());
                });
                assert_eq!(io.writes,0);assert!(io.fenced);drop(io);
                assert_eq!(terminal_image,observed);
            }
            // The original operation directory no longer exists.
            open!(inventory,pool,root,location,{
                let (mut device,mut authority)=location.attach_pooled(&mut pool,&mut root).unwrap();
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                let mut view=ReadView::open(&mut storage,&mut authority,&key,identity,1,slots).unwrap();
                assert!(view.stat("/var/lib/soso-update").is_err());
                assert_eq!(view.ota_inventory().unwrap(),before);
                assert_eq!(view.ota_record("/etc/wifi.conf",64).unwrap().unwrap(),b"private");
            });
            pair=pair.advance(Phase::Restored).unwrap();
            let next=kernel_pair::Publication::prepare(&pair_image,pair.clone()).unwrap();
            pair_image[next.offset()..next.offset()+next.slot().len()].copy_from_slice(next.slot());
            let reversal=ReversalEvidence{boot:&boot,pair:&pair_image,esp:[89;32],
                esp_guid:"esp",exclusion_policy:[88;32]};
            // Pair Restored on disk is insufficient if actual installed
            // bytes disagree. Nor can RecordRestored skip KernelMeasured.
            let wrong_kernel=|_offset:u64,out:&mut [u8]|{out.fill(0);Ok(())};
            let coordinator_writes=auxiliary[1].writes;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                assert!(inventory.verified_restored_journal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,&binding,approval,read_old).is_err());
            });
            with_txn!(inventory,pool,root,location,retention,journals,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                assert!(inventory.recover_archived_reversal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,&binding,approval,wrong_kernel).is_err());
            });
            assert_eq!(auxiliary[1].writes,coordinator_writes);
            auxiliary[1].fail=2;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                assert!(inventory.recover_archived_reversal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,&binding,approval,read_old).is_err());
            });
            auxiliary[1].fail=0;assert_eq!(auxiliary[1].writes,coordinator_writes+1);
            let (completed,plan,authorized)=with_txn!(inventory,pool,root,location,retention,journals,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                assert_eq!(inventory.recover_archived_reversal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,&binding,approval,read_old).unwrap(),
                    (Stage::KernelMeasured,Recovery::FinishJournal{root:restored}));
                let completed=inventory.verified_restored_journal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,&binding,approval,read_old).unwrap();
                let (plan,authorized)=inventory.preview(&mut pool,Transition::RecordRestored(completed)).unwrap();
                (completed,plan,authorized)
            });
            assert_eq!(auxiliary[1].writes,coordinator_writes+1);
            nv.fail=2;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                assert!(inventory.publish_restored_journal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,&binding,approval,read_old,plan,authorized).is_err());
            });
            nv.fail=0;let writes=nv.writes;
            // Retry the exact publication using a newly reconstructed
            // terminal binding, not a pre-cut in-memory journal.
            with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                let h=inventory.publish_restored_journal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,&binding,approval,read_old,plan,authorized).unwrap();
                assert_eq!(h.pending().unwrap().restored_journal,Some(completed));
                assert_eq!(pool.pin().unwrap(),map);
            });
            assert_eq!(nv.writes,writes);
            // The selected digest is sufficient to reconstruct Revertido;
            // no caller-supplied journal or rootfs staging is used.
            auxiliary[1].fail=2;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                assert!(inventory.recover_archived_reversal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,&binding,approval,read_old).is_err());
            });
            auxiliary[1].fail=0;let coordinator_writes=auxiliary[1].writes;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let h=inventory.current(&mut pool).unwrap();
                assert_eq!(h.pending().unwrap().restored_journal,Some(completed));
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                assert_eq!(inventory.recover_archived_reversal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,&binding,approval,read_old).unwrap(),
                    (Stage::PairVerified,Recovery::OldPairVerified{root:restored}));
            });
            assert_eq!(auxiliary[1].writes,coordinator_writes);
            // Exercise the real format-4 writer, not a manual terminal
            // mutation. Response loss leaves the selected terminal slot
            // intact; recovery must validate it without another write.
            for lose in [true,false]{
                let observed=boot.clone();
                let evidence=ReversalEvidence{boot:&observed,pair:&pair_image,esp:[89;32],
                    esp_guid:"esp",exclusion_policy:[88;32]};
                let mut io=EfiIo{image:&mut boot,lose,writes:0,fenced:false};
                with_txn!(inventory,pool,root,location,retention,journals,{
                    let [receipt,coordinator,_,_]=&mut journals;
                    let result=inventory.publish_archived_reverted(&mut location,&mut pool,&mut root,&key,
                        &mut retention,*receipt,*coordinator,&evidence,approval,4096,4096,&mut io,
                        read_old,read_old);
                    if lose{assert!(result.is_err());}
                    else{assert_eq!(result.unwrap().decision().decision,Decision::Revertido);}
                });
                assert_eq!(io.writes,if lose{1}else{0});assert_eq!(io.fenced,lose);
            }
            let reversal=ReversalEvidence{boot:&boot,pair:&pair_image,esp:[89;32],
                esp_guid:"esp",exclusion_policy:[88;32]};
            let (transition,plan,authorized)=with_txn!(inventory,pool,root,location,retention,journals,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                let transition=inventory.verified_reversal(&mut location,&mut pool,&mut root,&key,
                    &mut retention,*receipt,*coordinator,predecessor,&binding,approval,prepared.exclusion,read_old).unwrap();
                let (plan,authorized)=inventory.preview(&mut pool,transition).unwrap();
                (transition,plan,authorized)
            });
            nv.fail=2;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                assert!(inventory.close_reverted(&mut location,&mut pool,&mut root,&key,&mut retention,
                    *receipt,*coordinator,predecessor,&binding,approval,prepared.exclusion,read_old,
                    plan,authorized).is_err());
            });
            nv.fail=0;let writes=nv.writes;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                let binding=inventory.recover_archived_binding(&mut pool,&key,&reversal,read_old).unwrap();
                let [receipt,coordinator,_,_]=&mut journals;
                let h=inventory.close_reverted(&mut location,&mut pool,&mut root,&key,&mut retention,
                    *receipt,*coordinator,predecessor,&binding,approval,prepared.exclusion,read_old,
                    plan,authorized).unwrap();
                let terminal=h.entries()[0].terminal.unwrap();
                assert_eq!(terminal.outcome,Outcome::Reverted);
                assert_eq!(terminal.root,restored);
                assert_eq!(Transition::Close{transaction:id.0,terminal},transition);
                assert_eq!(h.revision(),7);assert!(h.pending().is_none());
                assert_eq!(pool.pin().unwrap(),map);
            });
            assert_eq!(nv.writes,writes);
            assert_eq!(auxiliary[2].writes,0);assert_eq!(auxiliary[3].writes,0);
            return;
        }
        let writes=clients[1].writes;
        let (live,trial)=if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            let before=pool.pin().unwrap();
            let result=inventory.apply_prepared_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&apply,read_new,read_old).unwrap();
            assert_eq!(pool.pin().unwrap(),before);
            result
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            let before=pool.pin().unwrap();
            let result=inventory.apply_prepared(&mut location,&mut pool,&mut root,&key,&mut retention,
                &mut journals,initials,&apply,read_new,read_old).unwrap();
            assert_eq!(pool.pin().unwrap(),before);
            result
        })};
        assert_eq!(clients[1].writes,writes);
        assert_eq!(trial.estado,TxnState::Probando);
        assert_eq!(live.generation,prepared.root.generation+2*count as u64+3);
        // Publish the actual trial decision with the restricted writer,
        // then reopen after a lost response. Root journal stays Probando.
        for lose in [true,false]{
            let observed=boot.clone();
            let evidence=preparation::ApplyEvidence{boot:&observed,pair:&pair_image,running:&running,
                esp_guid:"esp",exclusion:[88;32]};
            let mut io=EfiIo{image:&mut boot,lose,writes:0,fenced:false};
            if multiplexed{with_mux!(inventory,pool,root,location,retention,{
                let map=pool.pin().unwrap();
                let result=inventory.publish_prepared_trial_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&evidence,4096,4096,&mut io,read_new,read_old);
                if lose{assert!(result.is_err());}
                else{assert_eq!(result.unwrap().decision().decision,Decision::Probando);
                    assert_eq!(pool.pin().unwrap(),map);}
            })}else{with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                let result=inventory.publish_prepared_trial(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&evidence,4096,4096,&mut io,read_new,read_old);
                if lose{assert!(result.is_err());}
                else{assert_eq!(result.unwrap().decision().decision,Decision::Probando);
                    assert_eq!(pool.pin().unwrap(),map);}
            })};
            assert_eq!(io.writes,if lose{1}else{0});assert_eq!(io.fenced,lose);
        }
        if multiplexed{
            assert_eq!(BoundBootRecord::pick(&boot).unwrap().decision().decision,Decision::Probando);
            with_mux!(inventory,pool,root,location,logical,{
                let h=inventory.current(&mut pool).unwrap();
                assert_eq!(h.pending().unwrap().prepared,Some(prepared));
                assert!(h.pending().unwrap().trial.is_none());
                assert_eq!(root.current().unwrap(),live);
                let (mut device,mut authority)=location.attach_pooled(&mut pool,&mut root).unwrap();
                let mut storage=Storage::attach_current(&mut device,&mut authority).unwrap();
                let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                let mut view=ReadView::open(&mut storage,&mut authority,&key,identity,1,slots).unwrap();
                assert_eq!(view.ota_inventory().unwrap(),after);
                assert_eq!(view.ota_record("/etc/wifi.conf",64).unwrap().unwrap(),b"private");
            });
            assert_eq!(logical_nv.writes,3);
            assert_eq!(retain_nv.writes,0);
            assert!(auxiliary.iter().all(|n|n.writes==0));
        }
        // Preserve the formerly selected trial evidence for the
        // terminal replay regression (not a fresh observation).
        let trial_boot=boot.clone();let trial_pair=pair_image.clone();
        armed=BoundBootRecord::pick(&boot).unwrap().decision().clone();
        use relocation::inventory::{trial as trial_admission,Health,recovery::Action as RecoveryAction};
        // Trial consumption is independent of root publication.
        // Session/health accreditation are fixture-only trusted inputs;
        // the actual kernel dispatcher and health service remain absent.
        let application=preparation::ApplyEvidence{boot:&boot,pair:&pair_image,running:&running,
            esp_guid:"esp",exclusion:[88;32]};
        let observed=trial_admission::Evidence{application:&application,session:[91;32],esp:[89;32]};
        let (attempt,plan,authorized)=if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            let attempt=inventory.verified_trial_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&observed,read_new,read_old).unwrap();
            assert_eq!(attempt.root,live);
            let (plan,authorized)=inventory.preview(&mut pool,Transition::ConsumeTrial(attempt)).unwrap();
            (attempt,plan,authorized)
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            let attempt=inventory.verified_trial(&mut location,&mut pool,&mut root,&key,&mut retention,
                &mut journals,initials,&observed,read_new,read_old).unwrap();
            assert_eq!(attempt.root,live);
            let (plan,authorized)=inventory.preview(&mut pool,Transition::ConsumeTrial(attempt)).unwrap();
            (attempt,plan,authorized)
        })};
        if lose_trial{nv.fail=2;}
        let result=if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            inventory.consume_trial_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&observed,read_new,read_old,plan,authorized)
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            inventory.consume_trial(&mut location,&mut pool,&mut root,&key,&mut retention,
                &mut journals,initials,&observed,read_new,read_old,plan,authorized)
        })};
        nv.fail=0;let writes=nv.writes;
        // Identical and different session requests must both fail after
        // consumption, including a lost response after NV_Extend.
        for session in [[91;32],[92;32]]{
            let replay=trial_admission::Evidence{application:&application,session,esp:[89;32]};
            if multiplexed{with_mux!(inventory,pool,root,location,retention,{
                let h=inventory.current(&mut pool).unwrap();
                assert_eq!(h.pending().unwrap().trial,Some(attempt));
                assert!(inventory.consume_trial_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&replay,read_new,read_old,plan,authorized).is_err());
            })}else{with_txn!(inventory,pool,root,location,retention,journals,{
                let h=inventory.current(&mut pool).unwrap();
                assert_eq!(h.pending().unwrap().trial,Some(attempt));
                assert!(inventory.consume_trial(&mut location,&mut pool,&mut root,&key,&mut retention,
                    &mut journals,initials,&replay,read_new,read_old,plan,authorized).is_err());
            })};
        }
        assert_eq!(nv.writes,writes);
        let health=Health{report:[93;32],policy:[94;32]};
        let (health_plan,health_approval)=if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            inventory.preview(&mut pool,Transition::AccreditHealth(health)).unwrap()
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            inventory.preview(&mut pool,Transition::AccreditHealth(health)).unwrap()
        })};
        let evidence=confirmation::Evidence{boot:&boot,pair:&pair_image,esp:[89;32],
            esp_guid:"esp",running:&running,exclusion:[88;32]};
        if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            assert!(inventory.publish_healthy_journal_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&evidence,read_new,read_old).is_err());
            assert_eq!(root.current().unwrap(),live);
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            assert!(inventory.publish_healthy_journal(&mut location,&mut pool,&mut root,&key,&mut retention,
                &mut journals,initials,&evidence,read_new,read_old).is_err());
            assert_eq!(root.current().unwrap(),live);
        })};
        if lose_trial{
            assert!(result.is_err());
            use relocation::inventory::recovery::Action;
            if multiplexed{
                with_mux!(inventory,pool,root,location,logical,{
                    let map=pool.pin().unwrap();
                    let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                    assert_eq!(status.action,Action::RequestReversal);
                    assert_eq!(status.root,live);assert_eq!(status.revision,5);
                    assert_eq!(pool.pin().unwrap(),map);
                });
                assert_eq!(nv.writes,writes);
                assert_eq!(logical_nv.writes,3);assert_eq!(retain_nv.writes,0);
                assert!(auxiliary.iter().all(|n|n.writes==0));
                // A consumed trial is bound to the ESP it was tested on.
                {
                    let wrong=preparation::archive::ReversalEvidence{boot:&boot,pair:&pair_image,
                        esp:[99;32],esp_guid:"esp",exclusion_policy:[88;32]};
                    with_mux!(inventory,pool,root,location,logical,{
                        assert!(inventory.stage_reversal_request_multiplexed(&mut location,&mut pool,&mut root,&key,
                            &mut logical,&wrong,&running,read_new,read_old).is_err());
                    });
                }
                multiplexed_request!(live,6);
                return;
            }
            use preparation::archive::ReversalEvidence;
            with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,Action::RequestReversal);
                assert_eq!(status.root,live);assert_eq!(status.transaction,Some(id.0));
                assert_eq!(status.revision,5);assert_eq!(pool.pin().unwrap(),map);
            });
            assert_eq!(nv.writes,writes);
            // Recover from a consumed trial with no volatile permit:
            // select a reversal request from the exact Probando pair.
            let request=ReversalEvidence{boot:&boot,pair:&pair_image,esp:[89;32],
                esp_guid:"esp",exclusion_policy:[88;32]};
            let wrong=ReversalEvidence{esp:[99;32],..request};
            with_txn!(inventory,pool,root,location,retention,journals,{
                let map=pool.pin().unwrap();
                assert!(inventory.stage_reversal_request(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&wrong,&running,read_new,read_old).is_err());
                assert_eq!(pool.pin().unwrap(),map);
            });
            let (archive,plan,authorized)=with_txn!(inventory,pool,root,location,retention,journals,{
                let archive=inventory.stage_reversal_request(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&request,&running,read_new,read_old).unwrap();
                let (plan,authorized)=inventory.preview(&mut pool,Transition::ArchiveReversal(archive)).unwrap();
                (archive,plan,authorized)
            });
            with_txn!(inventory,pool,root,location,retention,journals,{
                let history=inventory.select_reversal_request(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&request,&running,read_new,read_old,
                    archive,plan,authorized).unwrap();
                assert_eq!(history.revision(),6);
            });
            with_txn!(inventory,pool,root,location,retention,journals,{
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,Action::ResumeReversal);
                assert_eq!(status.root,live);
            });
            // The archive-first route is now selected, but no EFI
            // write has happened. Use the existing restricted writer.
            for lose in [true,false]{
                let bytes=boot.clone();
                let evidence=ReversalEvidence{boot:&bytes,pair:&pair_image,esp:[89;32],
                    esp_guid:"esp",exclusion_policy:[88;32]};
                let mut io=EfiIo{image:&mut boot,lose,writes:0,fenced:false};
                with_txn!(inventory,pool,root,location,retention,journals,{
                    let result=inventory.publish_archived_request(&mut location,&mut pool,&mut root,&key,
                        &mut retention,&mut journals,initials,&evidence,&running,4096,4096,&mut io,
                        read_new,read_old);
                    if lose{assert!(result.is_err());}
                    else{assert_eq!(result.unwrap().decision().decision,Decision::Revertir);}
                });
                assert_eq!(io.writes,if lose{1}else{0});assert_eq!(io.fenced,lose);
            }
            return;
        }
        let permit=result.unwrap();
        assert_eq!(permit.session(),[91;32]);
        // Simulate health approval and lose the response of the
        // authenticated selection. Permit was consumed, not reconstructed.
        nv.fail=2;
        if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            assert!(inventory.accredit_health_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&observed,permit,health,read_new,read_old,
                health_plan,health_approval).is_err());
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            assert!(inventory.accredit_health(&mut location,&mut pool,&mut root,&key,&mut retention,
                &mut journals,initials,&observed,permit,health,read_new,read_old,
                health_plan,health_approval).is_err());
        })};
        nv.fail=0;
        if multiplexed{
            let writes=nv.writes;
            with_mux!(inventory,pool,root,location,logical,{
                let map=pool.pin().unwrap();
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,RecoveryAction::CompleteHealthyJournal);
                assert_eq!(status.root,live);assert_eq!(status.revision,6);
                assert_eq!(pool.pin().unwrap(),map);
            });
            assert_eq!(nv.writes,writes);assert_eq!(logical_nv.writes,3);
        }
        // An already healthy trial is still not an EFI confirmation.
        {
            let bytes=boot.clone();let mut premature=bytes.clone();
            let evidence=confirmation::Evidence{boot:&bytes,pair:&pair_image,esp:[89;32],
                esp_guid:"esp",running:&running,exclusion:[88;32]};
            let mut io=EfiIo{image:&mut premature,lose:false,writes:0,fenced:false};
            if multiplexed{with_mux!(inventory,pool,root,location,retention,{
                assert!(inventory.publish_healthy_confirmed_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&evidence,4096,4096,&mut io,read_new,read_old).is_err());
            })}else{with_txn!(inventory,pool,root,location,retention,journals,{
                assert!(inventory.publish_healthy_confirmed(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&evidence,4096,4096,&mut io,read_new,read_old).is_err());
            })};
            assert_eq!(io.writes,0);assert!(io.fenced);drop(io);
            assert_eq!(premature,bytes);
        }
        clients[1].fail=2;
        if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            assert!(inventory.publish_healthy_journal_multiplexed(&mut location,&mut pool,&mut root,&key,
                &mut retention,&evidence,read_new,read_old).is_err());
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            assert!(inventory.publish_healthy_journal(&mut location,&mut pool,&mut root,&key,
                &mut retention,&mut journals,initials,&evidence,read_new,read_old).is_err());
        })};
        clients[1].fail=0;let root_writes=clients[1].writes;
        if multiplexed{
            with_mux!(inventory,pool,root,location,logical,{
                let map=pool.pin().unwrap();
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,RecoveryAction::VerifyHealthySuccessor);
                assert_eq!(status.root.generation,live.generation+1);
                assert_eq!(status.revision,6);
                assert_eq!(pool.pin().unwrap(),map);
            });
            assert_eq!(clients[1].writes,root_writes);
        }
        if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            let map=pool.pin().unwrap();
            let confirmed=inventory.publish_healthy_journal_multiplexed(&mut location,&mut pool,&mut root,&key,
                &mut retention,&evidence,read_new,read_old).unwrap();
            assert_eq!(confirmed.generation,live.generation+1);
            assert_eq!(pool.pin().unwrap(),map);
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            let map=pool.pin().unwrap();
            let confirmed=inventory.publish_healthy_journal(&mut location,&mut pool,&mut root,&key,
                &mut retention,&mut journals,initials,&evidence,read_new,read_old).unwrap();
            assert_eq!(confirmed.generation,live.generation+1);
            assert_eq!(pool.pin().unwrap(),map);
        })};
        assert_eq!(clients[1].writes,root_writes);
        for lose in [true,false]{
            let bytes=boot.clone();
            let evidence=confirmation::Evidence{boot:&bytes,pair:&pair_image,esp:[89;32],
                esp_guid:"esp",running:&running,exclusion:[88;32]};
            let mut io=EfiIo{image:&mut boot,lose,writes:0,fenced:false};
            if multiplexed{with_mux!(inventory,pool,root,location,retention,{
                let result=inventory.publish_healthy_confirmed_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&evidence,4096,4096,&mut io,read_new,read_old);
                if lose{assert!(result.is_err());}
                else{assert_eq!(result.unwrap().decision().decision,Decision::Confirmado);}
            })}else{with_txn!(inventory,pool,root,location,retention,journals,{
                let result=inventory.publish_healthy_confirmed(&mut location,&mut pool,&mut root,&key,
                    &mut retention,&mut journals,initials,&evidence,4096,4096,&mut io,read_new,read_old);
                if lose{assert!(result.is_err());}
                else{assert_eq!(result.unwrap().decision().decision,Decision::Confirmado);}
            })};
            assert_eq!(io.writes,if lose{1}else{0});assert_eq!(io.fenced,lose);
        }
        // Physical pair confirmation is still owned by UEFI.
        let evidence=confirmation::Evidence{boot:&boot,pair:&pair_image,esp:[89;32],
            esp_guid:"esp",running:&running,exclusion:[88;32]};
        if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            assert!(inventory.verified_confirmation_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&evidence,read_new,read_old).is_err());
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            assert!(inventory.verified_confirmation(&mut location,&mut pool,&mut root,&key,&mut retention,
                &mut journals,initials,&evidence,read_new,read_old).is_err());
        })};
        pair=pair.advance(Phase::Confirmed).unwrap();
        let next=kernel_pair::Publication::prepare(&pair_image,pair.clone()).unwrap();
        pair_image[next.offset()..next.offset()+next.slot().len()].copy_from_slice(next.slot());
        let confirmed=confirmation::Evidence{boot:&boot,pair:&pair_image,esp:[89;32],
            esp_guid:"esp",running:&running,exclusion:[88;32]};
        let (transition,publication,approval)=if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            let transition=inventory.verified_confirmation_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&confirmed,read_new,read_old).unwrap();
            let (publication,approval)=inventory.preview(&mut pool,transition).unwrap();
            (transition,publication,approval)
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            let transition=inventory.verified_confirmation(&mut location,&mut pool,&mut root,&key,&mut retention,
                &mut journals,initials,&confirmed,read_new,read_old).unwrap();
            let (publication,approval)=inventory.preview(&mut pool,transition).unwrap();
            (transition,publication,approval)
        })};
        nv.fail=2;
        if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            assert!(inventory.close_confirmed_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&confirmed,read_new,read_old,publication,approval).is_err());
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            assert!(inventory.close_confirmed(&mut location,&mut pool,&mut root,&key,&mut retention,
                &mut journals,initials,&confirmed,read_new,read_old,publication,approval).is_err());
        })};
        nv.fail=0;let writes=nv.writes;
        if multiplexed{with_mux!(inventory,pool,root,location,retention,{
            let map=pool.pin().unwrap();
            let h=inventory.close_confirmed_multiplexed(&mut location,&mut pool,&mut root,&key,&mut retention,&confirmed,read_new,read_old,publication,approval).unwrap();
            let terminal=h.entries()[0].terminal.unwrap();
            assert_eq!(terminal.outcome,Outcome::Confirmed);
            assert_eq!(Transition::Close{transaction:id.0,terminal},transition);
            assert_eq!(h.revision(),7);assert!(h.pending().is_none());
            assert_eq!(pool.pin().unwrap(),map);
        })}else{with_txn!(inventory,pool,root,location,retention,journals,{
            let map=pool.pin().unwrap();
            let h=inventory.close_confirmed(&mut location,&mut pool,&mut root,&key,&mut retention,
                &mut journals,initials,&confirmed,read_new,read_old,publication,approval).unwrap();
            let terminal=h.entries()[0].terminal.unwrap();
            assert_eq!(terminal.outcome,Outcome::Confirmed);
            assert_eq!(Transition::Close{transaction:id.0,terminal},transition);
            assert_eq!(h.revision(),7);assert!(h.pending().is_none());
            assert_eq!(pool.pin().unwrap(),map);
        })};
        assert_eq!(nv.writes,writes);
        assert!(auxiliary.iter().all(|n|n.writes==0));
        if multiplexed{
            assert_eq!(logical_nv.writes,3);
            assert_eq!(retain_nv.writes,0);
            with_mux!(inventory,pool,root,location,logical,{
                let map=pool.pin().unwrap();
                let status=inventory.recovery_status(&mut location,&mut pool,&mut root,&key).unwrap();
                assert_eq!(status.action,RecoveryAction::VerifyClosed(Outcome::Confirmed));
                assert_eq!(status.revision,7);
                assert_eq!(status.root.generation,live.generation+1);
                assert_eq!(pool.pin().unwrap(),map);
                // Even replay of the previously valid trial evidence
                // cannot reopen a closed transaction.
                assert!(inventory.apply_prepared_multiplexed(&mut location,&mut pool,&mut root,&key,
                    &mut logical,&preparation::ApplyEvidence{boot:&trial_boot,pair:&trial_pair,running:&running,
                        esp_guid:"esp",exclusion:[88;32]},read_new,read_old).is_err());
                assert_eq!(root.current().unwrap(),status.root);
                assert_eq!(pool.pin().unwrap(),map);
            });
            assert_eq!(nv.writes,writes);assert_eq!(logical_nv.writes,3);
            // Terminal readback must still authenticate the same ESP.
            let wrong=confirmation::Evidence{esp:[99;32],..confirmed};
            with_mux!(inventory,pool,root,location,logical,{
                let map=pool.pin().unwrap();
                assert!(inventory.verified_confirmation_multiplexed(&mut location,&mut pool,
                    &mut root,&key,&mut logical,&wrong,read_new,read_old).is_err());
                assert_eq!(pool.pin().unwrap(),map);
            });
            assert_eq!(nv.writes,writes);assert_eq!(logical_nv.writes,3);
            // Update again before retiring the first copy, then retire
            // both: the live root is already later than the first closure.
            let second=next_update!(release_1_2!(after["bin/empty"].clone()),0,
                "1.1.0",&after,new_kernel.as_slice(),pair_image);
            multiplexed_retire!(id.0,0,Outcome::Confirmed);
            multiplexed_retire!(second.0,1,Outcome::Confirmed);
            assert_eq!(retain_nv.writes,0);assert!(auxiliary.iter().all(|n|n.writes==0));
        }
    }

    #[test]
    fn primary_auxiliary_selector_recovers_logical_journal_cas(){
        use relocation::inventory::{Inventory,Transaction,Transition,auxiliary::{Auxiliary,Identity,Change}};
        use crate::nv_checkpoint::Checkpoint;
        use block_dev::MemBlockDevice;
        let mut p=profile();p.config.source=[0;32];
        p.geometry=DynamicGeometry::new(2064,(16,2048),(0,2)).unwrap();
        let profile_pin=p.commitment().unwrap();
        let (_,map_genesis)=p.preview_empty_map().unwrap();
        let request=p.config.request;
        let key=DataKey::generate(request.device,request.binding,request.key_epoch).unwrap();
        let permissions=layout::InodePermissions{uid:0,gid:0,mode:0o755};
        let slots=validate_floor(request,p.config.floor).unwrap().slots();
        let mut clients=core::array::from_fn(|i|GenesisNv{domain:DOMAINS[i],
            binding:p.authorities[i].definition.binding().unwrap(),
            value:p.authorities[i].initial,fail:0,writes:0});
        let mut disk=MemBlockDevice::new(p.geometry.device_blocks());
        p.initialize_empty_map(&mut disk,p.device,profile_pin,map_genesis,&mut clients).unwrap();
        let prepared=p.prepare_direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,permissions).unwrap();
        let mut plan=prepared.plan;
        let reserved=prepared.reservation;
        p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,&mut plan,
            permissions,DirectCatalogStep::Reserve{authorized:reserved}).unwrap();
        let DirectCatalogResult::Placement(placement)=p.direct_catalog(&mut disk,p.device,profile_pin,
            &mut clients,&key,&mut plan,permissions,DirectCatalogStep::RecoverReservation{authorized:reserved})
            .unwrap() else{panic!("placement expected");};
        let DirectCatalogResult::Selected(initial_root)=p.direct_catalog(&mut disk,p.device,profile_pin,
            &mut clients,&key,&mut plan,permissions,DirectCatalogStep::ResumePlacement{
                placement,authorized:placement.commitment(&p).unwrap()}).unwrap()
            else{panic!("root expected");};
        let migration=p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
            DirectMigrationStep::Preview{root:initial_root}).unwrap();
        let authorized=migration.commitment(&p).unwrap();
        p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
            DirectMigrationStep::Resume{plan:migration,authorized}).unwrap();
        p.direct_initial_retention(&mut disk,p.device,profile_pin,&mut clients,&key,
            migration,authorized,migration.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap();

        // Separate disposable inventory authority/slots. No changes to
        // the seven baseline profile authorities or to firmware.
        let mut nv=GenesisNv{domain:Domain::OtaInventory,binding:[80;32],value:[81;32],fail:0,writes:0};
        let mut nv_disk=MemBlockDevice::new(2);
        macro_rules! open{
            ($inventory:ident,$pool:ident,$root:ident,$location:ident,$body:block)=>{{
                let mut lease=DeviceLease::new(&mut disk,p.geometry.device_blocks()).unwrap();
                let (region,mut map_region,regions)=lease.split_primary(p.geometry,&[
                    (2,2),(4,2),(6,2),(8,2),(10,2),(12,2)]).unwrap();
                let [mut rr,mut lr,_,_,_,_]=regions.try_into().ok().unwrap();
                let [map_nv,root_nv,location_nv,_,_,_,_]=&mut clients;
                let mut ms=BlockSlots::new(&mut map_region).unwrap();
                let mut rs=BlockSlots::new(&mut rr).unwrap();
                let mut ls=BlockSlots::new(&mut lr).unwrap();
                let map=crate::nv_dynamic::Authority::new(nv_checkpoint::Journal::new(map_nv,&mut ms,
                    DOMAINS[0],p.authorities[0].definition.binding().unwrap()).unwrap(),p.device,
                    p.config.pool,p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                let mut $pool=Primary::open_leased(region,map,p.device,p.config.pool,p.geometry.device_blocks(),
                    p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                let mut $root=crate::nv_root::Authority::new(nv_checkpoint::Journal::new(root_nv,&mut rs,
                    DOMAINS[1],p.authorities[1].definition.binding().unwrap()).unwrap(),
                    crate::nv_root::Config{request,initial:p.authorities[1].initial}).unwrap();
                let mut $location=Relocation::new(nv_checkpoint::Journal::new(location_nv,&mut ls,
                    DOMAINS[2],p.authorities[2].definition.binding().unwrap()).unwrap(),p.config).unwrap();
                let mut is=BlockSlots::new(&mut nv_disk).unwrap();
                let mut $inventory=Inventory::new(nv_checkpoint::Journal::new(&mut nv,&mut is,
                    Domain::OtaInventory,[80;32]).unwrap(),&p).unwrap();
                $body
            }}
        }
        open!(inventory,pool,root,location,{
            let approval=inventory.genesis_commitment().unwrap();
            inventory.initialize(&mut pool,[81;32],approval).unwrap();
            assert!(inventory.current(&mut pool).unwrap().entries().is_empty());
        });
        let mut auxiliary_nv=GenesisNv{domain:Domain::OtaAuxiliary,binding:[84;32],
            value:[85;32],fail:0,writes:0};
        let mut auxiliary_disk=MemBlockDevice::new(2);
        macro_rules! auxiliary{
            ($aux:ident,$inventory:ident,$pool:ident,$root:ident,$location:ident,$body:block)=>{
                open!($inventory,$pool,$root,$location,{
                    let mut slots=BlockSlots::new(&mut auxiliary_disk).unwrap();
                    let mut $aux=Auxiliary::new(nv_checkpoint::Journal::new(&mut auxiliary_nv,&mut slots,
                        Domain::OtaAuxiliary,[84;32]).unwrap(),&p,[80;32]).unwrap();
                    $body
                })
            }
        }
        let genesis=auxiliary!(aux,inventory,pool,root,location,{
            let map=pool.pin().unwrap();
            let candidate=aux.preview_genesis(&mut pool,[85;32]).unwrap();
            assert_eq!(pool.pin().unwrap(),map);candidate
        });
        auxiliary_nv.fail=2;
        auxiliary!(aux,inventory,pool,root,location,{
            assert!(aux.initialize(&mut pool,[85;32],genesis).is_err());
        });
        auxiliary_nv.fail=0;
        auxiliary!(aux,inventory,pool,root,location,{
            let map=pool.pin().unwrap();
            aux.initialize(&mut pool,[85;32],genesis).unwrap();
            assert_eq!(pool.pin().unwrap(),map);
        });
        assert_eq!(auxiliary_nv.writes,1);
        let (id,transaction)=auxiliary!(aux,inventory,pool,root,location,{
            let live=root.current().unwrap();
            let anchor=location.ota_anchor(&mut pool,&mut root,&key,[100;32],live).unwrap();
            let id=Identity::new(anchor,[120;32]).unwrap();
            let transaction=Transaction{anchor,release:[120;32],authorities:aux.authorities(id).unwrap()};
            let map=pool.pin().unwrap();
            assert!(aux.preview(&mut pool,&mut inventory,&Change::Enroll(id)).is_err());
            assert_eq!(pool.pin().unwrap(),map);
            (id,transaction)
        });
        let begin=Transition::Begin(transaction);
        auxiliary!(aux,inventory,pool,root,location,{
            let (plan,approved)=inventory.preview(&mut pool,begin).unwrap();
            inventory.publish(&mut location,&mut pool,&mut root,&key,begin,plan,approved).unwrap();
        });
        let enroll=Change::Enroll(id);
        let (plan,approved)=auxiliary!(aux,inventory,pool,root,location,{
            aux.preview(&mut pool,&mut inventory,&enroll).unwrap()
        });
        auxiliary_nv.fail=1;
        auxiliary!(aux,inventory,pool,root,location,{
            assert!(aux.publish(&mut pool,&mut inventory,&enroll,plan,approved).is_err());
        });
        auxiliary_nv.fail=0;
        auxiliary!(aux,inventory,pool,root,location,{
            aux.publish(&mut pool,&mut inventory,&enroll,plan,approved).unwrap();
            let map=pool.pin().unwrap();
            aux.publish(&mut pool,&mut inventory,&enroll,plan,approved).unwrap();
            assert_eq!(pool.pin().unwrap(),map);
        });
        assert_eq!(auxiliary_nv.writes,2);
        let prior=auxiliary!(aux,inventory,pool,root,location,{
            aux.observe(&mut pool,id,Domain::OtaCoordinator).unwrap()
        });
        assert_eq!(prior.pin.binding,transaction.authorities[2]);
        assert_eq!(prior.pin.revision,0);
        let advance=Change::Advance{identity:id,domain:Domain::OtaCoordinator,expected:prior.pin,
            next:Checkpoint{revision:1,payload:alloc::vec![0xaa;17]}};
        let (plan,approved)=auxiliary!(aux,inventory,pool,root,location,{
            aux.preview(&mut pool,&mut inventory,&advance).unwrap()
        });
        auxiliary_nv.fail=2;
        auxiliary!(aux,inventory,pool,root,location,{
            assert!(aux.publish(&mut pool,&mut inventory,&advance,plan,approved).is_err());
        });
        auxiliary_nv.fail=0;
        let selected=auxiliary!(aux,inventory,pool,root,location,{
            let map=pool.pin().unwrap();
            aux.publish(&mut pool,&mut inventory,&advance,plan,approved).unwrap();
            let selected=aux.observe(&mut pool,id,Domain::OtaCoordinator).unwrap();
            assert_eq!(selected.pin.revision,1);
            assert_eq!(selected.checkpoint.as_ref().unwrap().payload,alloc::vec![0xaa;17]);
            assert_eq!(aux.observe(&mut pool,id,Domain::OtaRestore).unwrap().pin.revision,0);
            assert_eq!(pool.pin().unwrap(),map);
            assert_eq!(root.current().unwrap(),initial_root);
            selected
        });
        assert_eq!(auxiliary_nv.writes,3);
        let successor=Change::Advance{identity:id,domain:Domain::OtaCoordinator,expected:selected.pin,
            next:Checkpoint{revision:2,payload:alloc::vec![0xbb;17]}};
        auxiliary!(aux,inventory,pool,root,location,{
            let (p,a)=aux.preview(&mut pool,&mut inventory,&successor).unwrap();
            aux.publish(&mut pool,&mut inventory,&successor,p,a).unwrap();
        });
        assert_eq!(auxiliary_nv.writes,4);
        auxiliary!(aux,inventory,pool,root,location,{
            let map=pool.pin().unwrap();
            assert!(aux.publish(&mut pool,&mut inventory,&advance,plan,approved).is_err());
            assert_eq!(pool.pin().unwrap(),map);
        });
        auxiliary!(aux,inventory,pool,root,location,{
            let map=pool.pin().unwrap();
            assert!(aux.preview_genesis(&mut pool,[85;32]).is_err());
            assert_eq!(pool.pin().unwrap(),map);
        });
        assert_eq!(auxiliary_nv.writes,4);
        assert_eq!(nv.writes,2);
        auxiliary!(aux,inventory,pool,root,location,{
            assert_eq!(root.current().unwrap(),initial_root);
            pool.audit().unwrap();
        });
        // The opaque coordinator payload above tests CAS only. Now
        // exercise real ciphertext retention through its typed path.
        let record=auxiliary!(aux,inventory,pool,root,location,{
            let record=aux.stage_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                id,transaction.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap();
            assert!(inventory.current(&mut pool).unwrap().pending().unwrap().retained.is_none());
            assert!(aux.observe(&mut pool,id,Domain::OtaRetention).unwrap().checkpoint.is_none());
            record
        });
        let (bind_plan,bind_approval)=auxiliary!(aux,inventory,pool,root,location,{
            inventory.preview(&mut pool,Transition::BindRetention(record)).unwrap()
        });
        auxiliary!(aux,inventory,pool,root,location,{
            let map=pool.pin().unwrap();
            assert!(aux.bind_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                id,record,bind_plan,bind_approval).is_err());
            assert_eq!(pool.pin().unwrap(),map);
        });
        let (plan,approved)=auxiliary!(aux,inventory,pool,root,location,{
            let map=pool.pin().unwrap();
            let candidate=aux.preview_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                id,record).unwrap();
            assert_eq!(pool.pin().unwrap(),map);candidate
        });
        auxiliary_nv.fail=2;
        auxiliary!(aux,inventory,pool,root,location,{
            assert!(aux.select_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                id,record,plan,approved).is_err());
        });
        auxiliary_nv.fail=0;
        auxiliary!(aux,inventory,pool,root,location,{
            let map=pool.pin().unwrap();
            aux.select_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                id,record,plan,approved).unwrap();
            assert_eq!(aux.stage_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                id,transaction.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap(),record);
            assert_eq!(pool.pin().unwrap(),map);
        });
        assert_eq!(auxiliary_nv.writes,5);
        // A plan produced before a separate inventory CAS cannot
        // authorize a later mutation, even when its logical cell and
        // the auxiliary registry itself still match.
        let (stale,stale_plan,stale_approval)=auxiliary!(aux,inventory,pool,root,location,{
            let expected=aux.observe(&mut pool,id,Domain::OtaCoordinator).unwrap().pin;
            let c=Change::Advance{identity:id,domain:Domain::OtaCoordinator,expected,
                next:Checkpoint{revision:3,payload:alloc::vec![0xcc;17]}};
            let (p,a)=aux.preview(&mut pool,&mut inventory,&c).unwrap();
            (c,p,a)
        });
        nv.fail=2;
        auxiliary!(aux,inventory,pool,root,location,{
            assert!(aux.bind_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                id,record,bind_plan,bind_approval).is_err());
        });
        nv.fail=0;
        auxiliary!(aux,inventory,pool,root,location,{
            let map=pool.pin().unwrap();
            let h=aux.bind_retention(&mut inventory,&mut location,&mut pool,&mut root,&key,
                id,record,bind_plan,bind_approval).unwrap();
            assert_eq!(h.pending().unwrap().retained,Some(record));
            assert_eq!(pool.pin().unwrap(),map);
            assert!(aux.publish(&mut pool,&mut inventory,&stale,stale_plan,stale_approval).is_err());
            assert_eq!(pool.pin().unwrap(),map);
        });
        assert_eq!(auxiliary_nv.writes,5);assert_eq!(nv.writes,3);
        #[cfg(feature="a2-confirmation")]
        auxiliary!(aux,inventory,pool,root,location,{
            // The real retained receipt is selected, but the opaque
            // coordinator is already occupied. No forward admission.
            let map=pool.pin().unwrap();
            assert!(inventory.verify_ready_multiplexed(&mut location,&mut pool,&mut root,&key,
                &mut aux,id.transaction,transaction.release).is_err());
            assert_eq!(root.current().unwrap(),initial_root);
            assert_eq!(pool.pin().unwrap(),map);
        });
        auxiliary!(aux,inventory,pool,root,location,{
            assert_eq!(root.current().unwrap(),initial_root);
            pool.audit().unwrap();
        });
    }

    #[test]
    fn primary_ota_inventory_reopens_exact_successor_after_nv_response_loss(){
        use relocation::inventory::{Inventory,Transaction,Transition,Terminal,Outcome};
        use block_dev::MemBlockDevice;
        let mut p=profile();p.config.source=[0;32];
        p.geometry=DynamicGeometry::new(2064,(16,2048),(0,2)).unwrap();
        let profile_pin=p.commitment().unwrap();
        let (_,map_genesis)=p.preview_empty_map().unwrap();
        let request=p.config.request;
        let key=DataKey::generate(request.device,request.binding,request.key_epoch).unwrap();
        let permissions=layout::InodePermissions{uid:0,gid:0,mode:0o755};
        let slots=validate_floor(request,p.config.floor).unwrap().slots();
        let mut clients=core::array::from_fn(|i|GenesisNv{domain:DOMAINS[i],
            binding:p.authorities[i].definition.binding().unwrap(),
            value:p.authorities[i].initial,fail:0,writes:0});
        let mut disk=MemBlockDevice::new(p.geometry.device_blocks());
        p.initialize_empty_map(&mut disk,p.device,profile_pin,map_genesis,&mut clients).unwrap();
        let prepared=p.prepare_direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,permissions).unwrap();
        let mut plan=prepared.plan;
        let reserved=prepared.reservation;
        p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,&mut plan,
            permissions,DirectCatalogStep::Reserve{authorized:reserved}).unwrap();
        let DirectCatalogResult::Placement(placement)=p.direct_catalog(&mut disk,p.device,profile_pin,
            &mut clients,&key,&mut plan,permissions,DirectCatalogStep::RecoverReservation{authorized:reserved})
            .unwrap() else{panic!("placement expected");};
        let DirectCatalogResult::Selected(initial_root)=p.direct_catalog(&mut disk,p.device,profile_pin,
            &mut clients,&key,&mut plan,permissions,DirectCatalogStep::ResumePlacement{
                placement,authorized:placement.commitment(&p).unwrap()}).unwrap()
            else{panic!("root expected");};
        let migration=p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
            DirectMigrationStep::Preview{root:initial_root}).unwrap();
        let authorized=migration.commitment(&p).unwrap();
        p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
            DirectMigrationStep::Resume{plan:migration,authorized}).unwrap();
        p.direct_initial_retention(&mut disk,p.device,profile_pin,&mut clients,&key,
            migration,authorized,migration.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap();

        // Separate disposable inventory authority/slots. No changes to
        // the seven baseline profile authorities or to firmware.
        let mut nv=GenesisNv{domain:Domain::OtaInventory,binding:[80;32],value:[81;32],fail:0,writes:0};
        let mut nv_disk=MemBlockDevice::new(2);
        macro_rules! open{
            ($inventory:ident,$pool:ident,$root:ident,$location:ident,$body:block)=>{{
                let mut lease=DeviceLease::new(&mut disk,p.geometry.device_blocks()).unwrap();
                let (region,mut map_region,regions)=lease.split_primary(p.geometry,&[
                    (2,2),(4,2),(6,2),(8,2),(10,2),(12,2)]).unwrap();
                let [mut rr,mut lr,_,_,_,_]=regions.try_into().ok().unwrap();
                let [map_nv,root_nv,location_nv,_,_,_,_]=&mut clients;
                let mut ms=BlockSlots::new(&mut map_region).unwrap();
                let mut rs=BlockSlots::new(&mut rr).unwrap();
                let mut ls=BlockSlots::new(&mut lr).unwrap();
                let map=crate::nv_dynamic::Authority::new(nv_checkpoint::Journal::new(map_nv,&mut ms,
                    DOMAINS[0],p.authorities[0].definition.binding().unwrap()).unwrap(),p.device,
                    p.config.pool,p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                let mut $pool=Primary::open_leased(region,map,p.device,p.config.pool,p.geometry.device_blocks(),
                    p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                let mut $root=crate::nv_root::Authority::new(nv_checkpoint::Journal::new(root_nv,&mut rs,
                    DOMAINS[1],p.authorities[1].definition.binding().unwrap()).unwrap(),
                    crate::nv_root::Config{request,initial:p.authorities[1].initial}).unwrap();
                let mut $location=Relocation::new(nv_checkpoint::Journal::new(location_nv,&mut ls,
                    DOMAINS[2],p.authorities[2].definition.binding().unwrap()).unwrap(),p.config).unwrap();
                let mut is=BlockSlots::new(&mut nv_disk).unwrap();
                let mut $inventory=Inventory::new(nv_checkpoint::Journal::new(&mut nv,&mut is,
                    Domain::OtaInventory,[80;32]).unwrap(),&p).unwrap();
                $body
            }}
        }
        open!(inventory,pool,root,location,{
            let approval=inventory.genesis_commitment().unwrap();
            inventory.initialize(&mut pool,[81;32],approval).unwrap();
            assert!(inventory.current(&mut pool).unwrap().entries().is_empty());
        });
        for i in 0..2u8{
            let id=[100+i*10;32];
            let (transition,publication,approval)=open!(inventory,pool,root,location,{
                let live=root.current().unwrap();
                let anchor=location.ota_anchor(&mut pool,&mut root,&key,id,live).unwrap();
                let transition=Transition::Begin(Transaction{anchor,release:[120+i;32],
                    authorities:core::array::from_fn(|j|[101+i*10+j as u8;32])});
                let (publication,approval)=inventory.preview(&mut pool,transition).unwrap();
                (transition,publication,approval)
            });
            let before=nv.writes;
            nv.fail=if i==0{1}else{2};
            open!(inventory,pool,root,location,{
                assert!(inventory.publish(&mut location,&mut pool,&mut root,&key,
                    transition,publication,approval).is_err());
            });
            nv.fail=0;
            open!(inventory,pool,root,location,{
                let selected=inventory.publish(&mut location,&mut pool,&mut root,&key,
                    transition,publication,approval).unwrap();
                assert_eq!(selected.pending().unwrap().transaction.anchor.transaction,id);
            });
            assert_eq!(nv.writes,before+1);
            // Bind an independently selected ciphertext copy before
            // permitting the simulated application.
            let Transition::Begin(transaction)=transition else{panic!("begin expected");};
            let mut retain_nv=GenesisNv{domain:Domain::OtaRetention,binding:transaction.authorities[0],
                value:[82;32],fail:0,writes:0};
            let mut retain_disk=MemBlockDevice::new(2);
            open!(inventory,pool,root,location,{
                let mut slots=BlockSlots::new(&mut retain_disk).unwrap();
                let mut retention=Retention::new(nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,
                    Domain::OtaRetention,transaction.authorities[0]).unwrap(),p.config,id).unwrap();
                let before=pool.pin().unwrap();
                assert!(inventory.verify_ready(&mut location,&mut pool,&mut root,&key,&mut retention,
                    id,transaction.release).is_err());
                assert_eq!(pool.pin().unwrap(),before);
            });
            retain_nv.fail=2;
            open!(inventory,pool,root,location,{
                let mut slots=BlockSlots::new(&mut retain_disk).unwrap();
                let mut retention=Retention::new(nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,
                    Domain::OtaRetention,transaction.authorities[0]).unwrap(),p.config,id).unwrap();
                assert!(inventory.capture_pending(&mut location,&mut pool,&mut root,&key,&mut retention,
                    [82;32],id,transaction.anchor.commitment().unwrap(),8*BLOCK_SIZE).is_err());
            });
            retain_nv.fail=0;
            let record=open!(inventory,pool,root,location,{
                let mut slots=BlockSlots::new(&mut retain_disk).unwrap();
                let mut retention=Retention::new(nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,
                    Domain::OtaRetention,transaction.authorities[0]).unwrap(),p.config,id).unwrap();
                inventory.capture_pending(&mut location,&mut pool,&mut root,&key,&mut retention,
                    [82;32],id,transaction.anchor.commitment().unwrap(),8*BLOCK_SIZE).unwrap()
            });
            assert_eq!(retain_nv.writes,1);
            let bind=Transition::BindRetention(record);
            let (bind_plan,bind_approval)=open!(inventory,pool,root,location,{
                inventory.preview(&mut pool,bind).unwrap()
            });
            nv.fail=2;
            open!(inventory,pool,root,location,{
                let mut slots=BlockSlots::new(&mut retain_disk).unwrap();
                let mut retention=Retention::new(nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,
                    Domain::OtaRetention,transaction.authorities[0]).unwrap(),p.config,id).unwrap();
                assert!(inventory.bind_retention(&mut location,&mut pool,&mut root,&key,&mut retention,
                    record,bind_plan,bind_approval).is_err());
            });
            nv.fail=0;
            let before=nv.writes;
            open!(inventory,pool,root,location,{
                let mut slots=BlockSlots::new(&mut retain_disk).unwrap();
                let mut retention=Retention::new(nv_checkpoint::Journal::new(&mut retain_nv,&mut slots,
                    Domain::OtaRetention,transaction.authorities[0]).unwrap(),p.config,id).unwrap();
                let h=inventory.bind_retention(&mut location,&mut pool,&mut root,&key,&mut retention,
                    record,bind_plan,bind_approval).unwrap();
                assert_eq!(h.pending().unwrap().retained,Some(record));
                assert_eq!(inventory.verify_ready(&mut location,&mut pool,&mut root,&key,&mut retention,
                    id,transaction.release).unwrap(),record);
            });
            assert_eq!(nv.writes,before);
            // Simulate a catalog update, not an actual firmware commit.
            let (close,publication,approval)=open!(inventory,pool,root,location,{
                let final_root={
                    let (mut device,mut root)=location.attach_pooled(&mut pool,&mut root).unwrap();
                    let mut storage=Storage::attach_current(&mut device,&mut root).unwrap();
                    let name=if i==0{"first"}else{"second"};
                    storage.create_catalog_file(&mut root,&key,1,name,permissions,2,b"OTA",slots,0).unwrap();
                    root.current().unwrap()
                };
                let close=Transition::Close{transaction:id,terminal:Terminal{
                    outcome:if i==0{Outcome::Confirmed}else{Outcome::Reverted},
                    root:final_root,evidence:[130+i;32]}};
                let (publication,approval)=inventory.preview(&mut pool,close).unwrap();
                (close,publication,approval)
            });
            nv.fail=2;
            open!(inventory,pool,root,location,{
                assert!(inventory.simulated_close(&mut location,&mut pool,&mut root,&key,
                    close,publication,approval).is_err());
            });
            nv.fail=0;
            let before=nv.writes;
            open!(inventory,pool,root,location,{
                let map_before=pool.pin().unwrap();
                let h=inventory.simulated_close(&mut location,&mut pool,&mut root,&key,
                    close,publication,approval).unwrap();
                assert!(h.pending().is_none());assert_eq!(h.entries().len(),usize::from(i)+1);
                assert_eq!(pool.pin().unwrap(),map_before);
            });
            assert_eq!(nv.writes,before);
        }
        open!(inventory,pool,root,location,{
            let h=inventory.current(&mut pool).unwrap();
            assert_eq!(h.revision(),7);
            assert_eq!(h.entries()[0].terminal.unwrap().outcome,Outcome::Confirmed);
            assert_eq!(h.entries()[1].terminal.unwrap().outcome,Outcome::Reverted);
            assert_eq!(root.current().unwrap(),h.entries()[1].terminal.unwrap().root);
        });
    }

    #[test]
    fn direct_reservation_recovers_exact_placement_after_ambiguous_map_publication(){
        let mut p=profile();p.config.source=[0;32];
        let pin=p.commitment().unwrap();
        let (_,map_genesis)=p.preview_empty_map().unwrap();
        let request=p.config.request;
        let key=DataKey::generate(request.device,request.binding,request.key_epoch).unwrap();
        let permissions=layout::InodePermissions{uid:0,gid:0,mode:0o755};
        for cut in [0,1,2]{
            let mut clients=core::array::from_fn(|i|GenesisNv{domain:DOMAINS[i],
                binding:p.authorities[i].definition.binding().unwrap(),
                value:p.authorities[i].initial,fail:0,writes:0});
            let mut disk=block_dev::MemBlockDevice::new(p.geometry.device_blocks());
            p.initialize_empty_map(&mut disk,p.device,pin,map_genesis,&mut clients).unwrap();
            let prepared=p.prepare_direct_catalog(&mut disk,p.device,pin,&mut clients,&key,permissions).unwrap();
            let reserved=prepared.reservation;
            let plan_pin=prepared.plan.commitment().unwrap();
            let bytes=prepared.plan.encode().unwrap();
            let mut plan=CatalogGenesisPlan::decode(&bytes,plan_pin).unwrap();
            let recover=DirectCatalogStep::RecoverReservation{authorized:reserved};
            let before=disk.clone();
            assert_eq!(p.direct_catalog(&mut disk,p.device,pin,&mut clients,&key,&mut plan,
                permissions,recover).unwrap(),DirectCatalogResult::Unreserved);
            assert_eq!(disk.data(),before.data());
            let prior=clients[0].writes;
            clients[0].fail=cut;
            let reserve=DirectCatalogStep::Reserve{authorized:reserved};
            let result=p.direct_catalog(&mut disk,p.device,pin,&mut clients,&key,&mut plan,
                permissions,reserve);
            assert_eq!(result.is_ok(),cut==0);
            clients[0].fail=0;
            let mut plan=CatalogGenesisPlan::decode(&bytes,plan_pin).unwrap();
            let before=disk.clone();
            let selected=p.direct_catalog(&mut disk,p.device,pin,&mut clients,&key,&mut plan,
                permissions,recover).unwrap();
            assert_eq!(disk.data(),before.data());
            if cut==1{
                assert_eq!(selected,DirectCatalogResult::Unreserved);
                assert_eq!(clients[0].writes,prior);
                assert!(matches!(p.direct_catalog(&mut disk,p.device,pin,&mut clients,&key,&mut plan,
                    permissions,reserve).unwrap(),DirectCatalogResult::Reserved(_)));
            }else{
                assert!(matches!(selected,DirectCatalogResult::Placement(_)));
            }
            assert_eq!(clients[0].writes,prior+1);
            let DirectCatalogResult::Placement(placement)=p.direct_catalog(&mut disk,p.device,pin,&mut clients,&key,
                &mut plan,permissions,recover).unwrap() else{panic!("placement expected");};
            let authorization=placement.commitment(&p).unwrap();
            let encoded=placement.encode(&p).unwrap();
            let placement=DirectPlacement::decode(&p,&encoded,authorization).unwrap();
            assert!(DirectPlacement::decode(&p,&encoded,[1;32]).is_err());
            assert!(DirectPlacement::decode(&p,&encoded[..239],authorization).is_err());
            for i in [8,40,72,104,168,200,208,232]{
                let mut changed=encoded;changed[i]^=1;
                assert!(DirectPlacement::decode(&p,&changed,authorization).is_err());
            }
            let mut other=p.clone();other.transaction=[0x88;32];
            assert!(DirectPlacement::decode(&other,&encoded,authorization).is_err());
            let before=disk.clone();
            let mut wrong=placement;wrong.allocation.birth+=1;
            assert!(p.direct_catalog(&mut disk,p.device,pin,&mut clients,&key,&mut plan,
                permissions,DirectCatalogStep::ResumePlacement{placement:wrong,authorized:authorization}).is_err());
            assert_eq!(disk.data(),before.data());
            let step=DirectCatalogStep::ResumePlacement{placement,authorized:authorization};
            assert!(matches!(p.direct_catalog(&mut disk,p.device,pin,&mut clients,&key,&mut plan,
                permissions,step).unwrap(),DirectCatalogResult::Selected(_)));
            let before=disk.clone();
            assert!(p.direct_catalog(&mut disk,p.device,pin,&mut clients,&key,&mut plan,
                permissions,recover).is_err());
            assert_eq!(disk.data(),before.data());
        }
    }

    #[test]
    fn direct_catalog_preparation_requires_exact_unused_empty_map_without_writes(){
        let mut p=profile();p.config.source=[0;32];
        let pin=p.commitment().unwrap();
        let (_,map_genesis)=p.preview_empty_map().unwrap();
        let request=p.config.request;
        let key=DataKey::generate(request.device,request.binding,request.key_epoch).unwrap();
        let permissions=layout::InodePermissions{uid:0,gid:0,mode:0o755};
        let mut clients=core::array::from_fn(|i|GenesisNv{domain:DOMAINS[i],
            binding:p.authorities[i].definition.binding().unwrap(),
            value:p.authorities[i].initial,fail:0,writes:0});
        let mut disk=block_dev::MemBlockDevice::new(p.geometry.device_blocks());
        assert!(p.prepare_direct_catalog(&mut disk,p.device,pin,&mut clients,&key,permissions).is_err());
        assert!(clients.iter().all(|n|n.writes==0));
        p.initialize_empty_map(&mut disk,p.device,pin,map_genesis,&mut clients).unwrap();
        let before=disk.clone();
        let expected=core::array::from_fn::<_,7,_>(|i|clients[i].writes);
        for i in 1..7{
            let value=clients[i].value;clients[i].value=[0x88;32];
            assert!(p.prepare_direct_catalog(&mut disk,p.device,pin,&mut clients,&key,permissions).is_err());
            clients[i].value=value;
        }
        let wrong=DataKey::generate([0x99;16],request.binding,request.key_epoch).unwrap();
        assert!(p.prepare_direct_catalog(&mut disk,p.device,pin,&mut clients,&wrong,permissions).is_err());
        let prepared=p.prepare_direct_catalog(&mut disk,p.device,pin,&mut clients,&key,permissions).unwrap();
        assert_eq!(disk.data(),before.data());
        assert_eq!(core::array::from_fn::<_,7,_>(|i|clients[i].writes),expected);
        let mut plan=CatalogGenesisPlan::decode(&prepared.plan.encode().unwrap(),
            prepared.plan.commitment().unwrap()).unwrap();
        let a=p.direct_catalog(&mut disk,p.device,pin,&mut clients,&key,&mut plan,
            permissions,DirectCatalogStep::Reserve{authorized:prepared.reservation}).unwrap();
        assert!(matches!(a,DirectCatalogResult::Reserved(_)));
        let before=disk.clone();
        let expected=core::array::from_fn::<_,7,_>(|i|clients[i].writes);
        assert!(p.prepare_direct_catalog(&mut disk,p.device,pin,&mut clients,&key,permissions).is_err());
        assert_eq!(disk.data(),before.data());
        assert_eq!(core::array::from_fn::<_,7,_>(|i|clients[i].writes),expected);
    }

    #[test]
    fn direct_catalog_location_is_last_and_recovery_never_mounts_an_unselected_owner(){
        use soso_storage_pool::commit::authenticated::dynamic::Dynamic;
        use crate::encrypted_storage::pooled;
        use block_dev::MemBlockDevice;
        type Location<'a>=Relocation<'a,GenesisNv,BlockSlots<'a,MemBlockDevice>>;
        let mut p=profile();let legacy=p.config;
        p.config.source=[0;32];
        assert_ne!(p.config.binding().unwrap(),legacy.binding().unwrap());
        let profile_pin=p.commitment().unwrap();
        let (_,map_genesis)=p.preview_empty_map().unwrap();
        let request=p.config.request;
        let key=DataKey::generate(request.device,request.binding,request.key_epoch).unwrap();
        let permissions=layout::InodePermissions{uid:0,gid:0,mode:0o755};
        let slots=validate_floor(request,p.config.floor).unwrap().slots();
        let mut plan=CatalogGenesisPlan::prepare(&key,request,slots,permissions).unwrap();
        let bytes=plan.encode().unwrap();let plan_pin=plan.commitment().unwrap();
        let reservation=Location::prepare_direct_reservation(p.config,&plan).unwrap();
        let (expected,_,_)=plan.verify(&key,request,slots,permissions).unwrap();
        assert!(Location::prepare_raw(p.config,expected).is_err());
        assert!(Location::prepare_direct_reservation(legacy,&plan).is_err());
        for root_cut in [0,1,2]{
            for location_cut in [0,1,2]{
                let mut clients=core::array::from_fn(|i|GenesisNv{domain:DOMAINS[i],
                    binding:p.authorities[i].definition.binding().unwrap(),
                    value:p.authorities[i].initial,fail:0,writes:0});
                let mut disk=MemBlockDevice::new(p.geometry.device_blocks());
                p.initialize_empty_map(&mut disk,p.device,profile_pin,map_genesis,&mut clients).unwrap();
                let mut restored=CatalogGenesisPlan::decode(&bytes,plan_pin).unwrap();
                let DirectCatalogResult::Reserved(a)=p.direct_catalog(&mut disk,p.device,profile_pin,
                    &mut clients,&key,&mut restored,permissions,DirectCatalogStep::Reserve{authorized:reservation}).unwrap()
                    else{panic!("reservation expected");};
                assert_eq!(p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,
                    &mut restored,permissions,DirectCatalogStep::Inspect{authorized:reservation}).unwrap(),
                    DirectCatalogResult::Reserved(a));
                assert!(p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,
                    &mut restored,permissions,DirectCatalogStep::Reserve{authorized:reservation}).is_err());
                let authorized=Location::prepare_direct(p.config,a,&mut restored,&key,permissions).unwrap();
                let step=DirectCatalogStep::Resume{allocation:a,authorized};
                assert!(p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,&mut restored,
                    permissions,DirectCatalogStep::Resume{allocation:a,authorized:[1;32]}).is_err());
                assert_eq!(clients[1].writes,0);assert_eq!(clients[2].writes,0);
                if root_cut!=0{
                    clients[1].fail=root_cut;
                    assert!(p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,
                        &mut restored,permissions,step).is_err());
                    assert_eq!(clients[2].writes,0);
                    clients[1].fail=0;
                }
                clients[2].fail=location_cut;
                assert_eq!(p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,
                    &mut restored,permissions,step).is_ok(),location_cut==0);
                clients[2].fail=0;
                let before_map_writes=clients[0].writes;
                assert_eq!(p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,
                    &mut restored,permissions,step).unwrap(),DirectCatalogResult::Selected(expected));
                assert_eq!(clients[0].writes,before_map_writes);
                assert_eq!(clients[1].writes,1);assert_eq!(clients[2].writes,1);
                assert!(clients[3..].iter().all(|n|n.writes==0));
                // Ordinary pooled attach must not find a direct-location
                // owner even after root selection. The authorized location
                // selects the exact incarnation and rejects raw paths.
                {
                    let mut lease=DeviceLease::new(&mut disk,p.geometry.device_blocks()).unwrap();
                    let (region,mut map_region,regions)=lease.split_primary(p.geometry,&[(2,2),(4,2),
                        (6,2),(8,2),(10,2),(12,2)]).unwrap();
                    let [mut rr,mut lr,_,_,_,_]=regions.try_into().ok().unwrap();
                    let [map_nv,root_nv,location_nv,_,_,_,_]=&mut clients;
                    let mut ms=BlockSlots::new(&mut map_region).unwrap();
                    let mut rs=BlockSlots::new(&mut rr).unwrap();
                    let mut ls=BlockSlots::new(&mut lr).unwrap();
                    let map=crate::nv_dynamic::Authority::new(nv_checkpoint::Journal::new(map_nv,&mut ms,
                        DOMAINS[0],p.authorities[0].definition.binding().unwrap()).unwrap(),p.device,
                        p.config.pool,p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                    let mut pool=Dynamic::open_leased(region,map,p.device,p.config.pool,p.geometry.device_blocks(),
                        p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                    let mut root=crate::nv_root::Authority::new(nv_checkpoint::Journal::new(root_nv,&mut rs,
                        DOMAINS[1],p.authorities[1].definition.binding().unwrap()).unwrap(),
                        crate::nv_root::Config{request,initial:p.authorities[1].initial}).unwrap();
                    let mut location=Relocation::new(nv_checkpoint::Journal::new(location_nv,&mut ls,
                        DOMAINS[2],p.authorities[2].definition.binding().unwrap()).unwrap(),p.config).unwrap();
                    assert!(pooled::attach(&mut pool,&mut root,request).is_err());
                    assert!(location.check_raw([0;32],expected).is_err());
                    let (mut device,mut root)=location.attach_pooled(&mut pool,&mut root).unwrap();
                    let mut storage=Storage::attach_current(&mut device,&mut root).unwrap();
                    assert_eq!(storage.verify_current(&key,slots).unwrap().next_inode(),Some(2));
                }
                // Root reset/substitution cannot be interpreted as a
                // new genesis after the location was selected.
                let saved=clients[1].value;
                clients[1].value=p.authorities[1].initial;
                let before=disk.clone();
                assert!(p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,
                    &mut restored,permissions,step).is_err());
                assert_eq!(disk.data(),before.data());
                clients[1].value=saved;
                assert_eq!(clients[1].writes,1);assert_eq!(clients[2].writes,1);
                // Retention or role state is outside the genesis stage.
                clients[3].value=[0x88;32];
                assert!(p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,
                    &mut restored,permissions,step).is_err());
                assert_eq!(disk.data(),before.data());
                clients[3].value=p.authorities[3].initial;
                // Migrate to Primary before creating retention, so a
                // historical copy can be born with a native typed role.
                // Distribute all three map NV outcomes across the nine
                // independent root/location failure combinations.
                let map_cut=(root_cut+location_cut)%3;
                let before_map_writes=clients[0].writes;
                let plan=p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
                    DirectMigrationStep::Preview{root:expected}).unwrap();
                assert_eq!(clients[0].writes,before_map_writes);
                let before=disk.clone();
                assert!(p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
                    DirectMigrationStep::Resume{plan,authorized:[1;32]}).is_err());
                assert_eq!(disk.data(),before.data());
                let authorized=plan.commitment(&p).unwrap();
                let encoded=plan.encode(&p).unwrap();
                let plan=DirectMigration::decode(&p,&encoded,authorized).unwrap();
                assert!(DirectMigration::decode(&p,&encoded,[1;32]).is_err());
                assert!(DirectMigration::decode(&p,&encoded[..encoded.len()-1],authorized).is_err());
                let mut other=p.clone();other.transaction=[0x88;32];
                assert!(DirectMigration::decode(&other,&encoded,authorized).is_err());
                for i in [0,8,40,encoded.len()-1]{
                    let mut changed=encoded.clone();changed[i]^=1;
                    assert!(DirectMigration::decode(&p,&changed,authorized).is_err());
                }
                let migration=DirectMigrationStep::Resume{plan,authorized};
                clients[0].fail=map_cut;
                assert_eq!(p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
                    migration).is_ok(),map_cut==0);
                clients[0].fail=0;
                assert_eq!(p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
                    migration).unwrap(),plan);
                assert_eq!(clients[0].writes,before_map_writes+1);
                let selected=disk.clone();
                assert_eq!(p.direct_primary_migration(&mut disk,p.device,profile_pin,&mut clients,&key,
                    migration).unwrap(),plan);
                assert_eq!(disk.data(),selected.data());assert_eq!(clients[0].writes,before_map_writes+1);
                assert!(p.direct_catalog(&mut disk,p.device,profile_pin,&mut clients,&key,
                    &mut restored,permissions,step).is_err());
                assert_eq!(disk.data(),selected.data());
                assert_eq!(clients[1].writes,1);assert_eq!(clients[2].writes,1);
                assert!(clients[3..].iter().all(|n|n.writes==0));
                struct Probe{calls:usize}
                impl Consumer for Probe{
                    type Output=RootPin;
                    fn consume<D:BlockDevice,A:RootAuthority>(&mut self,storage:&mut Storage<'_,D>,
                        root:&mut A,key:&DataKey,slots:u64)->Result<RootPin,Error>{
                        self.calls+=1;
                        if storage.verify_current(key,slots)?.next_inode()!=Some(2){
                            return Err(Error::Authentication);
                        }
                        root.current()
                    }
                }
                let mut probe=Probe{calls:0};
                assert!(p.with_mount(&mut disk,p.device,profile_pin,&mut clients,&key,&mut probe).is_err());
                assert_eq!(probe.calls,0);
                let anchor_pin=plan.anchor.commitment().unwrap();
                let before=disk.clone();
                assert!(p.direct_initial_retention(&mut disk,p.device,profile_pin,&mut clients,&key,
                    plan,authorized,[1;32],8*BLOCK_SIZE).is_err());
                assert_eq!(disk.data(),before.data());
                let retention_cut=(root_cut+2*location_cut)%3;
                clients[3].fail=retention_cut;
                assert_eq!(p.direct_initial_retention(&mut disk,p.device,profile_pin,&mut clients,&key,
                    plan,authorized,anchor_pin,8*BLOCK_SIZE).is_ok(),retention_cut==0);
                clients[3].fail=0;
                let retained=p.direct_initial_retention(&mut disk,p.device,profile_pin,&mut clients,&key,
                    plan,authorized,anchor_pin,8*BLOCK_SIZE).unwrap();
                assert_eq!(retained.anchor,plan.anchor);
                assert_ne!(retained.allocation,a);
                let before_map_writes=clients[0].writes;let selected=disk.clone();
                assert_eq!(p.direct_initial_retention(&mut disk,p.device,profile_pin,&mut clients,&key,
                    plan,authorized,anchor_pin,8*BLOCK_SIZE).unwrap(),retained);
                assert_eq!(disk.data(),selected.data());assert_eq!(clients[0].writes,before_map_writes);
                assert_eq!(clients[1].writes,1);assert_eq!(clients[2].writes,1);assert_eq!(clients[3].writes,1);
                assert!(clients[4..].iter().all(|n|n.writes==0));
                assert_eq!(p.with_mount(&mut disk,p.device,profile_pin,&mut clients,&key,&mut probe).unwrap(),expected);
                assert_eq!(probe.calls,1);
                let saved=clients[3].value;clients[3].value=p.authorities[3].initial;
                assert!(p.with_mount(&mut disk,p.device,profile_pin,&mut clients,&key,&mut probe).is_err());
                assert_eq!(probe.calls,1);assert_eq!(disk.data(),selected.data());
                clients[3].value=saved;
            }
        }
    }

    #[test]
    fn pooled_catalog_genesis_keeps_exact_allocation_and_root_across_nv_cuts(){
        use soso_storage_pool::commit::authenticated::dynamic::Dynamic;
        use crate::encrypted_storage::{CatalogGenesisPlan,pooled};
        let p=profile();let profile_pin=p.commitment().unwrap();
        let (_,map_genesis)=p.preview_empty_map().unwrap();
        let request=p.config.request;
        let key=DataKey::generate(request.device,request.binding,request.key_epoch).unwrap();
        let permissions=sosofs::layout::InodePermissions{uid:0,gid:0,mode:0o755};
        let slots=validate_floor(request,p.config.floor).unwrap().slots();
        let plan=CatalogGenesisPlan::prepare(&key,request,slots,permissions).unwrap();
        let bytes=plan.encode().unwrap();let plan_pin=plan.commitment().unwrap();
        let reservation=pooled::genesis_reservation_commitment(p.config.pool,request,
            p.config.guarantee,p.config.floor,&plan).unwrap();
        for fail in [0,1,2]{
            let mut clients=core::array::from_fn(|i|GenesisNv{domain:DOMAINS[i],
                binding:p.authorities[i].definition.binding().unwrap(),
                value:p.authorities[i].initial,fail:0,writes:0});
            let mut disk=block_dev::MemBlockDevice::new(p.geometry.device_blocks());
            p.initialize_empty_map(&mut disk,p.device,profile_pin,map_genesis,&mut clients).unwrap();
            let mut allocation=None;
            let mut final_map=None;
            let mut final_pin=None;
            for attempt in 0..2{
                clients[1].fail=if attempt==0{fail}else{0};
                let mut lease=DeviceLease::new(&mut disk,p.geometry.device_blocks()).unwrap();
                let (region,mut map_region,regions)=lease.split_primary(p.geometry,&[(2,2),(4,2),
                    (6,2),(8,2),(10,2),(12,2)]).unwrap();
                let [mut root_region,_,_,_,_,_]=regions.try_into().ok().unwrap();
                let [map_nv,root_nv,_,_,_,_,_]=&mut clients;
                let mut ms=BlockSlots::new(&mut map_region).unwrap();
                let mut rs=BlockSlots::new(&mut root_region).unwrap();
                let map=crate::nv_dynamic::Authority::new(nv_checkpoint::Journal::new(map_nv,&mut ms,
                    DOMAINS[0],p.authorities[0].definition.binding().unwrap()).unwrap(),p.device,
                    p.config.pool,p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                let mut pool=Dynamic::open_leased(region,map,p.device,p.config.pool,p.geometry.device_blocks(),
                    p.geometry.data_start(),p.geometry.data_blocks()).unwrap();
                let mut root=crate::nv_root::Authority::new(nv_checkpoint::Journal::new(root_nv,&mut rs,
                    DOMAINS[1],p.authorities[1].definition.binding().unwrap()).unwrap(),
                    crate::nv_root::Config{request,initial:p.authorities[1].initial}).unwrap();
                let mut restored=CatalogGenesisPlan::decode(&bytes,plan_pin).unwrap();
                let a=if attempt==0{
                    let a=pooled::reserve_catalog_genesis(&mut pool,&mut root,&key,request,
                        p.config.guarantee,p.config.floor,&mut restored,reservation,permissions).unwrap();
                    allocation=Some(a);
                    assert!(pooled::reserve_catalog_genesis(&mut pool,&mut root,&key,request,
                        p.config.guarantee,p.config.floor,&mut restored,reservation,permissions).is_err());
                    a
                }else{
                    let a=pooled::inspect_catalog_genesis_reservation(&pool,request,p.config.guarantee,
                        p.config.floor,&restored,reservation).unwrap();
                    assert_eq!(Some(a),allocation);
                    a
                };
                let authorized=pooled::catalog_genesis_commitment(request,a,&restored).unwrap();
                let before=pool.pin().unwrap();
                assert!(pooled::resume_catalog(&mut pool,&mut root,&key,request,a,&mut restored,[1;32],
                    permissions).is_err());
                assert_eq!(pool.pin().unwrap(),before);
                let result=pooled::resume_catalog(&mut pool,&mut root,&key,request,a,&mut restored,
                    authorized,permissions);
                if attempt==0{
                    assert_eq!(result.is_ok(),fail==0);
                    final_map=Some(pool.pin().unwrap());
                    final_pin=result.ok();
                }else{
                    let pin=result.unwrap();
                    assert_eq!(Some(pool.pin().unwrap()),final_map);
                    if let Some(expected)=final_pin{assert_eq!(pin,expected);}
                    let (mut device,mut root)=pooled::attach(&mut pool,&mut root,request).unwrap();
                    let mut storage=Storage::attach_current(&mut device,&mut root).unwrap();
                    assert_eq!(storage.verify_current(&key,slots).unwrap().next_inode(),Some(2));
                }
            }
            assert_eq!(clients[1].writes,1);
            assert!(clients[2..].iter().all(|n|n.writes==0));
        }
    }

    #[test]
    fn primary_empty_map_genesis_resumes_only_exact_authorized_state(){
        let p=profile();let profile_pin=p.commitment().unwrap();
        let (_,genesis)=p.preview_empty_map().unwrap();
        for fail in [0,1,2]{
            let mut clients=core::array::from_fn(|i|GenesisNv{domain:DOMAINS[i],
                binding:p.authorities[i].definition.binding().unwrap(),
                value:p.authorities[i].initial,fail:0,writes:0});
            let mut disk=block_dev::MemBlockDevice::new(p.geometry.device_blocks());
            let mut guard=[0;block_dev::BLOCK_SIZE];guard.fill(0x5a);
            disk.write_block(14,&guard).unwrap();
            let original=disk.data().to_vec();
            assert!(p.initialize_empty_map(&mut disk,p.device,profile_pin,[1;32],&mut clients).is_err());
            clients[1].value=[0x88;32];
            assert!(p.initialize_empty_map(&mut disk,p.device,profile_pin,genesis,&mut clients).is_err());
            clients[1].value=p.authorities[1].initial;
            assert_eq!(disk.data(),original.as_slice());
            clients[0].fail=fail;
            assert_eq!(p.initialize_empty_map(&mut disk,p.device,profile_pin,genesis,&mut clients).is_ok(),fail==0);
            let staged=disk.data().to_vec();
            clients[0].fail=0;
            p.initialize_empty_map(&mut disk,p.device,profile_pin,genesis,&mut clients).unwrap();
            let selected=disk.data().to_vec();
            assert_eq!(staged,selected);
            assert_eq!(clients[0].writes,1);
            assert!(clients[1..].iter().all(|n|n.writes==0));
            p.initialize_empty_map(&mut disk,p.device,profile_pin,genesis,&mut clients).unwrap();
            assert_eq!(disk.data(),selected.as_slice());
            assert_eq!(clients[0].writes,1);
            // Replaying the original blank image with the current NV
            // must never be treated as an unused selector.
            let mut replay=block_dev::MemBlockDevice::new(p.geometry.device_blocks());
            replay.data_mut().copy_from_slice(&original);
            assert!(p.initialize_empty_map(&mut replay,p.device,profile_pin,genesis,&mut clients).is_err());
            assert_eq!(replay.data(),original.as_slice());
        }
    }
    #[test]
    fn primary_mount_profile_rejects_identity_layout_and_authority_substitution(){
        let p=profile();let pin=p.commitment().unwrap();
        let mut clients=core::array::from_fn(|i|NoIo{domain:DOMAINS[i],
            binding:p.authorities[i].definition.binding().unwrap()});
        p.check(p.device,pin,&clients).unwrap();
        assert!(p.check([12;32],pin,&clients).is_err());
        assert!(p.check(p.device,[0;32],&clients).is_err());
        clients.swap(1,2);
        assert!(p.check(p.device,pin,&clients).is_err());
        clients.swap(1,2);
        let mut other=p.clone();other.authorities[1].slot_start=528;
        assert_ne!(other.commitment().unwrap(),pin);
        assert!(other.check(p.device,pin,&clients).is_err());
        let mut other=p.clone();other.authorities[1].slot_start=16;
        assert!(other.commitment().is_err());
        let mut other=p.clone();other.authorities[2].slot_start=3;
        assert!(other.commitment().is_err());
        let mut other=p.clone();other.authorities[0].slot_start=14;
        assert!(other.commitment().is_err());
        let mut other=p.clone();other.authorities[1].definition.index=p.authorities[0].definition.index;
        assert!(other.commitment().is_err());
        let mut other=p.clone();other.authorities[1].definition.tpm_identity=[10;32];
        assert!(other.commitment().is_err());
        let mut other=p.clone();other.authorities[6].initial=[0;32];
        assert!(other.commitment().is_err());
        let mut other=p.clone();other.authorities[6].initial=[88;32];
        assert_ne!(other.commitment().unwrap(),pin);
        assert!(other.check(p.device,pin,&clients).is_err());
        let mut other=p.clone();other.transaction=[33;32];
        assert_ne!(other.commitment().unwrap(),pin);
        assert!(other.check(p.device,pin,&clients).is_err());
    }
}
