//! Boot keyring: the bootstrap secrets of the eleven custodians, encrypted
//! under one random key which has two kinds of lock. TPM slots open it without
//! questions while the machine boots the measured software; the recovery key,
//! kept by its owner outside the machine, opens it when they do not.
//!
//! The keyring is public ciphertext and may sit beside the boot files. It does
//! not prove its own freshness: an older copy opens with the older software it
//! was sealed to. It is only as good as the measurement: a PCR set that does
//! not cover the kernel would hand the secrets to any kernel.
//! Nothing here runs at boot yet.
extern crate alloc;
use alloc::{string::String,vec::Vec};
use aes_gcm::{Aes256Gcm,Nonce,Tag,aead::{AeadInPlace,KeyInit}};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;
use crate::{Error,digest,random,tpm_authority::Transport,
    encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets};

pub mod tpm;
use tpm::{Pcrs,Sealed};

const MAGIC:&[u8;8]=b"SOSOBK01";
pub const KEYRING_BYTES:usize=4096;
/// The running software and the one an update is about to boot.
pub const TPM_SLOTS:usize=2;
const CUSTODIANS:usize=11;
const SECRETS:usize=CUSTODIANS*64;
/// Magic, device, binding and generation: authenticated with every box.
const HEADER:usize=64;
/// Salt, nonce and tag around each ciphertext.
const BOX:usize=32+12+16;
const RECOVERY_AT:usize=HEADER+BOX+SECRETS;
const SLOTS_AT:usize=RECOVERY_AT+BOX+32;
const SLOT:usize=BOX+32+4+32+2+tpm::PUBLIC_MAX+2+tpm::PRIVATE_MAX;
const END:usize=SLOTS_AT+TPM_SLOTS*SLOT;
const CHECK_AT:usize=KEYRING_BYTES-32;
const _:()=assert!(END<=CHECK_AT);

/// What the custody media need, in their own order.
pub struct BootSecrets{
    pub base:[BootstrapSecrets;9],
    pub inventory:BootstrapSecrets,
    pub selector:BootstrapSecrets,
}
impl BootSecrets{
    fn encode(&self)->Result<Zeroizing<Vec<u8>>,Error>{
        let mut out=buffer(SECRETS)?;
        for s in self.base.iter().chain([&self.inventory,&self.selector]){
            out.extend_from_slice(&s.auth[..]);out.extend_from_slice(&s.protector[..]);
        }
        let parts:Vec<&[u8]>=out.chunks_exact(32).collect();
        // The custody media refuse shared secrets: do not store them either.
        if parts.iter().enumerate().any(|(i,p)|p.iter().all(|&b|b==0) || parts[..i].contains(p)){
            return Err(Error::InvalidKey);
        }
        drop(parts);Ok(out)
    }
    fn decode(bytes:&[u8])->Self{
        let part=|i:usize|{
            let mut s=Zeroizing::new([0;32]);s.copy_from_slice(&bytes[i*32..(i+1)*32]);s};
        let one=|i:usize|BootstrapSecrets{auth:part(2*i),protector:part(2*i+1)};
        Self{base:core::array::from_fn(one),inventory:one(9),selector:one(10)}
    }
}

