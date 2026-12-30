//! Root-authenticated encrypted catalog on the common pool allocator.
//! The caller retains independent root authority, key custody and device
//! leases. An allocation is not permission to initialize or mount a
//! catalog. Never recycle it automatically after a partial genesis.
use super::*;
pub mod relocation;
pub mod primary_mount;
use soso_storage_pool::commit::authenticated::{classified::EncryptedPool,encrypted::EncryptedAllocation};

fn owner(pool:[u8;32],request:GenesisRequest)->[u8;32]{
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso pooled encrypted catalog v1\0");h.update(pool);
    h.update(request.device);h.update(request.binding);h.update(request.key_epoch.to_le_bytes());
    h.finalize().into()
}
fn validate_floor(request:GenesisRequest,floor:u64)->Result<Geometry,Error>{
    let geometry=Geometry::with_layout(request.physical_blocks,request.layout)?;
    let unit=match request.layout{Layout::Pairs=>2,Layout::Packed=>GROUP_BLOCKS};
    if floor%unit!=0 || floor>geometry.physical_blocks()-2{return Err(Error::InvalidContext);}
    Ok(geometry)
}

/// Capacity wrapper pinned by the authenticated allocation and exclusive
/// device borrow. It delegates freshness to the independent root NV.
/// Unlike the old raw-range ledger, capacity and floor come from PoolMap.
/// This is not a promise of spare physical CoW blocks in a full pool.
pub struct PooledAuthority<'a,A>{root:&'a mut A,request:GenesisRequest,allocation:EncryptedAllocation}
impl<A> PooledAuthority<'_,A>{
    fn matches_pin(&self,pin:RootPin)->bool{
        pin.device==self.request.device && pin.binding==self.request.binding &&
            pin.key_epoch==self.request.key_epoch && pin.generation!=0 && pin.digest!=[0;32]
    }
}
impl<A:RootAuthority> RootAuthority for PooledAuthority<'_,A>{
    fn current(&mut self)->Result<RootPin,Error>{
        let pin=self.root.current()?;
        if !self.matches_pin(pin){return Err(Error::Authentication);}Ok(pin)
    }
    fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
        if !self.matches_pin(old) || !self.matches_pin(next) ||
            old.generation.checked_add(1)!=Some(next.generation){return Err(Error::Authentication);}
        self.root.compare_exchange(old,next)
    }
    fn physical_floor(&mut self,root:RootCommitment,physical_blocks:u64)->Result<u64,Error>{
        let r=self.request;
        if root.device!=r.device || root.binding!=r.binding || root.key_epoch!=r.key_epoch ||
            root.layout!=r.layout || root.profile!=Profile::Catalog || physical_blocks!=r.physical_blocks ||
            physical_blocks!=self.allocation.blocks ||
            root.geometry!=Geometry::with_layout(physical_blocks,r.layout)?.slots(){
            return Err(Error::Authentication);
        }
        Ok(self.allocation.floor)
    }
}
impl<A:GenesisAuthority> GenesisAuthority for PooledAuthority<'_,A>{
    fn recover_genesis(&mut self,request:GenesisRequest)->Result<Option<RootPin>,Error>{
        if request!=self.request{return Err(Error::Authentication);}
        let selected=self.root.recover_genesis(request)?;
        if selected.is_some_and(|pin|!self.matches_pin(pin) || pin.generation!=1){
            return Err(Error::Authentication);
        }
        Ok(selected)
    }
    fn authorize_empty(&mut self,request:GenesisRequest)->Result<(),Error>{
        if request!=self.request{return Err(Error::Authentication);}
        self.root.authorize_empty(request)
    }
    fn genesis_floor(&mut self,request:GenesisRequest)->Result<u64,Error>{
        if request!=self.request{return Err(Error::Authentication);}
        Ok(self.allocation.floor)
    }
    fn initialize(&mut self,request:GenesisRequest,pin:RootPin)->Result<(),Error>{
        if request!=self.request || !self.matches_pin(pin) || pin.generation!=1{return Err(Error::Authentication);}
        self.root.initialize(request,pin)
    }
}

