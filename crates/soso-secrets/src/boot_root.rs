//! What a machine needs to open its encrypted root at boot, kept in the last
//! blocks of the custody medium: a public descriptor and two copies of the
//! boot keyring.
//!
//! The descriptor is found on a disk and is not trusted by itself. Its digest
//! is the binding of the keyring, authenticated with the secrets, so only the
//! descriptor the keyring was made for gives a mount. Whoever can replace both
//! disks can install a whole volume of their own, sealed on this TPM; that
//! never opens the original one nor shows its secrets.
//! Opening is read only and refuses a volume with update history: finishing
//! or reverting an update at boot is not connected yet.
extern crate alloc;
use alloc::vec::Vec;
use block_dev::{BlockDevice,BLOCK_SIZE};
use crate::{Error,digest,ENVELOPE_BYTES,authority::MANIFEST_BYTES,
    block::{DataKey,Layout},boot_keyring::{BootSecrets,Keyring,RecoveryKey,Unlocked,KEYRING_BYTES},
    custody::publication::SignedEnvelope,nv_checkpoint::Domain,
    tpm_authority::{Channel,Client,Definition,Transport},
    encrypted_storage::{GenesisRequest,pooled::{relocation::{Config,inventory::recovery::Action},
        primary_mount::{AuthorityPlacement,Consumer,Profile,DOMAINS,
            ota::{Phase,Placement,ResultState,selector::Selector},
            provision::{keyring_commitment,AuthorizedConsumer,media::{CustodyPlacement,Media,
                ota::{self,selector}}}}}}};
use soso_storage_pool::device::lease::DynamicGeometry;

const MAGIC:&[u8;8]=b"SOSOBD01";
/// Reserved at the end of the custody medium, outside every custody range.
pub const AREA_BLOCKS:u64=32;
const DESCRIPTOR_BLOCKS:usize=30;
const COPIES:usize=2;
const _:()=assert!(DESCRIPTOR_BLOCKS+COPIES==AREA_BLOCKS as usize && KEYRING_BYTES==BLOCK_SIZE);
const MAX_KEYS:usize=4;
/// Seven NV credentials, DataKey, policy selector, inventory and selector.
const BUNDLES:usize=11;

/// One signed hybrid envelope, without its keyring of public keys.
pub struct Bundle{manifest:Vec<u8>,signature:Vec<u8>,envelope:Vec<u8>}
impl Bundle{
    pub fn new(s:&SignedEnvelope<'_>)->Self{
        Self{manifest:s.manifest.to_vec(),signature:s.signature.to_vec(),envelope:s.envelope.to_vec()}
    }
    fn view<'a>(&'a self,keys:&'a [Vec<u8>])->SignedEnvelope<'a>{
        SignedEnvelope{manifest:&self.manifest,signature:&self.signature,envelope:&self.envelope,keys}
    }
}

/// Public placement, pins, signatures and envelopes. No secret material.
pub struct Descriptor{
    pub profile:Profile,
    pub media:Media,
    pub inventory:ota::Extension,
    pub selector:selector::Extension,
    pub media_pin:[u8;32],
    pub inventory_pin:[u8;32],
    pub selector_pin:[u8;32],
    pub keys:Vec<Vec<u8>>,
    /// Hybrid signature of the mount policy.
    pub signature:Vec<u8>,
    pub bundles:[Bundle;BUNDLES],
}

