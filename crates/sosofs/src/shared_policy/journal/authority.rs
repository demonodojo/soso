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
