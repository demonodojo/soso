//! Root-authenticated encrypted catalog on the common pool allocator.
//! The caller retains independent root authority, key custody and device
//! leases. An allocation is not permission to initialize or mount a
//! catalog. Never recycle it automatically after a partial genesis.
use super::*;
use soso_storage_pool::commit::{DataIo,authenticated::{AuthenticatedSession,MapAuthority,
    encrypted::{EncryptedAllocation,EncryptedDevice}}};

fn owner(pool:[u8;32],request:GenesisRequest)->[u8;32]{
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso pooled encrypted catalog v1\0");h.update(pool);
    h.update(request.device);h.update(request.binding);h.update(request.key_epoch.to_le_bytes());
    h.finalize().into()
}

/// Explicit provisioning. Reserve actual requested physical guarantee,
/// then initialize through the existing independent GenesisAuthority.
/// A failed or ambiguous genesis leaves the allocation intact, requiring
/// a separately authorized recovery; this function never retries it.
pub fn provision<D:DataIo,M:MapAuthority,A:GenesisAuthority>(
    pool:&mut AuthenticatedSession<D,M>,authority:&mut A,key:&DataKey,
    request:GenesisRequest,guarantee:u64,permissions:layout::InodePermissions)
    ->Result<(EncryptedAllocation,RootPin),Error>{
    let geometry=Geometry::with_layout(request.physical_blocks,request.layout)?;
    authority.authorize_empty(request)?;
    let floor=authority.genesis_floor(request)?;
    if guarantee<floor || guarantee>request.physical_blocks{return Err(Error::InvalidContext);}
    let binding=pool.pin().map_err(|_|Error::Authentication)?.binding;
    let allocation=pool.create_encrypted(owner(binding,request),request.physical_blocks,guarantee)
        .map_err(|_|Error::Authentication)?;
    let mut device=pool.borrow_encrypted(allocation).map_err(|_|Error::Authentication)?;
    let pin=provision_empty_catalog(&mut device,authority,key,request,geometry.slots(),permissions)?;
    Ok((allocation,pin))
}

/// Obtain the exact independently authenticated volume incarnation.
/// Verify the existing root and encrypted geometry before exposing the
/// block view to the trusted encrypted storage layer. The caller must
/// still use Storage::attach_current and verify its graph/key.
pub fn attach<'p,D:DataIo,M:MapAuthority,A:RootAuthority>(
    pool:&'p mut AuthenticatedSession<D,M>,authority:&mut A,request:GenesisRequest)
    ->Result<EncryptedDevice<'p,D,M>,Error>{
    let pin=authority.current()?;
    if pin.device!=request.device || pin.binding!=request.binding ||
        pin.key_epoch!=request.key_epoch || pin.generation==0{return Err(Error::Authentication);}
    let binding=pool.pin().map_err(|_|Error::Authentication)?.binding;
    let allocation=pool.encrypted_allocation(owner(binding,request)).map_err(|_|Error::Authentication)?;
    if allocation.blocks!=request.physical_blocks{return Err(Error::Authentication);}
    let mut device=pool.borrow_encrypted(allocation).map_err(|_|Error::Authentication)?;
    {
        let storage=Storage::attach_current(&mut device,authority)?;
        if storage.geometry()!=Geometry::with_layout(request.physical_blocks,request.layout)? ||
            storage.active_pin!=pin{return Err(Error::Authentication);}
    }
    Ok(device)
}
