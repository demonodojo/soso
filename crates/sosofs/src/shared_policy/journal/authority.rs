//! Signed anchor adapter. Cryptographic authorization and durable freshness
//! are deliberately independent: a valid older signature is not a valid
//! replacement for the current trusted anchor.
use alloc::vec::Vec;
use crate::FsError;
use super::{PolicyAnchor,PolicyAuthority};

pub const ANCHOR_BYTES:usize=72;
pub const HYBRID_SIGNATURE_BYTES:usize=64+3309;

impl PolicyAnchor {
    /// Canonical SOSOQA01 record; the signing domain is supplied by
    /// soso_firma::quota_anchor_message, not by the storage backend.
    pub fn encode(self)->Result<[u8;ANCHOR_BYTES],FsError>{
        if self.volume_id==[0;16] || self.revision==0 || self.slot>1 {
            return Err(FsError::Corrupt);
        }
        let mut out=[0;ANCHOR_BYTES];
        out[..8].copy_from_slice(b"SOSOQA01");
        out[8..24].copy_from_slice(&self.volume_id);
        out[24..32].copy_from_slice(&self.revision.to_le_bytes());
        out[32]=self.slot;
        out[40..].copy_from_slice(&self.digest);
        Ok(out)
    }
    pub fn decode(bytes:&[u8])->Result<Self,FsError>{
        if bytes.len()!=ANCHOR_BYTES || &bytes[..8]!=b"SOSOQA01" || bytes[33..40]!=[0;7] {
            return Err(FsError::Corrupt);
        }
        let value=Self{volume_id:bytes[8..24].try_into().unwrap(),
            revision:u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
            slot:bytes[32],digest:bytes[40..].try_into().unwrap()};
        if value.encode()?.as_slice()!=bytes {return Err(FsError::Corrupt);}
        Ok(value)
    }
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct SignedAnchor {
    record:[u8;ANCHOR_BYTES],
    signature:Vec<u8>,
}
impl SignedAnchor {
    /// Only validates canonical encoding, not the signature. A record is
    /// authoritative only after verification and a trusted store read.
    pub fn new(record:[u8;ANCHOR_BYTES],signature:Vec<u8>)->Result<Self,FsError>{
        PolicyAnchor::decode(&record)?;
        if signature.len()!=HYBRID_SIGNATURE_BYTES {return Err(FsError::Corrupt);}
        Ok(Self{record,signature})
    }
    pub fn record(&self)->&[u8;ANCHOR_BYTES]{&self.record}
    pub fn signature(&self)->&[u8]{&self.signature}
    pub fn anchor(&self)->Result<PolicyAnchor,FsError>{PolicyAnchor::decode(&self.record)}
}

/// An independently protected, rollback-resistant atomic store. Read must
/// return the *current* record, never a caller-selected historical record.
/// CAS must commit the entire signed record atomically and durably or fail;
/// on an ambiguous error callers must fence writers and reread it.
/// A plain file on the same filesystem/disk is not an implementation of
/// this contract. The store must also reject unprovisioned device identity.
pub trait TrustedAnchorStore {
    fn read_current(&mut self)->Result<SignedAnchor,FsError>;
    fn compare_exchange(&mut self,old:&SignedAnchor,new:&SignedAnchor)->Result<(),FsError>;
}

/// Concrete authorization adapter over the protected store. The verifier
/// must use the dedicated quota keyring and hybrid detached verifier from
/// soso-firma (including its stack contract). Injected functions avoid an
/// unconditional crypto dependency in the normal SosoFS/BIOS build.
/// Only one pre-signed exact successor can be published by this instance.
pub struct SignedPolicyAuthority<'a,S,V,H> {
    store:&'a mut S,
    expected_volume:[u8;16],
    successor:Option<SignedAnchor>,
    verify:V,
    hash:H,
}
impl<'a,S:TrustedAnchorStore,V:Fn(&[u8],&[u8])->bool,H:Fn(&[u8])->[u8;32]>
    SignedPolicyAuthority<'a,S,V,H> {
    pub fn new(store:&'a mut S,expected_volume:[u8;16],successor:Option<SignedAnchor>,
        verify:V,hash:H)->Result<Self,FsError>{
        if expected_volume==[0;16] {return Err(FsError::Corrupt);}
        let mut this=Self{store,expected_volume,successor,verify,hash};
        let (_,old)=this.verified_current()?;
        if let Some(next)=&this.successor {
            let new=this.verify_record(next)?;
            if old.revision.checked_add(1)!=Some(new.revision) || old.slot==new.slot {
                return Err(FsError::Corrupt);
            }
        }
        Ok(this)
    }
    fn verify_record(&self,record:&SignedAnchor)->Result<PolicyAnchor,FsError>{
        let anchor=record.anchor()?;
        if anchor.volume_id!=self.expected_volume || !(self.verify)(record.record(),record.signature()) {
            return Err(FsError::Corrupt);
        }
        Ok(anchor)
    }
    fn verified_current(&mut self)->Result<(SignedAnchor,PolicyAnchor),FsError>{
        let record=self.store.read_current()?;
        let anchor=self.verify_record(&record)?;
        Ok((record,anchor))
    }
}
impl<S:TrustedAnchorStore,V:Fn(&[u8],&[u8])->bool,H:Fn(&[u8])->[u8;32]>
    PolicyAuthority for SignedPolicyAuthority<'_,S,V,H> {
    fn read_anchor(&mut self)->Result<PolicyAnchor,FsError>{
        self.verified_current().map(|(_,anchor)|anchor)
    }
    fn compare_exchange_anchor(&mut self,old:PolicyAnchor,new:PolicyAnchor)->Result<(),FsError>{
        let (current,anchor)=self.verified_current()?;
        if anchor!=old || new.volume_id!=self.expected_volume ||
            old.revision.checked_add(1)!=Some(new.revision) || old.slot==new.slot {
            return Err(FsError::Corrupt);
        }
        let next=self.successor.as_ref().ok_or(FsError::ReadOnly)?;
        if self.verify_record(next)?!=new {return Err(FsError::Corrupt);}
        // Never retry automatically after ambiguous CAS. The caller must
        // discard the authority instance, fence writers and recover.
        let next=self.successor.take().ok_or(FsError::ReadOnly)?;
        self.store.compare_exchange(&current,&next)?;
        let (_,confirmed)=self.verified_current()?;
        if confirmed!=new {return Err(FsError::Corrupt);}
        Ok(())
    }
    fn sha256(&self,bytes:&[u8])->[u8;32]{(self.hash)(bytes)}
}

