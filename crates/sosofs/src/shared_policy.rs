//! Trusted external quota registry for the experimental phase B mount.
//! This is not a new SosoFS on-disk format. The caller must authenticate
//! the registry, verify the real device identity and supply the expected
//! revision from trusted storage. CRC32C detects accidental corruption only.
use alloc::vec::Vec;
use crate::{FsError, permissions::SharedVolumeLimits};

const MAGIC: &[u8;8] = b"SOSOQ001";
const HEADER: usize = 40;
const ENTRY: usize = 40;
/// Default provisioned journal size, not a registry limit.
pub const DEFAULT_SHARED_POLICY_ENTRIES: usize = 256;

pub(crate) fn encoded_len(count:usize)->Result<usize,FsError>{
    u32::try_from(count).map_err(|_|FsError::NoSpace)?;
    count.checked_mul(ENTRY).and_then(|n|n.checked_add(HEADER+4)).ok_or(FsError::NoSpace)
}

pub mod journal;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct SharedVolumePolicyEntry {
    pub root_inode: u64,
    pub owner_uid: u32,
    pub limits: SharedVolumeLimits,
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct SharedVolumePolicy {
    volume_id: [u8;16],
    revision: u64,
    entries: Vec<SharedVolumePolicyEntry>,
}

impl SharedVolumePolicy {
    pub fn new(volume_id:[u8;16], revision:u64, entries:Vec<SharedVolumePolicyEntry>)
        -> Result<Self,FsError> {
        if volume_id == [0;16] || revision == 0 {
            return Err(FsError::Corrupt);
        }
        encoded_len(entries.len())?;
        let mut previous=crate::layout::ROOT_INODE;
        for entry in &entries {
            if entry.root_inode<=previous || entry.owner_uid==u32::MAX {
                return Err(FsError::Corrupt);
            }
            previous=entry.root_inode;
        }
        Ok(Self{volume_id,revision,entries})
    }
    pub fn volume_id(&self)->[u8;16]{self.volume_id}
    pub fn revision(&self)->u64{self.revision}
    pub fn entries(&self)->&[SharedVolumePolicyEntry] { &self.entries }
    pub fn encode(&self)->Result<Vec<u8>,FsError> {
        let len=encoded_len(self.entries.len())?;
        let mut out=Vec::new();
        out.try_reserve_exact(len).map_err(|_|FsError::NoSpace)?;
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.volume_id);
        out.extend_from_slice(&self.revision.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0;4]);
        for e in &self.entries {
            out.extend_from_slice(&e.root_inode.to_le_bytes());
            out.extend_from_slice(&e.owner_uid.to_le_bytes());
            out.extend_from_slice(&[0;4]);
            out.extend_from_slice(&e.limits.logical_bytes.to_le_bytes());
            out.extend_from_slice(&e.limits.data_blocks.to_le_bytes());
            out.extend_from_slice(&e.limits.metadata_items.to_le_bytes());
        }
        let crc=crate::crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        Ok(out)
    }
    pub fn decode(bytes:&[u8],expected_volume:[u8;16],expected_revision:u64)
        -> Result<Self,FsError> {
        if bytes.len()<HEADER+4 ||
            &bytes[..8]!=MAGIC || bytes[8..24]!=expected_volume ||
            u64::from_le_bytes(bytes[24..32].try_into().unwrap())!=expected_revision ||
            bytes[36..40]!=[0;4] {
            return Err(FsError::Corrupt);
        }
        let count=u32::from_le_bytes(bytes[32..36].try_into().unwrap()) as usize;
        if bytes.len()!=encoded_len(count).map_err(|_|FsError::Corrupt)? {
            return Err(FsError::Corrupt);
        }
        let end=bytes.len()-4;
        if crate::crc32c(&bytes[..end])!=u32::from_le_bytes(bytes[end..].try_into().unwrap()) {
            return Err(FsError::Corrupt);
        }
        let mut entries=Vec::new();
        entries.try_reserve_exact(count).map_err(|_|FsError::NoSpace)?;
        for p in bytes[HEADER..end].chunks_exact(ENTRY) {
            if p[12..16]!=[0;4] {return Err(FsError::Corrupt);}
            entries.push(SharedVolumePolicyEntry{
                root_inode:u64::from_le_bytes(p[..8].try_into().unwrap()),
                owner_uid:u32::from_le_bytes(p[8..12].try_into().unwrap()),
                limits:SharedVolumeLimits{
                    logical_bytes:u64::from_le_bytes(p[16..24].try_into().unwrap()),
                    data_blocks:u64::from_le_bytes(p[24..32].try_into().unwrap()),
                    metadata_items:u64::from_le_bytes(p[32..40].try_into().unwrap()),
                },
            });
        }
        Self::new(expected_volume,expected_revision,entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(ino:u64)->SharedVolumePolicyEntry {
        SharedVolumePolicyEntry{root_inode:ino,owner_uid:1000,limits:SharedVolumeLimits{
            logical_bytes:0,data_blocks:1,metadata_items:8}}
    }
    #[test]
    fn registry_is_canonical_bounded_and_revision_bound() {
        let id=[7;16];
        let policy=SharedVolumePolicy::new(id,9,alloc::vec![entry(2),entry(3)]).unwrap();
        let data=policy.encode().unwrap();
        assert_eq!(SharedVolumePolicy::decode(&data,id,9).unwrap(),policy);
        assert!(SharedVolumePolicy::decode(&data,[8;16],9).is_err());
        assert!(SharedVolumePolicy::decode(&data,id,10).is_err());
        for len in 0..data.len() {
            assert!(SharedVolumePolicy::decode(&data[..len],id,9).is_err());
        }
        let mut corrupt=data.clone();
        corrupt[HEADER+16]^=1;
        assert!(SharedVolumePolicy::decode(&corrupt,id,9).is_err());
        let mut corrupt=data.clone();
        corrupt[HEADER+12]=1;
        let end=corrupt.len()-4;
        let crc=crate::crc32c(&corrupt[..end]);
        corrupt[end..].copy_from_slice(&crc.to_le_bytes());
        assert!(SharedVolumePolicy::decode(&corrupt,id,9).is_err());
        for entries in [alloc::vec![entry(2),entry(2)],alloc::vec![entry(3),entry(2)],
            alloc::vec![entry(crate::layout::ROOT_INODE)]] {
            assert!(SharedVolumePolicy::new(id,9,entries).is_err());
        }
    }
}
