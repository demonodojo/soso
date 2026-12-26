//! Authenticated secret authorization and explicit private-key custody.
//! Signatures authenticate a manifest; an independently trusted freshness
//! anchor selects the exact currently authorized manifest. Neither one
//! can be derived from an untrusted envelope or adjacent disk file.
extern crate alloc;
use alloc::vec::Vec;
use crate::{Context,Error,Purpose,SECRET_BYTES,SEED_BYTES,ENVELOPE_BYTES,digest};
use zeroize::Zeroizing;

pub const MANIFEST_BYTES:usize=soso_firma::SECRET_MANIFEST_BYTES;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Manifest {
    pub context:Context,
    /// SHA-256 of the specific trusted provisioning definition (for NV:
    /// the device identity, NV Name, attributes and authorization purpose).
    /// The caller must compute/pin this independently of disk contents.
    pub binding:[u8;32],
    pub envelope_digest:[u8;32],
}

impl Manifest {
    pub fn encode(self)->Result<[u8;MANIFEST_BYTES],Error>{
        if self.binding==[0;32] || self.envelope_digest==[0;32]{
            return Err(Error::InvalidContext);
        }
        let mut out=[0;MANIFEST_BYTES];
        out[..80].copy_from_slice(&self.context.header()?);
        out[..8].copy_from_slice(b"SOSOSM01");
        out[80..112].copy_from_slice(&self.binding);
        out[112..].copy_from_slice(&self.envelope_digest);
        Ok(out)
    }
    pub fn decode(bytes:&[u8])->Result<Self,Error>{
        if bytes.len()!=MANIFEST_BYTES{return Err(Error::InvalidEnvelope);}
        let purpose=match u32::from_le_bytes(bytes[72..76].try_into().unwrap()){
            1=>Purpose::TpmNvAuth,2=>Purpose::DataKey,_=>return Err(Error::InvalidContext),
        };
        let m=Self{context:Context{
            device:bytes[16..32].try_into().unwrap(),
            recipient:bytes[32..64].try_into().unwrap(),
            revision:u64::from_le_bytes(bytes[64..72].try_into().unwrap()),
            purpose,
        },binding:bytes[80..112].try_into().unwrap(),
            envelope_digest:bytes[112..144].try_into().unwrap()};
        // Re-encoding rejects all noncanonical magic, suite and reserved bytes.
        if m.encode()?.as_slice()!=bytes{return Err(Error::InvalidEnvelope);}
        Ok(m)
    }
    /// Prepare a detached record to sign, not an authorization to unlock.
    pub fn for_envelope(context:Context,binding:[u8;32],envelope:&[u8])->Result<Self,Error>{
        if envelope.len()!=ENVELOPE_BYTES || envelope[..80]!=context.header()?{
            return Err(Error::InvalidEnvelope);
        }
        let m=Self{context,binding,envelope_digest:digest(envelope)};
        m.encode()?;
        Ok(m)
    }
}

/// Independently authenticated, current selection. Never construct this
/// from the untrusted manifest itself. Its source must enforce freshness,
/// device identity and the precise digest, not only a revision counter.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CurrentSelection {
    pub context:Context,
    pub binding:[u8;32],
    pub manifest_digest:[u8;32],
}

/// A trusted custodian provides the private seed for a specific verified
/// recipient. Implementations must protect the seed separately from the
/// envelope, must not log it and must not silently fall back to a
/// classical-only wrapping mechanism. No production backend is implied.
/// The first profile allows one short-lived seed lease; a future HSM
/// implementation may instead perform decapsulation without exporting it.
pub trait SeedCustody {
    fn unlock_seed(&mut self,context:Context,binding:[u8;32])
        ->Result<Zeroizing<[u8;SEED_BYTES]>,Error>;
}

/// Verify current selection, canonical record, both signatures and the
/// exact envelope BEFORE asking the custodian for private material.
/// The caller supplies the dedicated provisioning keyring from trusted
/// configuration. Respect soso_firma::STACK (not a normal kernel stack).
pub fn open_authorized(selection:CurrentSelection,record:&[u8],signature:&[u8],
    envelope:&[u8],keys:&[Vec<u8>],custody:&mut impl SeedCustody)
    ->Result<Zeroizing<[u8;SECRET_BYTES]>,Error>{
    let m=Manifest::decode(record)?;
    if selection.manifest_digest==[0;32] || digest(record)!=selection.manifest_digest ||
        m.context!=selection.context || m.binding!=selection.binding ||
        !soso_firma::verify_secret_manifest(record,signature,keys) {
        return Err(Error::Authentication);
    }
    if envelope.len()!=ENVELOPE_BYTES || envelope[..80]!=m.context.header()? ||
        digest(envelope)!=m.envelope_digest{
        return Err(Error::Authentication);
    }
    let seed=custody.unlock_seed(m.context,m.binding)?;
    crate::open(&seed,m.context,m.envelope_digest,envelope)
}