#[cfg(test)]
mod tests {
    use super::*;
    use soso_update_core::sha256;
    const ID:[u8;16]=[7;16];

    // A fake signature verifier exercises the adapter's authorization
    // and CAS checks. The real hybrid verifier has separate crypto tests
    // in soso-firma; this mock is never used in a kernel build.
    fn mock_verify(bytes:&[u8],signature:&[u8])->bool{
        signature.len()==HYBRID_SIGNATURE_BYTES &&
            signature[..32]==sha256(bytes) && signature[32..].iter().all(|&b|b==0)
    }
    fn anchor(revision:u64,slot:u8,digest:[u8;32])->PolicyAnchor{
        PolicyAnchor{volume_id:ID,revision,slot,digest}
    }
    fn signed(anchor:PolicyAnchor)->SignedAnchor{
        let record=anchor.encode().unwrap();
        let mut signature=alloc::vec![0;HYBRID_SIGNATURE_BYTES];
        signature[..32].copy_from_slice(&sha256(&record));
        SignedAnchor::new(record,signature).unwrap()
    }
    struct Store {current:SignedAnchor,ambiguous:bool,writes:u32}
    impl TrustedAnchorStore for Store {
        fn read_current(&mut self)->Result<SignedAnchor,FsError>{Ok(self.current.clone())}
        fn compare_exchange(&mut self,old:&SignedAnchor,new:&SignedAnchor)->Result<(),FsError>{
            if &self.current!=old {return Err(FsError::Corrupt);}
            self.current=new.clone();
            self.writes+=1;
            if self.ambiguous {return Err(FsError::Io);}
            Ok(())
        }
    }

