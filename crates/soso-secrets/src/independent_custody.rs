//! Offline independent custody provider. A dedicated NV index selects
//! the current encrypted root+pin, on separate custody media. The
//! protector and the custody index authValue must be supplied from
//! independent trusted provisioning, NOT from the root they protect.
//! No plaintext root is written to either disk. Physical separation,
//! secure protector storage, index ownership and exclusive access are
//! operational prerequisites; this is not a non-exportable HSM.
extern crate alloc;
use alloc::vec::Vec;
use crate::{Error,Purpose,digest,random,custody::{Root,BootstrapPin,BOOTSTRAP_PIN_BYTES,
    RECORD_BYTES,publication::{RootProvider,CustodySlots}},
    nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};
use aes_gcm::{Aes256Gcm,Nonce,Tag,aead::{AeadInPlace,KeyInit}};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;
use block_dev::{BlockDevice,BLOCK_SIZE};

const MAGIC:&[u8;8]=b"SOSOCR02";
const PIN_END:usize=8+BOOTSTRAP_PIN_BYTES;
const SALT_END:usize=PIN_END+32;
const NONCE_END:usize=SALT_END+12;
const SECRET_END:usize=NONCE_END+32;
const BYTES:usize=SECRET_END+16;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Config{
    pub device:[u8;16],
    pub purpose:Purpose,
    pub provisioning:[u8;32],
    pub provider_binding:[u8;32],
    pub initial:[u8;32],
    /// Digest of the exact independently authorized genesis bootstrap pin.
    pub genesis_pin_digest:[u8;32],
}

fn check_pin(config:Config,pin:BootstrapPin)->Result<(),Error>{
    pin.encode()?;
    if pin.binding.context.device!=config.device || pin.binding.provisioning!=config.provisioning
        || pin.binding.context.purpose!=config.purpose{
        return Err(Error::Authentication);
    }
    Ok(())
}

fn derive(protector:&[u8;32],config:Config,aad:&[u8])->Result<Zeroizing<[u8;32]>,Error>{
    let mut key=Zeroizing::new([0;32]);
    Hkdf::<Sha256>::new(Some(&aad[PIN_END..SALT_END]),protector)
        .expand_multi_info(&[b"soso: independent custody provider v1", &config.provider_binding,
            &digest(aad)],&mut key[..]).map_err(|_|Error::Authentication)?;
    Ok(key)
}

fn seal(config:Config,protector:&[u8;32],root:Root,pin:BootstrapPin)->Result<Vec<u8>,Error>{
    check_pin(config,pin)?;
    let mut secret=root.into_secret();
    if &*secret==protector{return Err(Error::InvalidKey);}
    let mut out=alloc::vec![0;BYTES];
    out[..8].copy_from_slice(MAGIC);
    out[8..PIN_END].copy_from_slice(&pin.encode()?);
    random(&mut out[PIN_END..SALT_END])?;
    random(&mut out[SALT_END..NONCE_END])?;
    let key=derive(protector,config,&out[..NONCE_END])?;
    let cipher=Aes256Gcm::new_from_slice(&key[..]).map_err(|_|Error::Authentication)?;
    let tag=cipher.encrypt_in_place_detached(Nonce::from_slice(&out[SALT_END..NONCE_END]),
        &out[..NONCE_END],&mut secret[..]).map_err(|_|Error::Authentication)?;
    out[NONCE_END..SECRET_END].copy_from_slice(&secret[..]);
    out[SECRET_END..].copy_from_slice(&tag);
    Ok(out)
}

fn open(config:Config,protector:&[u8;32],record:&Checkpoint)->Result<(Root,BootstrapPin),Error>{
    let bytes=&record.payload;
    if bytes.len()!=BYTES || &bytes[..8]!=MAGIC{return Err(Error::InvalidEnvelope);}
    let pin=BootstrapPin::decode(&bytes[8..PIN_END])?;
    check_pin(config,pin)?;
    if pin.binding.root_epoch!=record.revision{return Err(Error::Authentication);}
    let key=derive(protector,config,&bytes[..NONCE_END])?;
    let cipher=Aes256Gcm::new_from_slice(&key[..]).map_err(|_|Error::Authentication)?;
    let mut secret=Zeroizing::new([0;32]);
    secret.copy_from_slice(&bytes[NONCE_END..SECRET_END]);
    cipher.decrypt_in_place_detached(Nonce::from_slice(&bytes[SALT_END..NONCE_END]),
        &bytes[..NONCE_END],&mut secret[..],Tag::from_slice(&bytes[SECRET_END..]))
        .map_err(|_|Error::Authentication)?;
    if &*secret==protector{return Err(Error::InvalidKey);}
    Ok((Root::import(secret)?,pin))
}