/// Explicit provisioning. The trusted administrator chooses the
/// allocation guarantee and the inner CoW floor. They have different
/// meanings: guarantee reserves total physical headroom; floor limits
/// inner allocation. An ambiguous genesis leaves the allocation intact.
pub fn provision<P:EncryptedPool,A:GenesisAuthority>(
    pool:&mut P,authority:&mut A,key:&DataKey,
    request:GenesisRequest,guarantee:u64,floor:u64,permissions:layout::InodePermissions)
    ->Result<(EncryptedAllocation,RootPin),Error>{
    let geometry=validate_floor(request,floor)?;
    authority.authorize_empty(request)?;
    if guarantee<floor || guarantee>request.physical_blocks{return Err(Error::InvalidContext);}
    let binding=pool.selector().map_err(|_|Error::Authentication)?.binding();
    let allocation=pool.create_encrypted(owner(binding,request),request.physical_blocks,guarantee,floor)
        .map_err(|_|Error::Authentication)?;
    let mut device=pool.borrow_encrypted(allocation).map_err(|_|Error::Authentication)?;
    let mut root=PooledAuthority{root:authority,request,allocation};
    let pin=provision_empty_catalog(&mut device,&mut root,key,request,geometry.slots(),permissions)?;
    Ok((allocation,pin))
}

/// Independent authorization for creating a classified empty allocation
/// for this exact encrypted plan and capacity policy. No allocation
/// incarnation is inferred from media bytes.
pub fn genesis_reservation_commitment(pool:[u8;32],request:GenesisRequest,
    guarantee:u64,floor:u64,plan:&CatalogGenesisPlan)->Result<[u8;32],Error>{
    validate_floor(request,floor)?;
    if pool==[0;32] || guarantee<floor || guarantee>request.physical_blocks{
        return Err(Error::InvalidContext);
    }
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso catalog genesis reservation v1\0");h.update(pool);
    h.update(request.device);h.update(request.binding);h.update(request.key_epoch.to_le_bytes());
    h.update([request.layout as u8]);h.update(request.physical_blocks.to_le_bytes());
    h.update(guarantee.to_le_bytes());h.update(floor.to_le_bytes());h.update(plan.commitment()?);
    Ok(h.finalize().into())
}

/// Allocate only on explicit authorization and unused root NV. An
/// ambiguous allocation publication must be resolved by reopening the
/// pool and inspecting its selected allocation, not calling create again.
pub fn reserve_catalog_genesis<P:EncryptedPool,A:GenesisAuthority>(
    pool:&mut P,authority:&mut A,key:&DataKey,request:GenesisRequest,
    guarantee:u64,floor:u64,plan:&mut CatalogGenesisPlan,authorized:[u8;32],
    permissions:layout::InodePermissions)->Result<EncryptedAllocation,Error>{
    let binding=pool.selector().map_err(|_|Error::Authentication)?.binding();
    if authorized!=genesis_reservation_commitment(binding,request,guarantee,floor,plan)?{
        return Err(Error::Authentication);
    }
    let geometry=validate_floor(request,floor)?;
    let (_,_,records)=plan.verify(key,request,geometry.slots(),permissions)?;
    if floor>geometry.physical_blocks()-2-geometry.physical_cost(records)?{
        return Err(Error::InvalidContext);
    }
    authority.authorize_empty(request)?;
    // A prior selected allocation is not permission to create another.
    // The allocator also rejects duplicate classified owners.
    if pool.encrypted_allocation(owner(binding,request)).is_ok(){return Err(Error::Authentication);}
    pool.create_encrypted(owner(binding,request),request.physical_blocks,guarantee,floor)
        .map_err(|_|Error::Authentication)
}

/// Read-only inspection after an uncertain allocation publication.
/// Failure never authorizes allocating, deleting, or reinitializing.
pub fn inspect_catalog_genesis_reservation<P:EncryptedPool>(pool:&P,request:GenesisRequest,
    guarantee:u64,floor:u64,plan:&CatalogGenesisPlan,authorized:[u8;32])
    ->Result<EncryptedAllocation,Error>{
    let binding=pool.selector().map_err(|_|Error::Authentication)?.binding();
    if authorized!=genesis_reservation_commitment(binding,request,guarantee,floor,plan)?{
        return Err(Error::Authentication);
    }
    let a=pool.encrypted_allocation(owner(binding,request)).map_err(|_|Error::Authentication)?;
    if a.pool!=binding || a.owner!=owner(binding,request) || a.birth==0 || a.volume==0 ||
        a.blocks!=request.physical_blocks || a.guarantee!=guarantee || a.floor!=floor ||
        pool.encrypted_role(a).map_err(|_|Error::Authentication)?!=soso_storage_pool::EncryptedRole::Unclassified{
        return Err(Error::Authentication);
    }
    Ok(a)
}