    #[test]
    fn signed_authority_rejects_mismatched_transition_and_replay(){
        let old=anchor(1,0,[1;32]);
        let next=anchor(2,1,[2;32]);
        let mut store=Store{current:signed(old),ambiguous:false,writes:0};
        {
            let mut authority=SignedPolicyAuthority::new(&mut store,ID,Some(signed(next)),mock_verify,sha256).unwrap();
            assert_eq!(authority.read_anchor().unwrap(),old);
            assert_eq!(authority.compare_exchange_anchor(old,anchor(2,1,[3;32])),Err(FsError::Corrupt));
            assert_eq!(authority.read_anchor().unwrap(),old);
            authority.compare_exchange_anchor(old,next).unwrap();
            assert_eq!(authority.read_anchor().unwrap(),next);
            assert_eq!(authority.compare_exchange_anchor(old,next),Err(FsError::Corrupt));
            assert_eq!(authority.compare_exchange_anchor(next,anchor(3,0,[3;32])),Err(FsError::ReadOnly));
        }
        assert_eq!(store.writes,1);
        assert!(SignedPolicyAuthority::new(&mut store,ID,Some(signed(old)),mock_verify,sha256).is_err());
        assert!(SignedPolicyAuthority::new(&mut store,[8;16],None,mock_verify,sha256).is_err());
        store.current.signature[0]^=1;
        assert!(SignedPolicyAuthority::new(&mut store,ID,None,mock_verify,sha256).is_err());
    }

    #[test]
    fn signed_authority_ambiguous_cas_requires_recovery(){
        let old=anchor(1,0,[1;32]);
        let next=anchor(2,1,[2;32]);
        let mut store=Store{current:signed(old),ambiguous:true,writes:0};
        {
            let mut authority=SignedPolicyAuthority::new(&mut store,ID,Some(signed(next)),mock_verify,sha256).unwrap();
            assert_eq!(authority.compare_exchange_anchor(old,next),Err(FsError::Io));
        }
        let mut authority=SignedPolicyAuthority::new(&mut store,ID,None,mock_verify,sha256).unwrap();
        assert_eq!(authority.read_anchor().unwrap(),next);
        assert_eq!(authority.compare_exchange_anchor(old,next),Err(FsError::Corrupt));
        assert_eq!(store.writes,1);
    }

    #[test]
    fn anchor_record_encoding_is_strict(){
        let a=anchor(1,0,[1;32]);
        let bytes=a.encode().unwrap();
        assert_eq!(PolicyAnchor::decode(&bytes).unwrap(),a);
        for n in 0..bytes.len(){assert!(PolicyAnchor::decode(&bytes[..n]).is_err());}
        let mut bad=bytes;
        bad[33]=1;
        assert!(PolicyAnchor::decode(&bad).is_err());
        assert!(anchor(0,0,[0;32]).encode().is_err());
        assert!(anchor(1,2,[0;32]).encode().is_err());
        assert!(SignedAnchor::new(bytes,alloc::vec![0;HYBRID_SIGNATURE_BYTES-1]).is_err());
    }
}


/// Experimental NV_Extend-backed selection protocol. The TPM authenticates
/// a chain digest, not a writable disk record. The two slots contain
/// untrusted candidates; neither revision order nor signature alone
/// selects the current candidate.
pub mod nv_extend {
    use super::*;

    const MAGIC: &[u8; 8] = b"SOSONV01";
    const DOMAIN: &[u8] = b"soso: quota nv extend v1\0";
    pub const RECORD_BYTES: usize = 8 + 32 + ANCHOR_BYTES + HYBRID_SIGNATURE_BYTES;

    /// A provisioned, authenticated NV_EXTEND index, not a disk emulation.
    /// The caller must exclusively own the transport and index during
    /// recovery/publication. No automatic retry of an ambiguous extend.
    pub trait NvDigest {
        fn read_authenticated(&mut self) -> Result<[u8; 32], FsError>;
        fn extend_once(&mut self, expected: [u8; 32], commitment: [u8; 32])
            -> Result<[u8; 32], FsError>;
    }