struct Writer{out:Vec<u8>,device:[u8;16],tpm:[u8;32]}
impl Writer{
    fn bytes(&mut self,b:&[u8])->Result<(),Error>{
        self.out.try_reserve(b.len()).map_err(|_|Error::InvalidContext)?;
        self.out.extend_from_slice(b);Ok(())
    }
    fn exact(&mut self,b:&[u8],n:usize)->Result<(),Error>{
        if b.len()!=n{return Err(Error::InvalidContext);}self.bytes(b)
    }
    fn numbers(&mut self,n:&[u64])->Result<(),Error>{
        for n in n{self.bytes(&n.to_le_bytes())?;}Ok(())
    }
    /// The role gives the domain; device and TPM are common to all.
    fn definition(&mut self,d:&Definition,domain:Domain)->Result<(),Error>{
        if d.domain!=domain || d.device!=self.device || d.tpm_identity!=self.tpm ||
            !matches!(d.policy.len(),0|32){return Err(Error::InvalidContext);}
        self.bytes(&d.index.to_le_bytes())?;self.bytes(&d.name)?;
        self.bytes(&d.attributes.to_le_bytes())?;
        self.bytes(&[d.policy.len() as u8])?;self.bytes(&d.policy)
    }
    fn authority(&mut self,a:&AuthorityPlacement,domain:Domain)->Result<(),Error>{
        self.definition(&a.definition,domain)?;self.numbers(&[a.slot_start])?;self.bytes(&a.initial)
    }
    fn custody(&mut self,c:&CustodyPlacement)->Result<(),Error>{
        self.definition(&c.definition,Domain::Custody)?;
        self.numbers(&[c.provider_slot,c.seed_slot])?;
        self.bytes(&c.initial)?;self.bytes(&c.genesis_pin_digest)
    }
}
struct Reader<'a>{rest:&'a [u8],device:[u8;16],tpm:[u8;32]}
impl<'a> Reader<'a>{
    fn bytes(&mut self,n:usize)->Result<&'a [u8],Error>{
        if n>self.rest.len(){return Err(Error::InvalidEnvelope);}
        let (head,rest)=self.rest.split_at(n);self.rest=rest;Ok(head)
    }
    fn array<const N:usize>(&mut self)->Result<[u8;N],Error>{
        self.bytes(N)?.try_into().map_err(|_|Error::InvalidEnvelope)
    }
    fn number(&mut self)->Result<u64,Error>{Ok(u64::from_le_bytes(self.array()?))}
    fn definition(&mut self,domain:Domain)->Result<Definition,Error>{
        let index=u32::from_le_bytes(self.array()?);let name=self.array()?;
        let attributes=u32::from_le_bytes(self.array()?);
        let n=usize::from(self.array::<1>()?[0]);
        if !matches!(n,0|32){return Err(Error::InvalidEnvelope);}
        Ok(Definition{device:self.device,tpm_identity:self.tpm,domain,index,name,attributes,
            policy:self.bytes(n)?.to_vec()})
    }
    fn authority(&mut self,domain:Domain)->Result<AuthorityPlacement,Error>{
        Ok(AuthorityPlacement{definition:self.definition(domain)?,slot_start:self.number()?,
            initial:self.array()?})
    }
    fn custody(&mut self)->Result<CustodyPlacement,Error>{
        Ok(CustodyPlacement{definition:self.definition(Domain::Custody)?,
            provider_slot:self.number()?,seed_slot:self.number()?,
            initial:self.array()?,genesis_pin_digest:self.array()?})
    }
}
fn fixed<T,const N:usize>(mut f:impl FnMut(usize)->Result<T,Error>)->Result<[T;N],Error>{
    let mut v=Vec::new();v.try_reserve_exact(N).map_err(|_|Error::InvalidContext)?;
    for i in 0..N{v.push(f(i)?);}
    v.try_into().map_err(|_|Error::InvalidContext)
}