/// 256 random bits for a person to keep. Shown once and never stored.
pub struct RecoveryKey(Zeroizing<[u8;32]>);
const ALPHABET:&[u8;32]=b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const TEXT_SYMBOLS:usize=55;
impl RecoveryKey{
    fn generate()->Result<Self,Error>{
        let mut key=Zeroizing::new([0;32]);random(&mut key[..])?;Ok(Self(key))
    }
    fn checksum(key:&[u8;32])->[u8;2]{
        let mut input=Zeroizing::new([0;64]);
        input[..24].copy_from_slice(b"soso recovery key check\0");input[32..].copy_from_slice(key);
        let d=digest(&input[..]);[d[0],d[1]]
    }
    /// Eleven groups of five symbols without the ones people confuse.
    pub fn to_text(&self)->Zeroizing<String>{
        let mut bytes=Zeroizing::new([0u8;34]);
        bytes[..32].copy_from_slice(&self.0[..]);bytes[32..].copy_from_slice(&Self::checksum(&self.0));
        let mut out=Zeroizing::new(String::with_capacity(TEXT_SYMBOLS+10));
        let (mut acc,mut bits,mut n)=(0u32,0,0);
        let mut push=|v:u32|{
            if n>0 && n%5==0{out.push('-');}
            out.push(ALPHABET[(v&31) as usize] as char);n+=1;
        };
        for &b in bytes.iter(){
            acc=(acc<<8)|u32::from(b);bits+=8;
            while bits>=5{bits-=5;push(acc>>bits);}
            acc&=(1<<bits)-1;
        }
        push(acc<<(5-bits));
        out
    }
    /// A typing mistake is told apart from a key of another machine.
    pub fn parse(text:&str)->Result<Self,Error>{
        let mut bytes=Zeroizing::new([0u8;34]);
        let (mut acc,mut bits,mut n,mut symbols)=(0u32,0,0,0);
        for c in text.chars().filter(|c|*c!='-' && !c.is_whitespace()){
            let c=match c.to_ascii_uppercase(){'O'=>'0','I'|'L'=>'1',c=>c};
            let v=ALPHABET.iter().position(|&a|a as char==c).ok_or(Error::InvalidKey)?;
            symbols+=1;
            if symbols>TEXT_SYMBOLS{return Err(Error::InvalidKey);}
            acc=(acc<<5)|v as u32;bits+=5;
            if bits>=8{bits-=8;bytes[n]=(acc>>bits) as u8;n+=1;}
            acc&=(1<<bits)-1;
        }
        let mut key=Zeroizing::new([0;32]);key.copy_from_slice(&bytes[..32]);
        if symbols!=TEXT_SYMBOLS || acc!=0 || Self::checksum(&key)[..]!=bytes[32..]{
            return Err(Error::InvalidKey);
        }
        Ok(Self(key))
    }
}

/// A recovery key while somebody types it. Its memory is reserved once, so no
/// copy is left behind by growing.
pub struct TypedKey(Zeroizing<String>);
impl TypedKey{
    pub const GROUPS:usize=TEXT_SYMBOLS/5;
    /// Room for any separators.
    const MAX:usize=2*TEXT_SYMBOLS;
    pub fn new()->Result<Self,Error>{
        let mut text=String::new();
        text.try_reserve_exact(Self::MAX).map_err(|_|Error::InvalidContext)?;
        Ok(Self(Zeroizing::new(text)))
    }
    /// `false`: not taken, because it is not printable or there is no room.
    pub fn push(&mut self,byte:u8)->bool{
        let ok=matches!(byte,b' '..=b'~') && self.0.len()<Self::MAX;
        if ok{self.0.push(char::from(byte));}
        ok
    }
    /// `false`: there was nothing to erase.
    pub fn erase(&mut self)->bool{self.0.pop().is_some()}
    pub fn finish(self)->Result<RecoveryKey,Error>{RecoveryKey::parse(&self.0)}
}

