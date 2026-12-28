//! Two-slot publication protocol for the external shared quota registry.
//! The durable authority is a separate, authenticated, rollback-resistant
//! anchor. The slots are untrusted bytes. Neither a CRC nor a larger revision
//! in an unanchored slot authorizes it. This module supplies the protocol,
//! not a physical storage backend or a TPM implementation.
use alloc::vec::Vec;
use crate::FsError;
use super::{SharedVolumePolicy, HEADER, ENTRY, DEFAULT_SHARED_POLICY_ENTRIES, encoded_len};

const DEFAULT_BYTES:usize=HEADER+ENTRY*DEFAULT_SHARED_POLICY_ENTRIES+4;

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
    /// Capacity is provisioned by trusted setup, never supplied by a
    /// serialized header. The default retains legacy journal adapters.
    fn capacity_bytes(&self)->usize{DEFAULT_BYTES}
    fn read_slot_record(&mut self,slot:u8)->Result<Vec<u8>,FsError>{
        let capacity=self.capacity_bytes();
        let mut bytes=Vec::new();
        bytes.try_reserve_exact(capacity).map_err(|_|FsError::NoSpace)?;
        bytes.resize(capacity,0);
        let len=self.read_slot(slot,&mut bytes)?;
        if len>capacity{return Err(FsError::Corrupt);}
        bytes.truncate(len);
        Ok(bytes)
    }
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

pub const SLOT_BLOCKS:u64=DEFAULT_BYTES.div_ceil(block_dev::BLOCK_SIZE) as u64;
pub const JOURNAL_BLOCKS:u64=2*SLOT_BLOCKS;

/// Size a fresh journal region for the requested entry capacity.
/// Resize of an existing journal requires a separately authenticated
/// migration because slot locations depend on the provisioned geometry.
pub fn journal_blocks_for_entries(count:usize)->Result<u64,FsError>{
    let bytes=encoded_len(count)?;
    u64::try_from(bytes.div_ceil(block_dev::BLOCK_SIZE))
        .map_err(|_|FsError::NoSpace)?
        .checked_mul(2).ok_or(FsError::NoSpace)
}

/// Two equally sized slots in a provisioned external journal region.
/// Never use the SosoFS root device. A trusted caller supplies a
/// non-overlapping slice, sized for its expected quota policy, and a
/// real independent authority. Its geometry must remain stable.
/// No allocation, partition edits or implicit formatting are performed.
pub struct BlockPolicyJournal<'a,D,A> {
    device:&'a mut D,
    authority:&'a mut A,
    slot_blocks:u64,
    capacity:usize,
}