impl Descriptor{
    /// The reserved area must not be lent to any custodian.
    fn check_area(&self)->Result<(),Error>{
        let end=self.media.blocks.checked_sub(AREA_BLOCKS).ok_or(Error::InvalidContext)?;
        if self.custody_ranges().iter().any(|&(s,n)|s.checked_add(n).is_none_or(|e|e>end)){
            return Err(Error::InvalidContext);
        }
        Ok(())
    }
    /// Every block of the custody medium a recovery may read.
    pub fn custody_ranges(&self)->Vec<(u64,u64)>{
        self.media.ranges().into_iter().chain(self.extra_custody_ranges()).collect()
    }
    /// Those of the inventory and selector custodians.
    pub fn extra_custody_ranges(&self)->[(u64,u64);4]{
        let ([a,b],[c,d])=(self.inventory.ranges(),self.selector.ranges());[a,b,c,d]
    }
    pub fn encode(&self)->Result<Vec<u8>,Error>{
        self.check_area()?;
        let (p,c)=(&self.profile,&self.profile.config);
        let mut w=Writer{out:Vec::new(),device:c.request.device,tpm:self.media.selector.tpm_identity};
        let (device,tpm)=(w.device,w.tpm);
        w.bytes(MAGIC)?;w.bytes(&[0;4])?;w.bytes(&device)?;w.bytes(&tpm)?;
        w.bytes(&p.device)?;
        let [pool,journal]=p.geometry.ranges();
        w.numbers(&[p.geometry.device_blocks(),pool.0,pool.1,journal.0,journal.1])?;
        w.bytes(&c.source)?;w.bytes(&c.pool)?;w.bytes(&c.request.binding)?;
        w.numbers(&[c.request.key_epoch,c.request.physical_blocks,c.guarantee,c.floor])?;
        w.bytes(&[c.request.layout as u8])?;w.bytes(&p.transaction)?;
        for (a,domain) in p.authorities.iter().zip(DOMAINS){w.authority(a,domain)?;}
        let m=&self.media;
        w.bytes(&m.device)?;w.numbers(&[m.blocks,m.policy_slot])?;
        w.definition(&m.selector,Domain::PrimaryMountPolicy)?;
        for c in &m.custody{w.custody(c)?;}
        w.authority(&self.inventory.inventory.authority,Domain::OtaInventory)?;
        w.custody(&self.inventory.custody)?;
        w.authority(&self.selector.selector.authority,Domain::OtaAuxiliary)?;
        w.custody(&self.selector.custody)?;
        for pin in [&self.media_pin,&self.inventory_pin,&self.selector_pin]{w.bytes(pin)?;}
        if self.keys.is_empty() || self.keys.len()>MAX_KEYS{return Err(Error::InvalidContext);}
        w.bytes(&[self.keys.len() as u8])?;
        for k in &self.keys{w.exact(k,soso_firma::KEY)?;}
        w.exact(&self.signature,soso_firma::SIGNATURE)?;
        for b in &self.bundles{
            w.exact(&b.manifest,MANIFEST_BYTES)?;w.exact(&b.signature,soso_firma::SIGNATURE)?;
            w.exact(&b.envelope,ENVELOPE_BYTES)?;
        }
        if w.out.len()>DESCRIPTOR_BLOCKS*BLOCK_SIZE{return Err(Error::InvalidContext);}
        let n=w.out.len() as u32;w.out[8..12].copy_from_slice(&n.to_le_bytes());
        Ok(w.out)
    }
    /// Structure only. Trust comes from the keyring bound to these bytes and
    /// from the signatures and pins checked again by the mount.
    pub fn decode(bytes:&[u8])->Result<Self,Error>{
        let mut r=Reader{rest:bytes,device:[0;16],tpm:[0;32]};
        if r.bytes(8)?!=MAGIC || u32::from_le_bytes(r.array()?) as usize!=bytes.len(){
            return Err(Error::InvalidEnvelope);
        }
        r.device=r.array()?;r.tpm=r.array()?;
        let device=r.array()?;
        let [blocks,a,b,c,d]=fixed(|_|r.number())?;
        let geometry=DynamicGeometry::new(blocks,(a,b),(c,d)).map_err(|_|Error::InvalidEnvelope)?;
        let (source,pool,binding)=(r.array()?,r.array()?,r.array()?);
        let [key_epoch,physical_blocks,guarantee,floor]=fixed(|_|r.number())?;
        let layout=Layout::decode(r.array::<1>()?[0])?;
        let request=GenesisRequest{device:r.device,binding,key_epoch,layout,physical_blocks};
        let transaction=r.array()?;
        let authorities=fixed(|i|r.authority(DOMAINS[i]))?;
        let profile=Profile{device,geometry,config:Config{source,pool,request,guarantee,floor},
            transaction,authorities};
        let media=Media{device:r.array()?,blocks:r.number()?,policy_slot:r.number()?,
            selector:r.definition(Domain::PrimaryMountPolicy)?,custody:fixed(|_|r.custody())?};
        let inventory=ota::Extension{inventory:Placement{authority:r.authority(Domain::OtaInventory)?},
            custody:r.custody()?};
        let selector=selector::Extension{selector:Selector{authority:r.authority(Domain::OtaAuxiliary)?},
            custody:r.custody()?};
        let (media_pin,inventory_pin,selector_pin)=(r.array()?,r.array()?,r.array()?);
        let count=usize::from(r.array::<1>()?[0]);
        if count==0 || count>MAX_KEYS{return Err(Error::InvalidEnvelope);}
        let mut keys=Vec::new();
        for _ in 0..count{keys.push(r.bytes(soso_firma::KEY)?.to_vec());}
        let signature=r.bytes(soso_firma::SIGNATURE)?.to_vec();
        let bundles=fixed(|_|Ok(Bundle{manifest:r.bytes(MANIFEST_BYTES)?.to_vec(),
            signature:r.bytes(soso_firma::SIGNATURE)?.to_vec(),
            envelope:r.bytes(ENVELOPE_BYTES)?.to_vec()}))?;
        if !r.rest.is_empty(){return Err(Error::InvalidEnvelope);}
        let descriptor=Self{profile,media,inventory,selector,media_pin,inventory_pin,selector_pin,
            keys,signature,bundles};
        descriptor.check_area()?;
        Ok(descriptor)
    }

