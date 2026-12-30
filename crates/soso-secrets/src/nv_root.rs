//! Independent TPM-selected root checkpoints for the encrypted catalog.
//! This is an experimental host authority, not a boot or kernel path.
//! Storage requires the separate capacity::ReservedAuthority wrapper.
extern crate alloc;
use alloc::vec::Vec;
use crate::{Error,block::{RootPin,journal::RootAuthority},
    encrypted_storage::{GenesisAuthority,GenesisRequest},
    nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots}};

const MAGIC:&[u8;8]=b"SOSORN01";
const BYTES:usize=120;

/// Independently provisioned identity and the initialized nonzero digest
/// of its dedicated Root NV index. Never discover this from disk.
/// The request authorizes genesis of a blank volume, not arbitrary
/// reinitialization of an existing volume after loss of its journal.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Config{
    pub request:GenesisRequest,
    pub initial:[u8;32],
}

fn encode(config:Config,pin:RootPin)->Result<Vec<u8>,Error>{
    let r=config.request;
    if config.initial==[0;32] || r.device==[0;16] || r.binding==[0;32] || r.key_epoch==0
        || pin.device!=r.device || pin.binding!=r.binding || pin.key_epoch!=r.key_epoch
        || pin.generation==0 || pin.digest==[0;32]{
        return Err(Error::InvalidContext);
    }
    crate::encrypted_storage::Geometry::with_layout(r.physical_blocks,r.layout)?;
    let mut out=alloc::vec![0;BYTES];
    out[..8].copy_from_slice(MAGIC);
    out[8..24].copy_from_slice(&r.device);
    out[24..56].copy_from_slice(&r.binding);
    out[56..64].copy_from_slice(&r.key_epoch.to_le_bytes());
    out[64..72].copy_from_slice(&r.physical_blocks.to_le_bytes());
    out[72]=r.layout as u8;
    out[80..88].copy_from_slice(&pin.generation.to_le_bytes());
    out[88..120].copy_from_slice(&pin.digest);
    Ok(out)
}

fn decode(config:Config,c:&Checkpoint)->Result<RootPin,Error>{
    let p=&c.payload;
    if p.len()!=BYTES{return Err(Error::InvalidEnvelope);}
    let pin=RootPin{device:p[8..24].try_into().unwrap(),binding:p[24..56].try_into().unwrap(),
        key_epoch:u64::from_le_bytes(p[56..64].try_into().unwrap()),
        generation:u64::from_le_bytes(p[80..88].try_into().unwrap()),
        digest:p[88..120].try_into().unwrap()};
    if pin.generation!=c.revision || encode(config,pin)?!=*p{
        return Err(Error::Authentication);
    }
    Ok(pin)
}

pub struct Authority<'a,N,S>{
    journal:nv_checkpoint::Journal<'a,N,S>,
    config:Config,
    fenced:bool,
}

impl<'a,N:NvDigest,S:Slots> Authority<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,config:Config)->Result<Self,Error>{
        if journal.domain()!=Domain::Root || config.initial==[0;32]
            || config.request.device==[0;16] || config.request.binding==[0;32]
            || config.request.key_epoch==0{
            return Err(Error::InvalidContext);
        }
        crate::encrypted_storage::Geometry::with_layout(config.request.physical_blocks,config.request.layout)?;
        Ok(Self{journal,config,fenced:false})
    }
    fn check(&self)->Result<(),Error>{
        if self.fenced{return Err(Error::Authentication);}
        Ok(())
    }
    fn selected(&mut self)->Result<(Checkpoint,RootPin),Error>{
        self.check()?;
        let c=self.journal.current()?;
        let pin=decode(self.config,&c)?;
        Ok((c,pin))
    }
}
impl<N:NvDigest,S:Slots> RootAuthority for Authority<'_,N,S>{
    fn current(&mut self)->Result<RootPin,Error>{
        let result=self.selected().map(|(_,pin)|pin);
        if result.is_err(){self.fenced=true;}
        result
    }
    fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
        let result=(||{
            let (current,pin)=self.selected()?;
            if pin!=old || old.generation.checked_add(1)!=Some(next.generation){
                return Err(Error::Authentication);
            }
            let candidate=Checkpoint{revision:next.generation,payload:encode(self.config,next)?};
            self.journal.compare_exchange(&current,&candidate)?;
            if self.selected()?.1!=next{return Err(Error::Authentication);}
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    // physical_floor intentionally remains fail-closed. A separate
    // authenticated global capacity grant is mandatory to use Storage.
}
impl<N:NvDigest,S:Slots> GenesisAuthority for Authority<'_,N,S>{
    fn recover_genesis(&mut self,request:GenesisRequest)->Result<Option<RootPin>,Error>{
        let result=(||{
            self.check()?;
            if request!=self.config.request{return Err(Error::Authentication);}
            match self.journal.current_or_unused(self.config.initial)?{
                None=>Ok(None),
                Some(c)=>{
                    let pin=decode(self.config,&c)?;
                    if pin.generation!=1{return Err(Error::Authentication);}
                    Ok(Some(pin))
                },
            }
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    fn authorize_empty(&mut self,request:GenesisRequest)->Result<(),Error>{
        let result=(||{
            self.check()?;
            if request!=self.config.request{return Err(Error::Authentication);}
            self.journal.check_unused(self.config.initial)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    fn initialize(&mut self,request:GenesisRequest,pin:RootPin)->Result<(),Error>{
        let result=(||{
            self.authorize_empty(request)?;
            if pin.generation!=1{return Err(Error::InvalidContext);}
            let c=Checkpoint{revision:1,payload:encode(self.config,pin)?};
            self.journal.initialize(self.config.initial,&c)?;
            if self.selected()?.1!=pin{return Err(Error::Authentication);}
            Ok(())
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
    // genesis_floor likewise requires the capacity wrapper.
}