fn buffer(n:usize)->Result<Zeroizing<Vec<u8>>,Error>{
    let mut v=Vec::new();v.try_reserve_exact(n).map_err(|_|Error::InvalidContext)?;
    Ok(Zeroizing::new(v))
}
fn cipher(secret:&[u8;32],salt:&[u8],label:&[u8])->Result<Aes256Gcm,Error>{
    let mut key=Zeroizing::new([0u8;32]);
    Hkdf::<Sha256>::new(Some(salt),secret).expand_multi_info(
        &[b"soso boot keyring v1\0",label],&mut key[..]).map_err(|_|Error::InvalidKey)?;
    Aes256Gcm::new_from_slice(&key[..]).map_err(|_|Error::InvalidKey)
}
/// salt || nonce || ciphertext || tag, each under its own derived key.
fn lock(secret:&[u8;32],label:&[u8],header:&[u8],plain:&[u8],out:&mut [u8])->Result<(),Error>{
    if out.len()!=plain.len()+BOX{return Err(Error::InvalidContext);}
    let (salt,rest)=out.split_at_mut(32);let (nonce,rest)=rest.split_at_mut(12);
    let (body,tag)=rest.split_at_mut(plain.len());
    random(salt)?;random(nonce)?;body.copy_from_slice(plain);
    let t=cipher(secret,salt,label)?.encrypt_in_place_detached(Nonce::from_slice(nonce),header,body)
        .map_err(|_|Error::InvalidEnvelope)?;
    tag.copy_from_slice(&t);Ok(())
}
fn unlock(secret:&[u8;32],label:&[u8],header:&[u8],sealed:&[u8])->Result<Zeroizing<Vec<u8>>,Error>{
    let n=sealed.len().checked_sub(BOX).ok_or(Error::InvalidEnvelope)?;
    let (salt,rest)=sealed.split_at(32);let (nonce,rest)=rest.split_at(12);
    let (body,tag)=rest.split_at(n);
    let mut out=buffer(n)?;out.extend_from_slice(body);
    cipher(secret,salt,label)?.decrypt_in_place_detached(Nonce::from_slice(nonce),header,
        &mut out[..],Tag::from_slice(tag)).map_err(|_|Error::Authentication)?;
    Ok(out)
}
fn key32(bytes:&[u8])->Result<Zeroizing<[u8;32]>,Error>{
    if bytes.len()!=32{return Err(Error::InvalidEnvelope);}
    let mut k=Zeroizing::new([0;32]);k.copy_from_slice(bytes);Ok(k)
}