impl<'a,D:block_dev::BlockDevice,A:PolicyAuthority> BlockPolicyJournal<'a,D,A> {
    pub fn new(device:&'a mut D,authority:&'a mut A)->Result<Self,FsError> {
        let blocks=device.block_count();
        if blocks<2 || blocks%2!=0{return Err(FsError::Corrupt);}
        let slot_blocks=blocks/2;
        let capacity=usize::try_from(slot_blocks).ok()
            .and_then(|n|n.checked_mul(block_dev::BLOCK_SIZE)).ok_or(FsError::NoSpace)?;
        Ok(Self{device,authority,slot_blocks,capacity})
    }
}
impl<D:block_dev::BlockDevice,A:PolicyAuthority> BlockPolicyJournal<'_,D,A>{
    /// Plan the unchanged quota policy at the next revision for external
    /// signing. Target capacity is from trusted provisioning.
    pub fn prepare_relocation(&mut self,volume:[u8;16],expected_revision:u64,
        target_blocks:u64)->Result<PolicyAnchor,FsError>{
        let (old,mut policy)=recover(self,volume)?;
        if old.revision!=expected_revision || target_blocks<=self.device.block_count()
            || target_blocks%2!=0{return Err(FsError::Corrupt);}
        let capacity=usize::try_from(target_blocks/2).ok()
            .and_then(|n|n.checked_mul(block_dev::BLOCK_SIZE)).ok_or(FsError::NoSpace)?;
        policy.revision=old.revision.checked_add(1).ok_or(FsError::Corrupt)?;
        let bytes=policy.encode()?;
        if bytes.len()>capacity{return Err(FsError::NoSpace);}
        Ok(PolicyAnchor{volume_id:volume,revision:policy.revision,
            slot:1-old.slot,digest:self.sha256(&bytes)})
    }

    /// Relocate without changing any quotas. Target must be independently
    /// reserved and disjoint from source, volume and authority storage.
    /// The caller holds all leases, has authorized the exact successor
    /// (including signatures required by its authority), and fences
    /// all writers. Keep both regions until the authority selects the
    /// successor. Unlike the capacity ledger, PolicyAnchor commits
    /// content, NOT physical location; setup must retain the trusted
    /// mapping of the active region and its geometry.
    pub fn relocate<T:block_dev::BlockDevice>(&mut self,target:&mut T,
        volume:[u8;16],expected_revision:u64,authorized:PolicyAnchor)
        ->Result<PolicyAnchor,FsError>{
        let planned=self.prepare_relocation(volume,expected_revision,target.block_count())?;
        if planned!=authorized{return Err(FsError::Corrupt);}
        let (old,mut policy)=recover(self,volume)?;
        if old.revision!=expected_revision{return Err(FsError::Corrupt);}
        policy.revision=planned.revision;
        let bytes=policy.encode()?;
        if self.sha256(&bytes)!=planned.digest{return Err(FsError::Corrupt);}
        let mut destination=BlockPolicyJournal::new(target,&mut *self.authority)?;
        if destination.read_anchor()?!=old{return Err(FsError::Corrupt);}
        destination.write_slot(planned.slot,&bytes)?;
        destination.flush_slots()?;
        if read_record(&mut destination,planned.slot)?!=bytes{return Err(FsError::Corrupt);}
        destination.compare_exchange_anchor(old,planned)?;
        let (confirmed,actual)=recover(&mut destination,volume)?;
        if confirmed!=planned || actual!=policy{return Err(FsError::Corrupt);}
        Ok(confirmed)
    }
}