    /// Recover the eleven credentials and open the catalog. The caller holds
    /// both namespaces exclusively and has compared their real fingerprints
    /// with `profile.device` and `media.device`. The custody medium is never
    /// written, and the payload only when the consumer changes the root.
    pub fn mount<D:BlockDevice,P:BlockDevice,T:Transport,C:Consumer>(&self,custody:&mut D,
        payload:&mut P,transport:T,secrets:BootSecrets,consumer:&mut C)->Result<C::Output,Error>{
        let trusted=keyring_commitment(&self.keys)?;
        let base=core::array::from_fn(|i|self.bundles[i].view(&self.keys));
        let [bootstrap,inventory,selector]=core::array::from_fn(|i|self.bundles[8+i].view(&self.keys));
        selector::with_selector_media(&self.media,&self.profile,custody,self.media.device,self.media_pin,
            transport,secrets.base,&self.keys,trusted,&base,&bootstrap,&self.signature,
            ota::Recovery{extension:&self.inventory,authorized:self.inventory_pin,bundle:&inventory,
                secrets:secrets.inventory},
            selector::Recovery{extension:&self.selector,authorized:self.selector_pin,bundle:&selector,
                secrets:secrets.selector},
            &mut Mount{payload,consumer})
    }
}

struct Mount<'a,P,C>{payload:&'a mut P,consumer:&'a mut C}
impl<T:Transport,P:BlockDevice,C:Consumer> AuthorizedConsumer<T> for Mount<'_,P,C>{
    type Output=C::Output;
    fn consume(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,T>>;7],_:&DataKey)
        ->Result<Self::Output,Error>{Err(Error::Authentication)}
    fn consume_with_selector(&mut self,profile:&Profile,authorized:[u8;32],
        clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey,placement:&Placement,pin:[u8;32],
        inventory:&mut Client<Channel<'_,T>>,_:&Selector,_:[u8;32],
        _:&mut Client<Channel<'_,T>>)->Result<Self::Output,Error>{
        // An update in any state needs its own reconciliation first.
        match profile.ota_inventory_phase(&mut *self.payload,profile.device,authorized,clients,key,
            placement,pin,inventory,Phase::InspectRecovery)?{
            ResultState::Recovery(status) if status.action==Action::VerifyBaseline=>{},
            _=>return Err(Error::Authentication),
        }
        profile.with_mount(&mut *self.payload,profile.device,authorized,clients,key,&mut *self.consumer)
    }
}