pub struct Keyring{bytes:Vec<u8>}
impl Keyring{
    /// `binding` is the independently authorized commitment of the custody
    /// media. The keyring starts with the recovery key as its only lock.
    pub fn create(device:[u8;16],binding:[u8;32],generation:u64,secrets:&BootSecrets)
        ->Result<(Self,Unlocked,RecoveryKey),Error>{
        if device==[0;16] || binding==[0;32] || generation==0{return Err(Error::InvalidContext);}
        let mut bytes=Vec::new();
        bytes.try_reserve_exact(KEYRING_BYTES).map_err(|_|Error::InvalidContext)?;
        bytes.resize(KEYRING_BYTES,0);
        bytes[..8].copy_from_slice(MAGIC);bytes[8..24].copy_from_slice(&device);
        bytes[24..56].copy_from_slice(&binding);bytes[56..64].copy_from_slice(&generation.to_le_bytes());
        let mut key=Zeroizing::new([0;32]);random(&mut key[..])?;
        let mut ring=Self{bytes};
        let header=ring.header();
        lock(&key,b"secrets",&header,&secrets.encode()?,&mut ring.bytes[HEADER..RECOVERY_AT])?;
        let unlocked=Unlocked{header,key};
        let recovery=unlocked.replace_recovery(&mut ring)?;
        Ok((ring,unlocked,recovery))
    }
    pub fn encode(&self)->&[u8]{&self.bytes}
    /// The checksum only finds damage; the boxes authenticate their contents.
    /// Pass the identity the caller already trusts.
    pub fn decode(bytes:&[u8],device:[u8;16],binding:[u8;32])->Result<Self,Error>{
        if bytes.len()!=KEYRING_BYTES || &bytes[..8]!=MAGIC ||
            digest(&bytes[..CHECK_AT])[..]!=bytes[CHECK_AT..] ||
            bytes[END..CHECK_AT].iter().any(|&b|b!=0){return Err(Error::InvalidEnvelope);}
        if device==[0;16] || binding==[0;32] || bytes[8..24]!=device || bytes[24..56]!=binding ||
            bytes[56..64]==[0;8]{return Err(Error::Authentication);}
        let mut copy=Vec::new();
        copy.try_reserve_exact(KEYRING_BYTES).map_err(|_|Error::InvalidContext)?;
        copy.extend_from_slice(bytes);
        let ring=Self{bytes:copy};
        for i in 0..TPM_SLOTS{ring.slot(i)?;}
        Ok(ring)
    }
    fn header(&self)->[u8;HEADER]{
        let mut h=[0;HEADER];h.copy_from_slice(&self.bytes[..HEADER]);h
    }
    fn seal_checksum(&mut self){
        let d=digest(&self.bytes[..CHECK_AT]);self.bytes[CHECK_AT..].copy_from_slice(&d);
    }
    fn slot_range(i:usize)->Result<core::ops::Range<usize>,Error>{
        if i>=TPM_SLOTS{return Err(Error::InvalidContext);}
        Ok(SLOTS_AT+i*SLOT..SLOTS_AT+(i+1)*SLOT)
    }
    /// Wrapped key and sealed object of a used slot.
    fn slot(&self,i:usize)->Result<Option<(&[u8],Sealed)>,Error>{
        let s=&self.bytes[Self::slot_range(i)?];
        if s.iter().all(|&b|b==0){return Ok(None);}
        let (wrapped,s)=s.split_at(BOX+32);
        let mask=u32::from_le_bytes(s[..4].try_into().unwrap());
        let pcr_digest=s[4..36].try_into().unwrap();
        let blob=|at:usize,max:usize|->Result<Vec<u8>,Error>{
            let n=usize::from(u16::from_le_bytes(s[at..at+2].try_into().unwrap()));
            if n==0 || n>max || s[at+2+n..at+2+max].iter().any(|&b|b!=0){return Err(Error::InvalidEnvelope);}
            Ok(s[at+2..at+2+n].to_vec())
        };
        let sealed=Sealed{mask,pcr_digest,public:blob(36,tpm::PUBLIC_MAX)?,
            private:blob(38+tpm::PUBLIC_MAX,tpm::PRIVATE_MAX)?};
        sealed.check()?;
        Ok(Some((wrapped,sealed)))
    }
    pub fn tpm_slot_used(&self,i:usize)->Result<bool,Error>{Ok(self.slot(i)?.is_some())}
    /// A slot of software which must not open the disk any more.
    pub fn clear_tpm_slot(&mut self,i:usize)->Result<(),Error>{
        self.bytes[Self::slot_range(i)?].fill(0);self.seal_checksum();Ok(())
    }
    fn opened(&self,key:Zeroizing<[u8;32]>)->Result<(Unlocked,BootSecrets),Error>{
        let header=self.header();
        let plain=unlock(&key,b"secrets",&header,&self.bytes[HEADER..RECOVERY_AT])?;
        Ok((Unlocked{header,key},BootSecrets::decode(&plain)))
    }
    pub fn unlock_with_recovery(&self,recovery:&RecoveryKey)->Result<(Unlocked,BootSecrets),Error>{
        let key=unlock(&recovery.0,b"recovery",&self.header(),&self.bytes[RECOVERY_AT..SLOTS_AT])?;
        self.opened(key32(&key)?)
    }
    /// Only slots sealed to the software measured now are tried. An error
    /// means asking for the recovery key, never a weaker path.
    pub fn unlock_with_tpm<T:Transport>(&self,transport:&mut T)->Result<(Unlocked,BootSecrets),Error>{
        for i in 0..TPM_SLOTS{
            let Some((wrapped,sealed))=self.slot(i)? else{continue;};
            if Pcrs::read(transport,sealed.mask)?.digest()!=sealed.pcr_digest{continue;}
            let secret=tpm::unseal(transport,&sealed)?;
            let key=unlock(&secret,&[b't',i as u8],&self.header(),wrapped)?;
            return self.opened(key32(&key)?);
        }
        Err(Error::Authentication)
    }
}