impl<D:block_dev::BlockDevice,A:PolicyAuthority> PolicyJournal for BlockPolicyJournal<'_,D,A> {
    fn read_anchor(&mut self)->Result<PolicyAnchor,FsError>{self.authority.read_anchor()}
    fn capacity_bytes(&self)->usize{self.capacity}
    fn read_slot(&mut self,slot:u8,out:&mut [u8])->Result<usize,FsError>{
        let bytes=self.read_slot_record(slot)?;
        if bytes.len()>out.len(){return Err(FsError::NoSpace);}
        out[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }
    fn read_slot_record(&mut self,slot:u8)->Result<Vec<u8>,FsError>{
        use block_dev::BLOCK_SIZE;
        if slot>1 || self.device.block_count()!=2*self.slot_blocks{return Err(FsError::Corrupt);}
        let start=u64::from(slot)*self.slot_blocks;
        let mut block=[0;BLOCK_SIZE];
        self.device.invalidate_all();
        self.device.read_block(start,&mut block).map_err(|_|FsError::Io)?;
        let count=u32::from_le_bytes(block[32..36].try_into().unwrap()) as usize;
        let len=encoded_len(count).map_err(|_|FsError::Corrupt)?;
        if len>self.capacity{return Err(FsError::Corrupt);}
        let mut out=Vec::new();
        out.try_reserve_exact(len).map_err(|_|FsError::NoSpace)?;
        for i in 0..self.slot_blocks{
            if i!=0{self.device.read_block(start+i,&mut block).map_err(|_|FsError::Io)?;}
            let used=len.saturating_sub(i as usize*BLOCK_SIZE).min(BLOCK_SIZE);
            out.extend_from_slice(&block[..used]);
            if block[used..].iter().any(|&v|v!=0){return Err(FsError::Corrupt);}
        }
        Ok(out)
    }
    fn write_slot(&mut self,slot:u8,bytes:&[u8])->Result<(),FsError>{
        use block_dev::BLOCK_SIZE;
        if slot>1 || bytes.len()<HEADER+4 ||
            self.device.block_count()!=2*self.slot_blocks ||
            self.authority.read_anchor()?.slot==slot{return Err(FsError::Corrupt);}
        if bytes.len()>self.capacity{return Err(FsError::NoSpace);}
        let start=u64::from(slot)*self.slot_blocks;
        let mut block=[0;BLOCK_SIZE];
        for i in 0..self.slot_blocks{
            block.fill(0);
            let offset=i as usize*BLOCK_SIZE;
            let used=bytes.len().saturating_sub(offset).min(BLOCK_SIZE);
            if used!=0{block[..used].copy_from_slice(&bytes[offset..offset+used]);}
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

fn read_record(store:&mut impl PolicyJournal,slot:u8)->Result<Vec<u8>,FsError>{
    if slot>1{return Err(FsError::Corrupt);}
    let bytes=store.read_slot_record(slot)?;
    if bytes.len()>store.capacity_bytes(){return Err(FsError::Corrupt);}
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
    if bytes.len()>store.capacity_bytes(){return Err(FsError::NoSpace);}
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
        let next=SharedVolumePolicy::new(ID,2,(2..2+DEFAULT_SHARED_POLICY_ENTRIES as u64)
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
    fn provisioned_journal_accepts_more_than_default_entries_and_checks_capacity(){
        use block_dev::MemBlockDevice;
        let initial=policy(1).encode().unwrap();
        let mut authority=AnchorOnly(PolicyAnchor{volume_id:ID,revision:1,slot:0,digest:sha256(&initial)});
        let count=600usize;
        let next=SharedVolumePolicy::new(ID,2,(2..2+count as u64)
            .map(|ino|SharedVolumePolicyEntry{root_inode:ino,owner_uid:1000,limits:SharedVolumeLimits{
                logical_bytes:1,data_blocks:1,metadata_items:8,
            }}).collect()).unwrap();
        let mut small=MemBlockDevice::new(JOURNAL_BLOCKS);
        small.data_mut()[..initial.len()].copy_from_slice(&initial);
        let before=small.clone();
        {
            let mut store=BlockPolicyJournal::new(&mut small,&mut authority).unwrap();
            assert_eq!(prepare_successor(&mut store,ID,1,&next),Err(FsError::NoSpace));
            assert_eq!(publish(&mut store,ID,1,&next,|_|Ok(())),Err(FsError::NoSpace));
        }
        assert_eq!(small.data(),before.data());
        let blocks=journal_blocks_for_entries(count).unwrap();
        let mut device=MemBlockDevice::new(blocks);
        device.data_mut()[..initial.len()].copy_from_slice(&initial);
        let old=device.clone();
        {
            let mut store=BlockPolicyJournal::new(&mut device,&mut authority).unwrap();
            publish(&mut store,ID,1,&next,|_|Ok(())).unwrap();
            assert_eq!(recover(&mut store,ID).unwrap().1,next);
        }
        let mut replay=old;
        let mut store=BlockPolicyJournal::new(&mut replay,&mut authority).unwrap();
        assert_eq!(recover(&mut store,ID),Err(FsError::Corrupt));
    }

    #[test]
    fn quota_relocation_preserves_policy_and_selects_only_authorized_successor(){
        use block_dev::{BlockDevice, MemBlockDevice};
        let initial=policy(1);
        let bytes=initial.encode().unwrap();
        let mut authority=AnchorOnly(PolicyAnchor{volume_id:ID,revision:1,slot:0,digest:sha256(&bytes)});
        let mut source=MemBlockDevice::new(JOURNAL_BLOCKS);
        source.data_mut()[..bytes.len()].copy_from_slice(&bytes);
        let original=source.clone();
        let mut larger=MemBlockDevice::new(journal_blocks_for_entries(600).unwrap());
        {
            let mut store=BlockPolicyJournal::new(&mut source,&mut authority).unwrap();
            let planned=store.prepare_relocation(ID,1,larger.block_count()).unwrap();
            let before=larger.clone();
            let mut wrong=planned;wrong.digest[0]^=1;
            assert_eq!(store.relocate(&mut larger,ID,1,wrong),Err(FsError::Corrupt));
            assert_eq!(larger.data(),before.data());
            assert_eq!(store.relocate(&mut larger,ID,1,planned).unwrap(),planned);
            assert!(recover(&mut store,ID).is_err());
        }
        assert_eq!(source.data(),original.data());
        let mut store=BlockPolicyJournal::new(&mut larger,&mut authority).unwrap();
        let (anchor,actual)=recover(&mut store,ID).unwrap();
        assert_eq!(anchor.revision,2);
        assert_eq!(actual.entries(),initial.entries());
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