/// The reserved blocks as read from a custody medium.
pub struct Area{bytes:Vec<u8>}
impl Area{
    /// Cheap look at the first block, to tell a medium without an area.
    pub fn present(first:&[u8])->bool{first.starts_with(MAGIC)}
    /// Both copies of the keyring are written equal.
    pub fn create(descriptor:&[u8],ring:&Keyring)->Result<Self,Error>{
        let d=Descriptor::decode(descriptor)?;
        Keyring::decode(ring.encode(),d.profile.config.request.device,digest(descriptor))?;
        let n=AREA_BLOCKS as usize*BLOCK_SIZE;
        let mut bytes=Vec::new();bytes.try_reserve_exact(n).map_err(|_|Error::InvalidContext)?;
        bytes.extend_from_slice(descriptor);bytes.resize(DESCRIPTOR_BLOCKS*BLOCK_SIZE,0);
        for _ in 0..COPIES{bytes.extend_from_slice(ring.encode());}
        Self::parse(bytes)
    }
    pub fn encode(&self)->&[u8]{&self.bytes}
    pub fn parse(bytes:Vec<u8>)->Result<Self,Error>{
        if bytes.len()!=AREA_BLOCKS as usize*BLOCK_SIZE || !Self::present(&bytes){
            return Err(Error::InvalidEnvelope);
        }
        let area=Self{bytes};area.descriptor()?;Ok(area)
    }
    fn descriptor(&self)->Result<&[u8],Error>{
        let n=u32::from_le_bytes(self.bytes[8..12].try_into().unwrap()) as usize;
        let space=&self.bytes[..DESCRIPTOR_BLOCKS*BLOCK_SIZE];
        if n<12 || n>space.len() || space[n..].iter().any(|&b|b!=0){return Err(Error::InvalidEnvelope);}
        Ok(&space[..n])
    }
    /// A damaged or older copy does not hide the other one.
    fn open(&self,mut unlock:impl FnMut(&Keyring)->Result<(Unlocked,BootSecrets),Error>)
        ->Result<(Descriptor,Unlocked,BootSecrets),Error>{
        let raw=self.descriptor()?;
        let descriptor=Descriptor::decode(raw)?;
        let (device,binding)=(descriptor.profile.config.request.device,digest(raw));
        for copy in self.bytes[DESCRIPTOR_BLOCKS*BLOCK_SIZE..].chunks_exact(KEYRING_BYTES){
            let Ok(ring)=Keyring::decode(copy,device,binding) else{continue;};
            if let Ok((unlocked,secrets))=unlock(&ring){return Ok((descriptor,unlocked,secrets));}
        }
        Err(Error::Authentication)
    }
    pub fn unlock_with_tpm<T:Transport>(&self,transport:&mut T)
        ->Result<(Descriptor,Unlocked,BootSecrets),Error>{
        self.open(|ring|ring.unlock_with_tpm(transport))
    }
    pub fn unlock_with_recovery(&self,key:&RecoveryKey)->Result<(Descriptor,Unlocked,BootSecrets),Error>{
        self.open(|ring|ring.unlock_with_recovery(key))
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    // The codec and the mount run on the emulator, with real definitions:
    // tpm_authority/swtpm_fixture/boot_root.rs.
    #[test]
    fn foreign_or_damaged_areas_are_refused(){
        let n=AREA_BLOCKS as usize*BLOCK_SIZE;
        for bytes in [Vec::new(),alloc::vec![0;n],alloc::vec![0xa5;n],MAGIC.to_vec()]{
            assert!(Area::parse(bytes).is_err());
        }
        for length in [0u32,11,12,13,4096,(DESCRIPTOR_BLOCKS*BLOCK_SIZE) as u32,u32::MAX]{
            for fill in [0u8,1,0xff]{
                let mut bytes=alloc::vec![fill;n];
                bytes[..8].copy_from_slice(MAGIC);bytes[8..12].copy_from_slice(&length.to_le_bytes());
                if let Ok(area)=Area::parse(bytes){
                    assert!(Descriptor::decode(area.descriptor().unwrap()).is_err());
                }
            }
        }
    }
}