pub struct Provider<'a,N,S>{
    journal:nv_checkpoint::Journal<'a,N,S>,
    config:Config,
    protector:Zeroizing<[u8;32]>,
    fenced:bool,
}
impl<'a,N:NvDigest,S:Slots> Provider<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,config:Config,
        protector:Zeroizing<[u8;32]>)->Result<Self,Error>{
        if journal.domain()!=Domain::Custody || journal.binding()!=config.provider_binding
            || config.device==[0;16] || config.provisioning==[0;32]
            || config.provider_binding==config.provisioning
            || config.initial==[0;32] || config.genesis_pin_digest==[0;32]
            || protector[..]==[0;32]
        {return Err(Error::InvalidContext);}
        Ok(Self{journal,config,protector,fenced:false})
    }
    fn selected(&mut self)->Result<Option<(Checkpoint,Root,BootstrapPin)>,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let Some(c)=self.journal.current_or_unused(self.config.initial)? else{return Ok(None);};
        let (root,pin)=open(self.config,&self.protector,&c)?;
        if c.revision==1 && digest(&pin.encode()?)!=self.config.genesis_pin_digest{
            return Err(Error::Authentication);
        }
        Ok(Some((c,root,pin)))
    }
}
impl<N:NvDigest,S:Slots> RootProvider for Provider<'_,N,S>{
    fn checkpoint_binding(&self)->Option<[u8;32]>{Some(self.config.provider_binding)}
    fn current(&mut self)->Result<Option<(Root,BootstrapPin)>,Error>{
        let result=self.selected().map(|selected|selected.map(|(_,root,pin)|(root,pin)));
        if result.is_err(){self.fenced=true;}
        result
    }
    fn compare_exchange(&mut self,old:Option<BootstrapPin>,root:Root,next:BootstrapPin)->Result<(),Error>{
        let result=(||{
            check_pin(self.config,next)?;
            let current=self.selected()?;
            match (&current,old){
                (None,None)=>{
                    if next.binding.root_epoch!=1
                        || digest(&next.encode()?)!=self.config.genesis_pin_digest{
                        return Err(Error::Authentication);
                    }
                },
                (Some((_,_,pin)),Some(expected)) if *pin==expected=>{
                    if expected.binding.root_epoch.checked_add(1)!=Some(next.binding.root_epoch)
                        || expected.binding.context!=next.binding.context
                        || expected.binding.provisioning!=next.binding.provisioning
                        || expected.manifest_digest!=next.manifest_digest{
                        return Err(Error::Authentication);
                    }
                },
                _=>return Err(Error::Authentication),
            }
            let candidate=Checkpoint{revision:next.binding.root_epoch,
                payload:seal(self.config,&self.protector,root,next)?};
            if let Some((c,_,_))=current{
                self.journal.compare_exchange(&c,&candidate)?;
            }else{
                self.journal.initialize(self.config.initial,&candidate)?;
            }
            if self.selected()?.map(|(_,_,pin)|pin)!=Some(next){return Err(Error::Authentication);}
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
}

/// Dedicated two-block region for encrypted recipient-seed records.
/// This must be disjoint from the provider's checkpoint slots.
pub struct BlockCustodySlots<'a,D>{device:&'a mut D}
impl<'a,D:BlockDevice> BlockCustodySlots<'a,D>{
    pub fn new(device:&'a mut D)->Result<Self,Error>{
        if device.block_count()!=2{return Err(Error::InvalidContext);}
        Ok(Self{device})
    }
}
impl<D:BlockDevice> CustodySlots for BlockCustodySlots<'_,D>{
    fn read(&mut self,slot:u8)->Result<[u8;RECORD_BYTES],Error>{
        if slot>1 || self.device.block_count()!=2{return Err(Error::InvalidContext);}
        let mut bytes=[0;BLOCK_SIZE];
        self.device.invalidate_block(slot as u64);
        self.device.read_block(slot as u64,&mut bytes).map_err(|_|Error::Authentication)?;
        if self.device.last_read_cached() || bytes[RECORD_BYTES..].iter().any(|&v|v!=0){
            return Err(Error::Authentication);
        }
        Ok(bytes[..RECORD_BYTES].try_into().unwrap())
    }
    fn write(&mut self,slot:u8,record:&[u8;RECORD_BYTES])->Result<(),Error>{
        if slot>1 || self.device.block_count()!=2{return Err(Error::InvalidContext);}
        let mut bytes=[0;BLOCK_SIZE];
        bytes[..RECORD_BYTES].copy_from_slice(record);
        self.device.write_block(slot as u64,&bytes).map_err(|_|Error::Authentication)?;
        self.device.invalidate_block(slot as u64);
        Ok(())
    }
    fn flush(&mut self)->Result<(),Error>{self.device.flush().map_err(|_|Error::Authentication)}
}