/// Bind the selected allocation incarnation as well as the exact
/// ciphertext plan to an independent authorization for root genesis.
pub fn catalog_genesis_commitment(request:GenesisRequest,allocation:EncryptedAllocation,
    plan:&CatalogGenesisPlan)->Result<[u8;32],Error>{
    if allocation.owner!=owner(allocation.pool,request) || allocation.birth==0 ||
        allocation.volume==0 || allocation.blocks!=request.physical_blocks{
        return Err(Error::Authentication);
    }
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();h.update(b"soso catalog genesis allocation v1\0");
    h.update(genesis_reservation_commitment(allocation.pool,request,allocation.guarantee,
        allocation.floor,plan)?);
    h.update(allocation.owner);h.update(allocation.birth.to_le_bytes());
    h.update(allocation.volume.to_le_bytes());Ok(h.finalize().into())
}

/// Recover a prepared genesis on an exact, independently authorized
/// allocation incarnation. The caller must persist the allocation and
/// plan commitments outside the target, under the exclusive pool lease.
/// No automatic allocation, reclamation, mount or relocation selection.
pub fn resume_catalog<P:EncryptedPool,A:GenesisAuthority>(
    pool:&mut P,authority:&mut A,key:&DataKey,request:GenesisRequest,
    allocation:EncryptedAllocation,plan:&mut CatalogGenesisPlan,authorized:[u8;32],
    permissions:layout::InodePermissions)->Result<RootPin,Error>{
    let binding=pool.selector().map_err(|_|Error::Authentication)?.binding();
    if allocation.pool!=binding || allocation.owner!=owner(binding,request) ||
        allocation.blocks!=request.physical_blocks || allocation.guarantee<allocation.floor ||
        allocation.guarantee>allocation.blocks ||
        pool.encrypted_allocation(allocation.owner).map_err(|_|Error::Authentication)?!=allocation ||
        pool.encrypted_role(allocation).map_err(|_|Error::Authentication)?!=soso_storage_pool::EncryptedRole::Unclassified{
        return Err(Error::Authentication);
    }
    if authorized!=catalog_genesis_commitment(request,allocation,plan)?{
        return Err(Error::Authentication);
    }
    let plan_pin=plan.commitment()?;
    let geometry=validate_floor(request,allocation.floor)?;
    let mut device=pool.borrow_encrypted(allocation).map_err(|_|Error::Authentication)?;
    let mut root=PooledAuthority{root:authority,request,allocation};
    plan.resume(&mut device,&mut root,key,request,geometry.slots(),permissions,plan_pin)
}

/// Obtain the exact independently authenticated volume incarnation and
/// its capacity wrapper together. Caller keeps both exclusive borrows,
/// attaches Storage, and verifies its graph/key before using any data.
pub fn attach<'p,'r,P:EncryptedPool,A:RootAuthority>(
    pool:&'p mut P,authority:&'r mut A,request:GenesisRequest)
    ->Result<(P::Device<'p>,PooledAuthority<'r,A>),Error>{
    let pin=authority.current()?;
    if pin.device!=request.device || pin.binding!=request.binding ||
        pin.key_epoch!=request.key_epoch || pin.generation==0{return Err(Error::Authentication);}
    let binding=pool.selector().map_err(|_|Error::Authentication)?.binding();
    let allocation=pool.encrypted_allocation(owner(binding,request)).map_err(|_|Error::Authentication)?;
    attach_allocation(pool,authority,request,allocation,pin)
}
/// Only a verified placement-specific entrypoint may supply an
/// allocation. Migrating owners deliberately differ from fresh owners.
fn attach_allocation<'p,'r,P:EncryptedPool,A:RootAuthority>(
    pool:&'p mut P,authority:&'r mut A,request:GenesisRequest,allocation:EncryptedAllocation,pin:RootPin)
    ->Result<(P::Device<'p>,PooledAuthority<'r,A>),Error>{
    if pool.encrypted_role(allocation).map_err(|_|Error::Authentication)?!=soso_storage_pool::EncryptedRole::Unclassified ||
        allocation.blocks!=request.physical_blocks || authority.current()?!=pin ||
        pool.selector().map_err(|_|Error::Authentication)?.binding()!=allocation.pool{
        return Err(Error::Authentication);
    }
    let geometry=validate_floor(request,allocation.floor)?;
    let mut device=pool.borrow_encrypted(allocation).map_err(|_|Error::Authentication)?;
    let mut root=PooledAuthority{root:authority,request,allocation};
    {
        let storage=Storage::attach_current(&mut device,&mut root)?;
        if storage.geometry()!=geometry || storage.active_pin!=pin{return Err(Error::Authentication);}
    }
    Ok((device,root))
}