    /// Two dedicated external durable slots, independent of the quota
    /// journal's slots. A missing/torn record is None or malformed bytes;
    /// actual I/O failures must be errors. Reads after flush must bypass
    /// stale caches. This trait does not itself provide freshness.
    pub trait AnchorSlots {
        fn read_slot(&mut self, slot: u8) -> Result<Option<Vec<u8>>, FsError>;
        fn write_slot(&mut self, slot: u8, record: &[u8]) -> Result<(), FsError>;
        fn flush(&mut self) -> Result<(), FsError>;
    }

    pub const SLOT_BLOCKS: u64 = RECORD_BYTES.div_ceil(block_dev::BLOCK_SIZE) as u64;
    pub const ANCHOR_JOURNAL_BLOCKS: u64 = 2 * SLOT_BLOCKS;

    /// A separately reserved region; it must not overlap the filesystem,
    /// quota policy slots or another provisioned device. No implicit format.
    pub struct BlockAnchorSlots<'a, D> {
        device: &'a mut D,
    }

    impl<'a, D: block_dev::BlockDevice> BlockAnchorSlots<'a,D> {
        pub fn new(device: &'a mut D) -> Result<Self, FsError> {
            if device.block_count() != ANCHOR_JOURNAL_BLOCKS {
                return Err(FsError::Corrupt);
            }
            Ok(Self { device })
        }
    }

    impl<D: block_dev::BlockDevice> AnchorSlots for BlockAnchorSlots<'_,D> {
        fn read_slot(&mut self, slot: u8) -> Result<Option<Vec<u8>>, FsError> {
            use block_dev::BLOCK_SIZE;
            if slot > 1 { return Err(FsError::Corrupt); }
            let mut out = Vec::new();
            out.try_reserve_exact(RECORD_BYTES).map_err(|_| FsError::NoSpace)?;
            let mut block = [0; BLOCK_SIZE];
            self.device.invalidate_all();
            for i in 0..SLOT_BLOCKS {
                self.device.read_block(u64::from(slot)*SLOT_BLOCKS+i, &mut block)
                    .map_err(|_| FsError::Io)?;
                let used = (RECORD_BYTES - out.len()).min(BLOCK_SIZE);
                out.extend_from_slice(&block[..used]);
                if block[used..].iter().any(|&b| b != 0) { return Ok(None); }
            }
            if out.iter().all(|&b| b == 0) { return Ok(None); }
            Ok(Some(out))
        }

        fn write_slot(&mut self, slot: u8, record: &[u8]) -> Result<(), FsError> {
            use block_dev::BLOCK_SIZE;
            // Only NvAnchorStore may select the inactive slot. This
            // low-level adapter cannot determine TPM selection itself.
            if slot > 1 || Candidate::decode(record)?.signed.anchor()?.slot != slot {
                return Err(FsError::Corrupt);
            }
            let mut block = [0; BLOCK_SIZE];
            for i in 0..SLOT_BLOCKS {
                block.fill(0);
                let offset = i as usize * BLOCK_SIZE;
                let used = (RECORD_BYTES - offset).min(BLOCK_SIZE);
                block[..used].copy_from_slice(&record[offset..offset+used]);
                self.device.write_block(u64::from(slot)*SLOT_BLOCKS+i, &block)
                    .map_err(|_| FsError::Io)?;
            }
            Ok(())
        }

        fn flush(&mut self) -> Result<(), FsError> {
            self.device.flush().map_err(|_| FsError::Io)
        }
    }

    struct Candidate {
        previous: [u8; 32],
        signed: SignedAnchor,
    }

    impl Candidate {
        fn encode(&self) -> Vec<u8> {
            let mut out = Vec::with_capacity(RECORD_BYTES);
            out.extend_from_slice(MAGIC);
            out.extend_from_slice(&self.previous);
            out.extend_from_slice(self.signed.record());
            out.extend_from_slice(self.signed.signature());
            out
        }

        fn decode(bytes: &[u8]) -> Result<Self, FsError> {
            if bytes.len() != RECORD_BYTES || &bytes[..8] != MAGIC {
                return Err(FsError::Corrupt);
            }
            Ok(Self {
                previous: bytes[8..40].try_into().unwrap(),
                signed: SignedAnchor::new(
                    bytes[40..40+ANCHOR_BYTES].try_into().unwrap(),
                    bytes[40+ANCHOR_BYTES..].to_vec(),
                )?,
            })
        }

        fn commitment(&self, binding: &[u8; 32], hash: &impl Fn(&[u8]) -> [u8;32])
            -> [u8;32]
        {
            let mut bytes = Vec::with_capacity(DOMAIN.len()+32+RECORD_BYTES);
            bytes.extend_from_slice(DOMAIN);
            bytes.extend_from_slice(binding);
            bytes.extend_from_slice(&self.encode());
            hash(&bytes)
        }

        fn result(&self, binding: &[u8;32], hash: &impl Fn(&[u8]) -> [u8;32])
            -> [u8;32]
        {
            let mut input = [0;64];
            input[..32].copy_from_slice(&self.previous);
            input[32..].copy_from_slice(&self.commitment(binding, hash));
            hash(&input)
        }
    }

    /// The binding must pin the physical volume, provisioned TPM identity
    /// and exact NV definition, independently of the untrusted disk.
    /// A successful authenticated read and unique matching candidate are
    /// mandatory. An empty index or lost active slot is not auto-provisioned.
    pub struct NvAnchorStore<'a, N, D, V, H> {
        nv: &'a mut N,
        disk: &'a mut D,
        volume: [u8;16],
        binding: [u8;32],
        verify: V,
        hash: H,
        fenced: bool,
    }

    impl<'a, N: NvDigest, D: AnchorSlots, V: Fn(&[u8], &[u8]) -> bool,
        H: Fn(&[u8]) -> [u8;32]> NvAnchorStore<'a,N,D,V,H>
    {
        pub fn new(nv: &'a mut N, disk: &'a mut D, volume: [u8;16],
            binding: [u8;32], verify: V, hash: H) -> Result<Self, FsError>
        {
            if volume == [0;16] || binding == [0;32] { return Err(FsError::Corrupt); }
            Ok(Self { nv, disk, volume, binding, verify, hash, fenced: false })
        }

        fn verify_anchor(&self, signed: &SignedAnchor) -> Result<PolicyAnchor, FsError> {
            let anchor = signed.anchor()?;
            if anchor.volume_id != self.volume || anchor.digest == [0;32]
                || !(self.verify)(signed.record(), signed.signature())
            {
                return Err(FsError::Corrupt);
            }
            Ok(anchor)
        }

        /// Calculate the exact initial commitment for independent offline
        /// authorization. A trusted provisioning process must authenticate
        /// the initial TPM digest and the resulting commitment separately
        /// from disk. This operation does not read or modify the TPM.
        pub fn prepare_initial(&self, initial: [u8;32], signed: &SignedAnchor)
            -> Result<[u8;32], FsError>
        {
            let anchor = self.verify_anchor(signed)?;
            if initial == [0;32] || anchor.revision != 1 || anchor.slot != 0 {
                return Err(FsError::Corrupt);
            }
            Ok(Candidate { previous: initial, signed: signed.clone() }
                .commitment(&self.binding, &self.hash))
        }

        /// Explicit first publication on an already provisioned, written
        /// NV_EXTEND index. The unique nonzero initial digest and exact
        /// commitment must be pinned in independent trusted provisioning;
        /// never derive them from disk or use this as a recovery fallback.
        /// This does not define/clear the index or set its authorization.
        pub fn provision_initial(&mut self, initial: [u8;32],
            authorized_commitment: [u8;32], signed: &SignedAnchor)
            -> Result<(), FsError>
        {
            let result = (|| {
                if self.fenced { return Err(FsError::ReadOnly); }
                let commitment = self.prepare_initial(initial, signed)?;
                if authorized_commitment == [0;32] || commitment != authorized_commitment
                    || self.nv.read_authenticated()? != initial {
                    return Err(FsError::Corrupt);
                }
                // A failed pre-extend attempt can stage the same exact
                // independently authorized genesis again. Never overwrite
                // a live anchor, even when both disk slots are missing.
                let candidate = Candidate { previous: initial, signed: signed.clone() };
                let bytes = candidate.encode();
                self.disk.write_slot(0, &bytes)?;
                self.disk.flush()?;
                if self.disk.read_slot(0)?.as_deref() != Some(bytes.as_slice()) {
                    return Err(FsError::Corrupt);
                }
                let expected = candidate.result(&self.binding, &self.hash);
                if self.nv.extend_once(initial, commitment)? != expected {
                    return Err(FsError::Corrupt);
                }
                let (confirmed, recovered) = self.recover()?;
                if confirmed != expected || &recovered != signed {
                    return Err(FsError::Corrupt);
                }
                Ok(())
            })();
            if result.is_err() { self.fenced = true; }
            result
        }

        fn recover(&mut self) -> Result<([u8;32], SignedAnchor), FsError> {
            if self.fenced { return Err(FsError::ReadOnly); }
            let current = self.nv.read_authenticated()?;
            if current == [0;32] { return Err(FsError::Corrupt); }
            let mut selected = None;
            for slot in 0..=1 {
                let Some(raw) = self.disk.read_slot(slot)? else { continue; };
                let Ok(candidate) = Candidate::decode(&raw) else { continue; };
                if candidate.result(&self.binding, &self.hash) != current { continue; }
                let anchor = self.verify_anchor(&candidate.signed)?;
                if anchor.slot != slot || selected.is_some() { return Err(FsError::Corrupt); }
                selected = Some(candidate.signed);
            }
            Ok((current, selected.ok_or(FsError::Corrupt)?))
        }

        fn publish(&mut self, old: &SignedAnchor, new: &SignedAnchor)
            -> Result<(), FsError>
        {
            let (previous, current) = self.recover()?;
            if &current != old { return Err(FsError::Corrupt); }
            let old_anchor = self.verify_anchor(old)?;
            let next_anchor = self.verify_anchor(new)?;
            if old_anchor.revision.checked_add(1) != Some(next_anchor.revision)
                || old_anchor.slot == next_anchor.slot
            {
                return Err(FsError::Corrupt);
            }
            let candidate = Candidate { previous, signed: new.clone() };
            let encoded = candidate.encode();
            // The currently selected slot is never overwritten.
            self.disk.write_slot(next_anchor.slot, &encoded)?;
            self.disk.flush()?;
            if self.disk.read_slot(next_anchor.slot)?.as_deref() != Some(encoded.as_slice()) {
                return Err(FsError::Corrupt);
            }
            // Never commit a new TPM digest until the candidate is durable.
            let expected = candidate.result(&self.binding, &self.hash);
            let actual = self.nv.extend_once(previous,
                candidate.commitment(&self.binding, &self.hash))?;
            if actual != expected { return Err(FsError::Corrupt); }
            let (confirmed, signed) = self.recover()?;
            if confirmed != expected || &signed != new { return Err(FsError::Corrupt); }
            Ok(())
        }
    }

    impl<N: NvDigest, D: AnchorSlots, V: Fn(&[u8], &[u8]) -> bool,
        H: Fn(&[u8]) -> [u8;32]> TrustedAnchorStore for NvAnchorStore<'_,N,D,V,H>
    {
        fn read_current(&mut self) -> Result<SignedAnchor, FsError> {
            let result = self.recover().map(|(_, signed)| signed);
            if result.is_err() { self.fenced = true; }
            result
        }

        fn compare_exchange(&mut self, old: &SignedAnchor, new: &SignedAnchor)
            -> Result<(), FsError>
        {
            let result = self.publish(old, new);
            if result.is_err() { self.fenced = true; }
            result
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use soso_update_core::sha256;
        const ID: [u8;16] = [7;16];
        const BINDING: [u8;32] = [8;32];

        fn verify(bytes: &[u8], sig: &[u8]) -> bool {
            sig.len() == HYBRID_SIGNATURE_BYTES && sig[..32] == sha256(bytes)
                && sig[32..].iter().all(|&b| b == 0)
        }

        fn signed(revision: u64, slot: u8) -> SignedAnchor {
            let record = PolicyAnchor { volume_id: ID, revision, slot,
                digest: [revision as u8;32] }.encode().unwrap();
            let mut sig = alloc::vec![0; HYBRID_SIGNATURE_BYTES];
            sig[..32].copy_from_slice(&sha256(&record));
            SignedAnchor::new(record, sig).unwrap()
        }

        struct Nv { current: [u8;32], fail: u8, writes: usize }
        impl NvDigest for Nv {
            fn read_authenticated(&mut self) -> Result<[u8;32], FsError> {
                Ok(self.current)
            }
            fn extend_once(&mut self, old: [u8;32], commitment: [u8;32])
                -> Result<[u8;32], FsError>
            {
                if self.current != old || self.fail == 1 { return Err(FsError::Io); }
                let mut bytes = [0;64];
                bytes[..32].copy_from_slice(&old);
                bytes[32..].copy_from_slice(&commitment);
                self.current = sha256(&bytes);
                self.writes += 1;
                if self.fail == 2 { return Err(FsError::Io); }
                Ok(self.current)
            }
        }

        struct Disk { slots: [Option<Vec<u8>>;2], fail: u8 }
        impl AnchorSlots for Disk {
            fn read_slot(&mut self, slot: u8) -> Result<Option<Vec<u8>>, FsError> {
                Ok(self.slots[slot as usize].clone())
            }
            fn write_slot(&mut self, slot: u8, record: &[u8]) -> Result<(), FsError> {
                if self.fail == 1 {
                    self.slots[slot as usize] = Some(record[..40].to_vec());
                    return Err(FsError::Io);
                }
                self.slots[slot as usize] = Some(record.to_vec());
                Ok(())
            }
            fn flush(&mut self) -> Result<(), FsError> {
                if self.fail == 2 { return Err(FsError::Io); }
                Ok(())
            }
        }

        fn fixture() -> (Nv, Disk, SignedAnchor) {
            // Simulated explicitly provisioned initial candidate. This is
            // not a real TPM provisioning or a production recovery path.
            let old = signed(1,0);
            let candidate = Candidate { previous: [0;32], signed: old.clone() };
            let current = candidate.result(&BINDING, &sha256);
            (Nv { current, fail: 0, writes: 0 },
                Disk { slots: [Some(candidate.encode()), None], fail: 0 }, old)
        }

        #[test]
        fn genesis_is_explicit_pinned_and_recovers_after_ambiguous_extend() {
            let initial = [37;32];
            let old = signed(1,0);
            let mut nv = Nv { current: initial, fail: 0, writes: 0 };
            let mut disk = Disk { slots: [None,None], fail: 0 };
            let commitment;
            {
                let mut store=NvAnchorStore::new(&mut nv,&mut disk,ID,BINDING,verify,sha256).unwrap();
                commitment=store.prepare_initial(initial,&old).unwrap();
                assert!(store.prepare_initial([0;32],&old).is_err());
                assert!(store.prepare_initial(initial,&signed(2,1)).is_err());
                // Normal recovery never provisions an empty region.
                assert!(store.read_current().is_err());
                assert!(store.provision_initial(initial,commitment,&old).is_err());
            }
            assert_eq!(nv.writes,0);
            {
                let mut store=NvAnchorStore::new(&mut nv,&mut disk,ID,BINDING,verify,sha256).unwrap();
                assert!(store.provision_initial(initial,[3;32],&old).is_err());
            }
            assert_eq!(nv.writes,0);
            disk.fail=1;
            {
                let mut store=NvAnchorStore::new(&mut nv,&mut disk,ID,BINDING,verify,sha256).unwrap();
                assert!(store.provision_initial(initial,commitment,&old).is_err());
            }
            assert_eq!(nv.writes,0);
            disk.fail=0;
            nv.fail=2;
            {
                let mut store=NvAnchorStore::new(&mut nv,&mut disk,ID,BINDING,verify,sha256).unwrap();
                assert!(store.provision_initial(initial,commitment,&old).is_err());
                assert!(store.provision_initial(initial,commitment,&old).is_err());
            }
            assert_eq!(nv.writes,1);
            nv.fail=0;
            {
                let mut store=NvAnchorStore::new(&mut nv,&mut disk,ID,BINDING,verify,sha256).unwrap();
                assert_eq!(store.read_current().unwrap(),old);
                assert!(store.provision_initial(initial,commitment,&old).is_err());
            }
            assert_eq!(nv.writes,1);
        }

        #[test]
        fn block_slots_are_separate_and_check_padding() {
            use block_dev::{BlockDevice, MemBlockDevice, BLOCK_SIZE};
            let mut device=MemBlockDevice::new(ANCHOR_JOURNAL_BLOCKS);
            let old=Candidate{previous:[0;32],signed:signed(1,0)}.encode();
            let next=Candidate{previous:[1;32],signed:signed(2,1)}.encode();
            {
                let mut disk=BlockAnchorSlots::new(&mut device).unwrap();
                assert!(disk.read_slot(0).unwrap().is_none());
                assert!(disk.write_slot(1,&old).is_err());
                disk.write_slot(0,&old).unwrap();
                disk.flush().unwrap();
                disk.write_slot(1,&next).unwrap();
                disk.flush().unwrap();
                assert_eq!(disk.read_slot(0).unwrap(),Some(old.clone()));
                assert_eq!(disk.read_slot(1).unwrap(),Some(next));
            }
            if RECORD_BYTES % BLOCK_SIZE != 0 {
                let mut block=[0;BLOCK_SIZE];
                device.read_block(ANCHOR_JOURNAL_BLOCKS-1,&mut block).unwrap();
                block[BLOCK_SIZE-1]^=1;
                device.write_block(ANCHOR_JOURNAL_BLOCKS-1,&block).unwrap();
                device.flush().unwrap();
                let mut disk=BlockAnchorSlots::new(&mut device).unwrap();
                assert!(disk.read_slot(1).unwrap().is_none());
                assert_eq!(disk.read_slot(0).unwrap(),Some(old));
            }
            assert!(BlockAnchorSlots::new(&mut MemBlockDevice::new(ANCHOR_JOURNAL_BLOCKS-1)).is_err());
        }

        #[test]
        fn nv_selects_only_exact_committed_slot_and_rejects_rollback() {
            let (mut nv, mut disk, old) = fixture();
            let saved = disk.slots.clone();
            let new = signed(2,1);
            {
                let mut store = NvAnchorStore::new(&mut nv,&mut disk,ID,BINDING,verify,sha256).unwrap();
                let mut authority = SignedPolicyAuthority::new(&mut store,ID,
                    Some(new.clone()),verify,sha256).unwrap();
                assert_eq!(authority.read_anchor().unwrap(),old.anchor().unwrap());
                authority.compare_exchange_anchor(old.anchor().unwrap(),new.anchor().unwrap()).unwrap();
                assert_eq!(authority.read_anchor().unwrap(),new.anchor().unwrap());
            }
            assert_eq!(nv.writes,1);
            let mut store = NvAnchorStore::new(&mut nv,&mut disk,ID,[9;32],verify,sha256).unwrap();
            assert!(store.read_current().is_err());
            drop(store);
            disk.slots = saved;
            let mut store = NvAnchorStore::new(&mut nv,&mut disk,ID,BINDING,verify,sha256).unwrap();
            assert!(store.read_current().is_err());
        }

        #[test]
        fn nv_ambiguous_cut_requires_recovery_not_retry() {
            for (disk_fail,nv_fail) in [(1,0),(2,0),(0,1),(0,2)] {
                let (mut nv,mut disk,old) = fixture();
                let new = signed(2,1);
                disk.fail=disk_fail;
                nv.fail=nv_fail;
                {
                    let mut store=NvAnchorStore::new(&mut nv,&mut disk,ID,BINDING,verify,sha256).unwrap();
                    assert!(store.compare_exchange(&old,&new).is_err());
                    assert!(store.read_current().is_err());
                    assert!(store.compare_exchange(&old,&new).is_err());
                }
                assert_eq!(nv.writes,if nv_fail==2 {1} else {0});
                nv.fail=0;
                disk.fail=0;
                let mut store=NvAnchorStore::new(&mut nv,&mut disk,ID,BINDING,verify,sha256).unwrap();
                let recovered=store.read_current().unwrap();
                assert_eq!(recovered,if nv_fail==2 {new.clone()} else {old.clone()});
                let successor=signed(recovered.anchor().unwrap().revision+1,
                    1-recovered.anchor().unwrap().slot);
                store.compare_exchange(&recovered,&successor).unwrap();
                assert_eq!(store.read_current().unwrap(),successor);
            }
        }
    }
}
