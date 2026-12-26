//! Experimental offline secret wrapping: ML-KEM-1024 + HKDF-SHA256 +
//! AES-256-GCM. This is not a filesystem encryption format or a TPM
//! transport. Public-key encryption alone does not authenticate a sender.
//! The expected envelope digest and recipient binding MUST be obtained
//! from an independent authenticated, freshness-protected authority.
#![no_std]
#![forbid(unsafe_code)]

pub mod authority;

use aes_gcm::{Aes256Gcm,Nonce,Tag,aead::{AeadInPlace,KeyInit}};
use hkdf::Hkdf;
use ml_kem::{B32,Ciphertext,DecapsulationKey,KeyExport,MlKem1024,Seed,
    kem::{Decapsulate,EncapsulationKey}};
use sha2::{Digest,Sha256};
use zeroize::{Zeroize,Zeroizing};

const MAGIC:&[u8;8]=b"SOSOPQ01";
const SUITE:u16=1;
const DOMAIN:&[u8]=b"soso: secret envelope v1 ml-kem-1024 hkdf-sha256 aes-256-gcm";
pub const PUBLIC_KEY_BYTES:usize=1568;
pub const KEM_BYTES:usize=1568;
pub const SEED_BYTES:usize=64;
pub const SECRET_BYTES:usize=32;
const HEADER:usize=80;
const NONCE_END:usize=HEADER+12;
const AAD_END:usize=NONCE_END+KEM_BYTES;
const TAG_START:usize=AAD_END+SECRET_BYTES;
pub const ENVELOPE_BYTES:usize=TAG_START+16;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Error { Entropy, InvalidContext, InvalidKey, InvalidEnvelope, Authentication }

/// Separate purposes even when a device and recipient are the same.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u32)]
pub enum Purpose { TpmNvAuth=1, DataKey=2 }

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Context {
    pub device:[u8;16],
    pub recipient:[u8;32],
    pub revision:u64,
    pub purpose:Purpose,
}
impl Context {
    fn header(self)->Result<[u8;HEADER],Error>{
        if self.device==[0;16] || self.recipient==[0;32] || self.revision==0 {
            return Err(Error::InvalidContext);
        }
        let mut out=[0;HEADER];
        out[..8].copy_from_slice(MAGIC);
        out[8..10].copy_from_slice(&SUITE.to_le_bytes());
        out[16..32].copy_from_slice(&self.device);
        out[32..64].copy_from_slice(&self.recipient);
        out[64..72].copy_from_slice(&self.revision.to_le_bytes());
        out[72..76].copy_from_slice(&(self.purpose as u32).to_le_bytes());
        Ok(out)
    }
}

pub fn digest(bytes:&[u8])->[u8;32]{Sha256::digest(bytes).into()}

fn random(out:&mut [u8])->Result<(),Error>{
    getrandom::getrandom(out).map_err(|_|Error::Entropy)?;
    if out.iter().all(|&b|b==0){return Err(Error::Entropy);}
    Ok(())
}

/// Generate offline using the host OS CSPRNG. The 64-byte private seed
/// must itself be independently protected; never save it beside the envelope.
pub fn generate_seed()->Result<Zeroizing<[u8;SEED_BYTES]>,Error>{
    let mut seed=Zeroizing::new([0;SEED_BYTES]);
    random(&mut seed[..])?;
    Ok(seed)
}
fn decapsulation(seed:&[u8;SEED_BYTES])->Result<DecapsulationKey<MlKem1024>,Error>{
    if seed==&[0;SEED_BYTES]{return Err(Error::InvalidKey);}
    Ok(DecapsulationKey::from_seed(Seed::from(*seed)))
}
pub fn public_key(seed:&[u8;SEED_BYTES])->Result<[u8;PUBLIC_KEY_BYTES],Error>{
    Ok(decapsulation(seed)?.encapsulation_key().to_bytes().into())
}

fn key(shared:&[u8],aad:&[u8])->Result<Zeroizing<[u8;32]>,Error>{
    let salt=digest(aad);
    let mut key=Zeroizing::new([0;32]);
    Hkdf::<Sha256>::new(Some(&salt),shared)
        .expand(DOMAIN,&mut key[..]).map_err(|_|Error::Authentication)?;
    Ok(key)
}

/// Wrap one 256-bit secret with fresh KEM randomness and a fresh GCM nonce.
/// Do not interpret the resulting digest as an authorization by itself.
pub fn seal(public:&[u8;PUBLIC_KEY_BYTES],ctx:Context,secret:&[u8;SECRET_BYTES])
    ->Result<[u8;ENVELOPE_BYTES],Error>{
    let header=ctx.header()?;
    if digest(public)!=ctx.recipient || secret==&[0;SECRET_BYTES]{
        return Err(Error::InvalidKey);
    }
    let encoded=public.as_slice().try_into().map_err(|_|Error::InvalidKey)?;
    let ek=EncapsulationKey::<MlKem1024>::new(encoded).map_err(|_|Error::InvalidKey)?;
    let mut m=B32::default();
    let result=random(m.as_mut_slice());
    if let Err(e)=result {m.as_mut_slice().zeroize();return Err(e);}
    let (ciphertext,mut shared)=ek.encapsulate_deterministic(&m);
    m.as_mut_slice().zeroize();
    let mut out=[0;ENVELOPE_BYTES];
    out[..HEADER].copy_from_slice(&header);
    let nonce_result=random(&mut out[HEADER..NONCE_END]);
    if let Err(e)=nonce_result {shared.as_mut_slice().zeroize();return Err(e);}
    out[NONCE_END..AAD_END].copy_from_slice(ciphertext.as_slice());
    let derived=key(shared.as_slice(),&out[..AAD_END]);
    shared.as_mut_slice().zeroize();
    let derived=derived?;
    let cipher=Aes256Gcm::new_from_slice(&derived[..]).map_err(|_|Error::Authentication)?;
    let mut payload=Zeroizing::new(*secret);
    let tag=cipher.encrypt_in_place_detached(Nonce::from_slice(&out[HEADER..NONCE_END]),
        &out[..AAD_END],&mut payload[..]).map_err(|_|Error::Authentication)?;
    out[AAD_END..TAG_START].copy_from_slice(&payload[..]);
    out[TAG_START..].copy_from_slice(&tag);
    Ok(out)
}

