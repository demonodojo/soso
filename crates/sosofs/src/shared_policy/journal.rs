//! Two-slot publication protocol for the external shared quota registry.
//! The durable authority is a separate, authenticated, rollback-resistant
//! anchor. The slots are untrusted bytes. Neither a CRC nor a larger revision
//! in an unanchored slot authorizes it. This module supplies the protocol,
//! not a physical storage backend or a TPM implementation.
use alloc::vec::Vec;
use crate::FsError;
use super::{SharedVolumePolicy, HEADER, ENTRY, MAX_SHARED_POLICY_ENTRIES};

const MAX_BYTES:usize=HEADER+ENTRY*MAX_SHARED_POLICY_ENTRIES+4;

pub mod authority;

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

/// Trusted authority kept separately from the two untrusted data slots.
/// Implementations must authenticate reads and make CAS atomic, durable
/// and rollback-resistant. An ordinary file on the same rollbackable disk
/// is insufficient for this contract.
pub trait PolicyAuthority {
    fn read_anchor(&mut self)->Result<PolicyAnchor,FsError>;
    fn compare_exchange_anchor(&mut self,old:PolicyAnchor,new:PolicyAnchor)->Result<(),FsError>;
    fn sha256(&self,bytes:&[u8])->[u8;32];
}

pub const SLOT_BLOCKS:u64=MAX_BYTES.div_ceil(block_dev::BLOCK_SIZE) as u64;
pub const JOURNAL_BLOCKS:u64=2*SLOT_BLOCKS;

/// Fixed-size external journal region; never use the SosoFS root device.
/// A trusted caller supplies an exclusively reserved, non-overlapping
/// block-device slice of exactly JOURNAL_BLOCKS blocks and a real authority.
/// No allocation, partition edits or implicit formatting are performed.
pub struct BlockPolicyJournal<'a,D,A> {
    device:&'a mut D,
    authority:&'a mut A,
}

impl<'a,D:block_dev::BlockDevice,A:PolicyAuthority> BlockPolicyJournal<'a,D,A> {
    pub fn new(device:&'a mut D,authority:&'a mut A)->Result<Self,FsError> {
        if device.block_count()!=JOURNAL_BLOCKS {return Err(FsError::Corrupt);}
        Ok(Self{device,authority})
    }
}
impl<D:block_dev::BlockDevice,A:PolicyAuthority> PolicyJournal for BlockPolicyJournal<'_,D,A> {
    fn read_anchor(&mut self)->Result<PolicyAnchor,FsError>{self.authority.read_anchor()}
    fn read_slot(&mut self,slot:u8,out:&mut [u8])->Result<usize,FsError>{
        use block_dev::BLOCK_SIZE;
        if slot>1 || out.len()<MAX_BYTES {return Err(FsError::Corrupt);}
        let start=u64::from(slot)*SLOT_BLOCKS;
        let mut block=[0;BLOCK_SIZE];
        let mut len=0;
        // Never "verify" a newly staged write by reading a stale RAM cache.
        self.device.invalidate_all();
        for i in 0..SLOT_BLOCKS {
            self.device.read_block(start+i,&mut block).map_err(|_|FsError::Io)?;
            if i==0 {
                let count=u32::from_le_bytes(block[32..36].try_into().unwrap()) as usize;
                if count>MAX_SHARED_POLICY_ENTRIES {return Err(FsError::Corrupt);}
                len=HEADER+count*ENTRY+4;
            }
            let offset=i as usize*BLOCK_SIZE;
            let used=len.saturating_sub(offset).min(BLOCK_SIZE);
            if used!=0 {out[offset..offset+used].copy_from_slice(&block[..used]);}
            if block[used..].iter().any(|&v|v!=0){return Err(FsError::Corrupt);}
        }
        Ok(len)
    }
    fn write_slot(&mut self,slot:u8,bytes:&[u8])->Result<(),FsError>{
        use block_dev::BLOCK_SIZE;
        if slot>1 || bytes.len()<HEADER+4 || bytes.len()>MAX_BYTES ||
            self.authority.read_anchor()?.slot==slot {
            return Err(FsError::Corrupt);
        }
        let start=u64::from(slot)*SLOT_BLOCKS;
        let mut block=[0;BLOCK_SIZE];
        for i in 0..SLOT_BLOCKS {
            block.fill(0);
            let offset=i as usize*BLOCK_SIZE;
            let used=bytes.len().saturating_sub(offset).min(BLOCK_SIZE);
            if used!=0 {block[..used].copy_from_slice(&bytes[offset..offset+used]);}
            self.device.write_block(start+i,&block).map_err(|_|FsError::Io)?;
        }
        Ok(())
    }
    fn flush_slots(&mut self)->Result<(),FsError>{self.device.flush().map_err(|_|FsError::Io)}
    fn compare_exchange_anchor(&mut self,old:PolicyAnchor,new:PolicyAnchor)->Result<(),FsError>{
        self.authority.compare_exchange_anchor(old,new)
    }
    fn sha256(&self,bytes:&[u8])->[u8;32]{self.authority.sha256(bytes)}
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

