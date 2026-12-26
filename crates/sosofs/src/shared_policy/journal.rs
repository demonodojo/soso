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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{permissions::SharedVolumeLimits,shared_policy::SharedVolumePolicyEntry};
    use soso_update_core::sha256;

    const ID:[u8;16]=[7;16];
    fn policy(rev:u64)->SharedVolumePolicy {
        SharedVolumePolicy::new(ID,rev,alloc::vec![SharedVolumePolicyEntry{
            root_inode:2,owner_uid:1000,limits:SharedVolumeLimits{
                logical_bytes:rev,data_blocks:1,metadata_items:8,
            },
        }]).unwrap()
    }

    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    enum Cut { None, TornWrite, BeforeFlush, AfterFlush, BeforeAnchor, AfterAnchor, BadReadback }

    struct Disk {
        anchor:PolicyAnchor,
        stable:[Vec<u8>;2],
        pending:Option<(u8,Vec<u8>)>,
        cut:Cut,
    }
    impl Disk {
        fn new()->Self {
            let bytes=policy(1).encode().unwrap();
            Self{anchor:PolicyAnchor{volume_id:ID,revision:1,slot:0,digest:sha256(&bytes)},
                stable:[bytes,Vec::new()],pending:None,cut:Cut::None}
        }
        fn reboot(&mut self) {
            self.pending=None;
            self.cut=Cut::None;
        }
    }
    impl PolicyJournal for Disk {
        fn read_anchor(&mut self)->Result<PolicyAnchor,FsError>{Ok(self.anchor)}
        fn read_slot(&mut self,slot:u8,out:&mut [u8])->Result<usize,FsError>{
            let bytes=&self.stable[usize::from(slot)];
            if bytes.len()>out.len(){return Err(FsError::Corrupt);}
            out[..bytes.len()].copy_from_slice(bytes);
            if self.cut==Cut::BadReadback && slot!=self.anchor.slot && !bytes.is_empty(){
                out[0]^=1;
            }
            Ok(bytes.len())
        }
        fn write_slot(&mut self,slot:u8,bytes:&[u8])->Result<(),FsError>{
            assert_ne!(slot,self.anchor.slot);
            if self.cut==Cut::TornWrite {
                self.stable[usize::from(slot)]=bytes[..bytes.len()/2].to_vec();
                return Err(FsError::Io);
            }
            self.pending=Some((slot,bytes.to_vec()));
            Ok(())
        }
        fn flush_slots(&mut self)->Result<(),FsError>{
            if self.cut==Cut::BeforeFlush {return Err(FsError::Io);}
            if let Some((slot,bytes))=self.pending.take(){self.stable[usize::from(slot)]=bytes;}
            if self.cut==Cut::AfterFlush {return Err(FsError::Io);}
            Ok(())
        }
        fn compare_exchange_anchor(&mut self,old:PolicyAnchor,new:PolicyAnchor)->Result<(),FsError>{
            if self.cut==Cut::BeforeAnchor {return Err(FsError::Io);}
            if self.anchor!=old || old.revision.checked_add(1)!=Some(new.revision)
                || old.slot==new.slot || old.volume_id!=new.volume_id {
                return Err(FsError::Corrupt);
            }
            assert_eq!(sha256(&self.stable[usize::from(new.slot)]),new.digest);
            self.anchor=new;
            if self.cut==Cut::AfterAnchor {return Err(FsError::Io);}
            Ok(())
        }
        fn sha256(&self,bytes:&[u8])->[u8;32]{sha256(bytes)}
    }

    #[test]
    fn journal_cut_recovers_only_the_authorized_revision() {
        for cut in [Cut::TornWrite,Cut::BeforeFlush,Cut::AfterFlush,Cut::BeforeAnchor,
                    Cut::AfterAnchor,Cut::BadReadback] {
            let mut disk=Disk::new();
            let original=disk.stable[0].clone();
            disk.cut=cut;
            assert!(publish(&mut disk,ID,1,&policy(2),|_|Ok(())).is_err());
            assert_eq!(disk.stable[0],original);
            disk.reboot();
            let revision=if cut==Cut::AfterAnchor {2} else {1};
            let (anchor,restored)=recover(&mut disk,ID).unwrap();
            assert_eq!(anchor.revision,revision);
            assert_eq!(restored,policy(revision));
            // Recovery, not the failed call's return value, determines
            // which revision may be used for the next update.
            publish(&mut disk,ID,revision,&policy(revision+1),|_|Ok(())).unwrap();
            assert_eq!(recover(&mut disk,ID).unwrap().1,policy(revision+1));
        }
    }

    #[test]
    fn journal_never_falls_back_or_accepts_unanchored_revision() {
        let mut disk=Disk::new();
        disk.stable[1]=policy(99).encode().unwrap();
        assert_eq!(recover(&mut disk,ID).unwrap().1,policy(1));
        publish(&mut disk,ID,1,&policy(2),|_|Ok(())).unwrap();
        // Substitute a valid CRC and matching revision, but different
        // contents. Only the authenticated SHA-256 anchor is authoritative.
        let mut substitute=policy(2);
        substitute.entries[0].limits.logical_bytes=99;
        disk.stable[1]=substitute.encode().unwrap();
        assert_eq!(recover(&mut disk,ID),Err(FsError::Corrupt));
        // Even a perfectly valid old slot must not be used.
        assert_eq!(disk.stable[0],policy(1).encode().unwrap());
        disk.stable[1].clear();
        assert_eq!(recover(&mut disk,ID),Err(FsError::Corrupt));
    }

    #[test]
    fn journal_rejects_stale_wrong_device_and_invalid_candidate_without_writes() {
        let mut disk=Disk::new();
        let initial=disk.anchor;
        let original=disk.stable.clone();
        assert_eq!(publish(&mut disk,ID,0,&policy(2),|_|Ok(())),Err(FsError::Corrupt));
        assert_eq!(publish(&mut disk,ID,1,&policy(3),|_|Ok(())),Err(FsError::Corrupt));
        assert_eq!(publish(&mut disk,[8;16],1,&policy(2),|_|Ok(())),Err(FsError::Corrupt));
        assert_eq!(publish(&mut disk,ID,1,&policy(2),|_|Err(FsError::NoSpace)),Err(FsError::NoSpace));
        assert_eq!(disk.anchor,initial);
        assert_eq!(disk.stable,original);
        assert!(disk.pending.is_none());
        let next=publish(&mut disk,ID,1,&policy(2),|_|Ok(())).unwrap();
        assert_eq!(next.slot,1);
        assert_eq!(publish(&mut disk,ID,1,&policy(2),|_|Ok(())),Err(FsError::Corrupt));
        let next=publish(&mut disk,ID,2,&policy(3),|_|Ok(())).unwrap();
        assert_eq!(next.slot,0);
        assert_eq!(recover(&mut disk,ID).unwrap().1,policy(3));
    }
}