/// Unwrap only the exact independently authorized envelope and context.
/// The authority must ensure freshness: an old correctly encrypted
/// envelope is not necessarily the currently permitted one.
pub fn open(seed:&[u8;SEED_BYTES],ctx:Context,expected_digest:[u8;32],bytes:&[u8])
    ->Result<Zeroizing<[u8;SECRET_BYTES]>,Error>{
    let header=ctx.header()?;
    if bytes.len()!=ENVELOPE_BYTES || bytes[..HEADER]!=header{
        return Err(Error::InvalidEnvelope);
    }
    if digest(bytes)!=expected_digest{return Err(Error::Authentication);}
    let dk=decapsulation(seed)?;
    if digest(dk.encapsulation_key().to_bytes().as_slice())!=ctx.recipient {
        return Err(Error::InvalidKey);
    }
    let ct:&Ciphertext<MlKem1024>=bytes[NONCE_END..AAD_END].try_into()
        .map_err(|_|Error::InvalidEnvelope)?;
    let mut shared=dk.decapsulate(ct);
    let derived=key(shared.as_slice(),&bytes[..AAD_END]);
    shared.as_mut_slice().zeroize();
    let derived=derived?;
    let cipher=Aes256Gcm::new_from_slice(&derived[..]).map_err(|_|Error::Authentication)?;
    let mut plain=Zeroizing::new([0;SECRET_BYTES]);
    plain.copy_from_slice(&bytes[AAD_END..TAG_START]);
    cipher.decrypt_in_place_detached(Nonce::from_slice(&bytes[HEADER..NONCE_END]),
        &bytes[..AAD_END],&mut plain[..],Tag::from_slice(&bytes[TAG_START..]))
        .map_err(|_|Error::Authentication)?;
    if plain[..]==[0;SECRET_BYTES]{return Err(Error::InvalidKey);}
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture()->([u8;64],[u8;1568],Context){
        let seed=[7;64];
        let public=public_key(&seed).unwrap();
        let ctx=Context{device:[9;16],recipient:digest(&public),
            revision:1,purpose:Purpose::TpmNvAuth};
        (seed,public,ctx)
    }
    #[test]
    fn envelope_roundtrip_uses_fresh_randomness(){
        let (seed,public,ctx)=fixture();
        let a=seal(&public,ctx,&[42;32]).unwrap();
        let b=seal(&public,ctx,&[42;32]).unwrap();
        assert_ne!(a,b);
        assert_ne!(&a[NONCE_END..AAD_END],&b[NONCE_END..AAD_END]);
        assert_eq!(&open(&seed,ctx,digest(&a),&a).unwrap()[..],&[42;32]);
        assert_eq!(&open(&seed,ctx,digest(&b),&b).unwrap()[..],&[42;32]);
        assert_ne!(&a[AAD_END..TAG_START],&[42;32]);
    }
    #[test]
    fn refuses_wrong_recipient_context_revision_and_downgrade(){
        let (seed,public,ctx)=fixture();
        let a=seal(&public,ctx,&[42;32]).unwrap();
        let authorized=digest(&a);
        for changed in [Context{device:[8;16],..ctx},
            Context{revision:2,..ctx},Context{purpose:Purpose::DataKey,..ctx},
            Context{recipient:[3;32],..ctx}]{
            assert!(open(&seed,changed,authorized,&a).is_err());
        }
        assert!(open(&[8;64],ctx,authorized,&a).is_err());
        assert!(seal(&public,Context{revision:0,..ctx},&[42;32]).is_err());
        assert!(seal(&public,Context{recipient:[3;32],..ctx},&[42;32]).is_err());
        assert!(seal(&public,ctx,&[0;32]).is_err());
        assert!(public_key(&[0;64]).is_err());
        for i in [0,8,10,76]{
            let mut changed=a;
            changed[i]^=1;
            assert!(open(&seed,ctx,digest(&changed),&changed).is_err());
        }
        for n in 0..a.len(){assert!(open(&seed,ctx,authorized,&a[..n]).is_err());}
    }
    #[test]
    fn authenticated_digest_rejects_replacement_even_by_public_key_holder(){
        let (seed,public,ctx)=fixture();
        let a=seal(&public,ctx,&[42;32]).unwrap();
        let substitute=seal(&public,ctx,&[3;32]).unwrap();
        assert!(open(&seed,ctx,digest(&a),&substitute).is_err());
        // Valid KEM/AEAD is not sender authorization. Only an independently
        // trusted digest can authorize the substitute.
        assert_eq!(&open(&seed,ctx,digest(&substitute),&substitute).unwrap()[..],&[3;32]);
        // Even when the outer digest is recomputed, an altered nonce,
        // KEM ciphertext, encrypted secret or GCM tag must not decrypt.
        for i in [HEADER,NONCE_END,AAD_END,TAG_START,ENVELOPE_BYTES-1]{
            let mut changed=a;
            changed[i]^=1;
            assert!(open(&seed,ctx,digest(&changed),&changed).is_err());
        }
    }
}