/// Proof that the keyring was opened: may change its locks.
pub struct Unlocked{header:[u8;HEADER],key:Zeroizing<[u8;32]>}
impl Unlocked{
    fn check(&self,ring:&Keyring)->Result<(),Error>{
        // Two keyrings may share a header: only the key tells them apart, and
        // a lock with the wrong key inside would be found too late.
        if ring.header()!=self.header{return Err(Error::Authentication);}
        unlock(&self.key,b"secrets",&self.header,&ring.bytes[HEADER..RECOVERY_AT]).map(|_|())
    }
    /// The previous recovery key stops opening this copy of the keyring.
    pub fn replace_recovery(&self,ring:&mut Keyring)->Result<RecoveryKey,Error>{
        self.check(ring)?;
        let recovery=RecoveryKey::generate()?;
        let mut sealed=[0;BOX+32];
        lock(&recovery.0,b"recovery",&self.header,&self.key[..],&mut sealed)?;
        ring.bytes[RECOVERY_AT..SLOTS_AT].copy_from_slice(&sealed);ring.seal_checksum();
        Ok(recovery)
    }
    /// Seal to these measurements: those of now, or those predicted for the
    /// next software before its first boot. The slot changes only on success.
    pub fn enroll_tpm<T:Transport>(&self,ring:&mut Keyring,i:usize,transport:&mut T,pcrs:&Pcrs)
        ->Result<(),Error>{
        self.check(ring)?;
        let range=Keyring::slot_range(i)?;
        let mut secret=Zeroizing::new([0;32]);random(&mut secret[..])?;
        let sealed=tpm::seal(transport,pcrs,&secret)?;
        let mut slot=[0u8;SLOT];
        lock(&secret,&[b't',i as u8],&self.header,&self.key[..],&mut slot[..BOX+32])?;
        let s=&mut slot[BOX+32..];
        s[..4].copy_from_slice(&sealed.mask.to_le_bytes());s[4..36].copy_from_slice(&sealed.pcr_digest);
        for (at,blob) in [(36,&sealed.public),(38+tpm::PUBLIC_MAX,&sealed.private)]{
            s[at..at+2].copy_from_slice(&(blob.len() as u16).to_le_bytes());
            s[at+2..at+2+blob.len()].copy_from_slice(blob);
        }
        ring.bytes[range].copy_from_slice(&slot);ring.seal_checksum();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests{
    use super::*;
    pub(crate) fn secrets()->BootSecrets{
        let one=|i:usize|BootstrapSecrets{auth:Zeroizing::new(digest(&[i as u8,1])),
            protector:Zeroizing::new(digest(&[i as u8,2]))};
        BootSecrets{base:core::array::from_fn(one),inventory:one(9),selector:one(10)}
    }
    pub(crate) fn same(a:&BootSecrets,b:&BootSecrets)->bool{
        a.encode().unwrap()[..]==b.encode().unwrap()[..]
    }
    /// Ask the TPM for a slot without looking at the measurements first.
    pub(crate) fn forced_unseal<T:Transport>(ring:&Keyring,i:usize,t:&mut T)->Result<(),Error>{
        let (_,sealed)=ring.slot(i)?.unwrap();tpm::unseal(t,&sealed).map(|_|())
    }
    #[test]
    fn recovery_text_survives_people_and_rejects_mistakes(){
        let key=RecoveryKey(Zeroizing::new(digest(b"key")));
        let text=key.to_text();
        assert_eq!(text.len(),65);
        assert_eq!(text.split('-').count(),11);
        let typed=text.to_lowercase().replace('-'," ").replace('0',"o").replace('1',"l");
        for t in [text.as_str(),typed.as_str()]{assert!(RecoveryKey::parse(t).unwrap().0==key.0);}
        // Any single wrong symbol, apart from the checksum's own odds.
        let mut accepted=0;
        for i in 0..text.len(){
            let old=text.as_bytes()[i];
            if old==b'-'{continue;}
            let mut wrong=text.as_bytes().to_vec();wrong[i]=if old==b'7'{b'8'}else{b'7'};
            accepted+=usize::from(RecoveryKey::parse(core::str::from_utf8(&wrong).unwrap()).is_ok());
        }
        assert_eq!(accepted,0);
        for t in ["",&text[..64],"U0000"]{assert!(RecoveryKey::parse(t).is_err());}
        let mut long=String::from(text.as_str());long.push('0');
        assert!(RecoveryKey::parse(&long).is_err());
    }
    #[test]
    fn typed_key_is_corrected_and_bounded(){
        let key=RecoveryKey(Zeroizing::new(digest(b"typed")));
        let mut typed=TypedKey::new().unwrap();
        assert!(!typed.erase() && !typed.push(0x1b) && !typed.push(0xc3));
        for b in key.to_text().bytes(){
            assert!(typed.push(b'x') && typed.erase() && typed.push(b));
        }
        assert!(typed.finish().unwrap().0==key.0);
        let mut long=TypedKey::new().unwrap();
        assert_eq!((0..500).filter(|_|long.push(b'7')).count(),TypedKey::MAX);
        assert!(long.finish().is_err());
        let mut other=TypedKey::new().unwrap();
        let start=other.0.as_ptr();
        while other.push(b'7'){}
        assert!(other.0.as_ptr()==start);
        assert!(matches!(TypedKey::new().unwrap().finish(),Err(Error::InvalidKey)));
    }
    #[test]
    fn recovery_key_opens_only_its_own_keyring(){
        let original=secrets();
        let (mut ring,unlocked,recovery)=Keyring::create([1;16],[2;32],1,&original).unwrap();
        let read=Keyring::decode(ring.encode(),[1;16],[2;32]).unwrap();
        assert!(same(&read.unlock_with_recovery(&recovery).unwrap().1,&original));
        assert!(Keyring::decode(ring.encode(),[3;16],[2;32]).is_err());
        assert!(Keyring::decode(ring.encode(),[1;16],[3;32]).is_err());
        let (other,foreign,wrong)=Keyring::create([1;16],[2;32],2,&original).unwrap();
        assert!(read.unlock_with_recovery(&wrong).is_err());
        assert!(other.unlock_with_recovery(&recovery).is_err());
        assert!(foreign.replace_recovery(&mut ring).is_err());
        let (_,twin,_)=Keyring::create([1;16],[2;32],1,&original).unwrap();
        assert!(twin.replace_recovery(&mut ring).is_err());
        let next=unlocked.replace_recovery(&mut ring).unwrap();
        assert!(ring.unlock_with_recovery(&recovery).is_err());
        assert!(same(&ring.unlock_with_recovery(&next).unwrap().1,&original));
    }
    #[test]
    fn damaged_or_rewritten_keyrings_are_refused(){
        let (ring,_,recovery)=Keyring::create([1;16],[2;32],1,&secrets()).unwrap();
        for at in [0,9,30,60,HEADER,HEADER+50,RECOVERY_AT,RECOVERY_AT+50,SLOTS_AT,END,CHECK_AT]{
            let mut bytes=ring.encode().to_vec();bytes[at]^=1;
            assert!(Keyring::decode(&bytes,[1;16],[2;32]).is_err(),"accepted byte {at}");
            // An attacker can fix the checksum, but not the boxes.
            if (HEADER..SLOTS_AT).contains(&at) || at==60{
                let d=digest(&bytes[..CHECK_AT]);bytes[CHECK_AT..].copy_from_slice(&d);
                assert!(Keyring::decode(&bytes,[1;16],[2;32]).unwrap()
                    .unlock_with_recovery(&recovery).is_err(),"opened with byte {at} changed");
            }
        }
    }
    #[test]
    fn shared_or_empty_secrets_are_refused(){
        let mut s=secrets();s.selector.auth=Zeroizing::new(*s.base[0].protector);
        assert!(Keyring::create([1;16],[2;32],1,&s).is_err());
        let mut s=secrets();s.inventory.auth=Zeroizing::new([0;32]);
        assert!(Keyring::create([1;16],[2;32],1,&s).is_err());
        assert!(Keyring::create([1;16],[2;32],0,&secrets()).is_err());
    }
}