fn successor_for(store:&impl PolicyJournal,old:PolicyAnchor,next:&SharedVolumePolicy)
    ->Result<(PolicyAnchor,Vec<u8>),FsError> {
    if next.volume_id!=old.volume_id || old.revision.checked_add(1)!=Some(next.revision) {
        return Err(FsError::Corrupt);
    }
    let bytes=next.encode()?;
    let new=PolicyAnchor{volume_id:old.volume_id,revision:next.revision,
        slot:1-old.slot,digest:store.sha256(&bytes)};
    Ok((new,bytes))
}

/// Plan the exact canonical successor for external signing, without
/// writing a slot or the authority. Publication later revalidates the
/// current revision and filesystem; a plan is not a reservation.
pub fn prepare_successor(store:&mut impl PolicyJournal,expected_volume:[u8;16],
    expected_revision:u64,next:&SharedVolumePolicy)->Result<PolicyAnchor,FsError> {
    let (old,_)=recover(store,expected_volume)?;
    if old.revision!=expected_revision {return Err(FsError::Corrupt);}
    successor_for(store,old,next).map(|(anchor,_)|anchor)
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
    if old.revision!=expected_revision {return Err(FsError::Corrupt);}
    let (new,bytes)=successor_for(store,old,next)?;
    validate(next)?;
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

    // The test authority models an independent atomic store. It is not
    // a production TPM or authenticated durable backend.
    struct AnchorOnly(PolicyAnchor);
    impl PolicyAuthority for AnchorOnly {
        fn read_anchor(&mut self)->Result<PolicyAnchor,FsError>{Ok(self.0)}
        fn compare_exchange_anchor(&mut self,old:PolicyAnchor,new:PolicyAnchor)->Result<(),FsError>{
            if self.0!=old || old.revision.checked_add(1)!=Some(new.revision)
                || old.slot==new.slot || old.volume_id!=new.volume_id {
                return Err(FsError::Corrupt);
            }
            self.0=new;
            Ok(())
        }
        fn sha256(&self,bytes:&[u8])->[u8;32]{sha256(bytes)}
    }

    #[test]
    fn block_journal_roundtrip_bounds_and_padding() {
        use block_dev::{MemBlockDevice,BLOCK_SIZE};
        let initial=policy(1).encode().unwrap();
        let mut authority=AnchorOnly(PolicyAnchor{volume_id:ID,revision:1,slot:0,digest:sha256(&initial)});
        let mut device=MemBlockDevice::new(JOURNAL_BLOCKS);
        device.data_mut()[..initial.len()].copy_from_slice(&initial);
        assert!(BlockPolicyJournal::new(&mut MemBlockDevice::new(JOURNAL_BLOCKS-1),&mut authority).is_err());
        let next=SharedVolumePolicy::new(ID,2,(2..2+MAX_SHARED_POLICY_ENTRIES as u64)
            .map(|ino|SharedVolumePolicyEntry{root_inode:ino,owner_uid:1000,limits:SharedVolumeLimits{
                logical_bytes:1,data_blocks:1,metadata_items:8,
            }}).collect()).unwrap();
        {
            let mut store=BlockPolicyJournal::new(&mut device,&mut authority).unwrap();
            assert_eq!(recover(&mut store,ID).unwrap().1,policy(1));
            assert_eq!(store.write_slot(0,&initial),Err(FsError::Corrupt));
            publish(&mut store,ID,1,&next,|_|Ok(())).unwrap();
            assert_eq!(recover(&mut store,ID).unwrap().1,next);
        }
        let start=SLOT_BLOCKS as usize*BLOCK_SIZE;
        assert_eq!(&device.data()[..initial.len()],initial.as_slice());
        let bytes=next.encode().unwrap();
        assert_eq!(&device.data()[start..start+bytes.len()],bytes.as_slice());
        assert!(device.data()[start+bytes.len()..].iter().all(|&b|b==0));
        device.data_mut()[start+bytes.len()]=1;
        let mut store=BlockPolicyJournal::new(&mut device,&mut authority).unwrap();
        assert_eq!(recover(&mut store,ID),Err(FsError::Corrupt));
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
        let planned=prepare_successor(&mut disk,ID,1,&policy(2)).unwrap();
        assert_eq!(disk.anchor,initial);
        assert_eq!(disk.stable,original);
        assert!(disk.pending.is_none());
        let next=publish(&mut disk,ID,1,&policy(2),|_|Ok(())).unwrap();
        assert_eq!(next,planned);
        assert_eq!(next.slot,1);
        assert_eq!(publish(&mut disk,ID,1,&policy(2),|_|Ok(())),Err(FsError::Corrupt));
        let next=publish(&mut disk,ID,2,&policy(3),|_|Ok(())).unwrap();
        assert_eq!(next.slot,0);
        assert_eq!(recover(&mut disk,ID).unwrap().1,policy(3));
    }
}
