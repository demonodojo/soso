//! Two-slot publication protocol for the external shared quota registry.
//! The durable authority is a separate, authenticated, rollback-resistant
//! anchor. The slots are untrusted bytes. Neither a CRC nor a larger revision
//! in an unanchored slot authorizes it. This module supplies the protocol,
//! not a physical storage backend or a TPM implementation.
use alloc::vec::Vec;
use crate::FsError;
use super::{SharedVolumePolicy, HEADER, ENTRY, MAX_SHARED_POLICY_ENTRIES};

const MAX_BYTES:usize=HEADER+ENTRY*MAX_SHARED_POLICY_ENTRIES+4;

/// This record must be authenticated and atomically persisted by the trusted
/// authority. Digest is SHA-256 of the entire canonical registry, including CRC.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct PolicyAnchor {
    pub volume_id:[u8;16],
    pub revision:u64,
    pub slot:u8,
    pub digest:[u8;32],
}

/// The caller must exclusively lock both slots, the authority and the target
/// filesystem throughout publication, and fence writers until they reload the
/// selected policy. All methods must report errors, never silently fall back.
/// compare_exchange_anchor must be durable, atomic and monotonic; an error
/// may mean publication happened, so recovery must read the authority again.
pub trait PolicyJournal {
    fn read_anchor(&mut self)->Result<PolicyAnchor,FsError>;
    /// Read exactly the slot's recorded bytes, returning their length.
    /// Oversized, missing or truncated records must never be treated as valid.
    fn read_slot(&mut self,slot:u8,out:&mut [u8])->Result<usize,FsError>;
    fn write_slot(&mut self,slot:u8,bytes:&[u8])->Result<(),FsError>;
    fn flush_slots(&mut self)->Result<(),FsError>;
    fn compare_exchange_anchor(&mut self,old:PolicyAnchor,new:PolicyAnchor)->Result<(),FsError>;
    /// Must be a trusted SHA-256 implementation (not CRC or user code).
    /// Injection avoids linking a second hash implementation into BIOS builds.
    fn sha256(&self,bytes:&[u8])->[u8;32];
}

fn read_record(store:&mut impl PolicyJournal,slot:u8)->Result<Vec<u8>,FsError> {
    if slot>1 {return Err(FsError::Corrupt);}
    let mut bytes=Vec::new();
    bytes.try_reserve_exact(MAX_BYTES).map_err(|_|FsError::NoSpace)?;
    bytes.resize(MAX_BYTES,0);
    let len=store.read_slot(slot,&mut bytes)?;
    if len>MAX_BYTES {return Err(FsError::Corrupt);}
    bytes.truncate(len);
    Ok(bytes)
}

/// Recover only the revision selected by the trusted authority. A missing,
/// damaged or substituted active slot is fatal even if the other slot is valid.
pub fn recover(store:&mut impl PolicyJournal,expected_volume:[u8;16])
    ->Result<(PolicyAnchor,SharedVolumePolicy),FsError> {
    let anchor=store.read_anchor()?;
    if anchor.volume_id!=expected_volume || anchor.revision==0 || anchor.slot>1 {
        return Err(FsError::Corrupt);
    }
    let bytes=read_record(store,anchor.slot)?;
    if store.sha256(&bytes)!=anchor.digest {return Err(FsError::Corrupt);}
    let policy=SharedVolumePolicy::decode(&bytes,expected_volume,anchor.revision)?;
    Ok((anchor,policy))
}

/// Stage the next revision in the inactive slot, flush and verify it, then
/// publish via the independent authority. No writes to the active slot.
/// The validation callback must check candidate ownership, root identity,
/// alias isolation and existing usage against the locked target filesystem.
/// Initial provisioning and removal of the quota feature require a separate
/// trusted maintenance procedure; this function never manufactures an anchor.
pub fn publish(store:&mut impl PolicyJournal,expected_volume:[u8;16],
    expected_revision:u64,next:&SharedVolumePolicy,
    validate:impl FnOnce(&SharedVolumePolicy)->Result<(),FsError>)
    ->Result<PolicyAnchor,FsError> {
    let (old,_)=recover(store,expected_volume)?;
    if old.revision!=expected_revision ||
        next.volume_id!=expected_volume ||
        old.revision.checked_add(1)!=Some(next.revision) {
        return Err(FsError::Corrupt);
    }
    validate(next)?;
    let bytes=next.encode()?;
    let new=PolicyAnchor{volume_id:expected_volume,revision:next.revision,
        slot:1-old.slot,digest:store.sha256(&bytes)};
    store.write_slot(new.slot,&bytes)?;
    store.flush_slots()?;
    let readback=read_record(store,new.slot)?;
    if readback!=bytes || store.sha256(&readback)!=new.digest {
        return Err(FsError::Corrupt);
    }
    store.compare_exchange_anchor(old,new)?;
    // The authority is the only commit point, not the slot flush.
    let (confirmed,policy)=recover(store,expected_volume)?;
    if confirmed!=new || &policy!=next {return Err(FsError::Corrupt);}
    Ok(new)
}
