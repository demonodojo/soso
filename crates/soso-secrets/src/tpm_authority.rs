//! Authenticated TPM 2.0 NV_Extend client for offline authorities.
//! Reuses the shared wire codec and single-use HMAC sessions. No TPM
//! definition, clear, hierarchy changes or unauthenticated fallback.
//! The caller owns the physical device/index lease; the unique random
//! authValue and independently pinned definition identify the index.
extern crate alloc;
use alloc::vec::Vec;
use crate::{digest,random,Error,Purpose,
    custody::publication::{Manager,RootProvider,CustodySlots,SignedEnvelope},
    nv_checkpoint::{Domain,NvDigest}};
use hmac::{Hmac,Mac};
use sha2::{Sha256,Digest};
use zeroize::Zeroizing;
use soso_hw::tpm::{self,nv::{self,NvPublic,session}};
use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;

pub trait Transport{
    /// Submit exactly one complete command, then read one response.
    /// Never retry an ambiguous command or return a stale response.
    fn exchange(&mut self,command:&[u8],response:&mut [u8])->Result<usize,Error>;
    /// An authenticated response or transport failure may be ambiguous.
    /// A shared physical lease must fence all its logical channels.
    fn fence(&mut self){}
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Definition{
    pub device:[u8;16],
    /// Independently provisioned hardware identity, not self-reported
    /// data learned from the untrusted transport.
    pub tpm_identity:[u8;32],
    pub domain:Domain,
    pub index:u32,
    pub name:[u8;34],
    pub attributes:u32,
    pub policy:Vec<u8>,
}
impl Definition{
    pub fn binding(&self)->Result<[u8;32],Error>{
        if self.device==[0;16] || self.tpm_identity==[0;32] || self.name[2..]==[0;32]
            || !matches!(self.policy.len(),0|32)
        {return Err(Error::InvalidContext);}
        let public=NvPublic{index:self.index,attributes:self.attributes,policy:&self.policy,
            data_size:32,name:self.name};
        session::verify_extend_profile(&public).map_err(|_|Error::InvalidContext)?;
        let mut h=Sha256::new();
        h.update(b"soso: provisioned TPM NV definition v1\0");
        h.update(self.device);
        h.update(self.tpm_identity);
        h.update([self.domain as u8]);
        h.update(self.index.to_be_bytes());
        h.update(self.name);
        h.update(self.attributes.to_be_bytes());
        h.update([self.policy.len() as u8]);
        h.update(&self.policy);
        Ok(h.finalize().into())
    }
}
/// Validate a complete independently provisioned authority set BEFORE
/// constructing journals. A physical NV index may not be reused across
/// roles or devices within the same TPM, even when its domain-separated
/// binding differs. Multiple volumes may use the same domain only with
/// independent indices. Trusted setup authenticates each TPM identity.
pub fn validate_independent_definitions(definitions:&[Definition])->Result<(),Error>{
    if definitions.is_empty(){return Err(Error::InvalidContext);}
    for (i,d) in definitions.iter().enumerate(){
        d.binding()?;
        if definitions[..i].iter().any(|other|
            other.tpm_identity==d.tpm_identity && (other.index==d.index || other.name==d.name)){
            return Err(Error::InvalidContext);
        }
    }
    Ok(())
}
/// Several independently provisioned indices on ONE physical TPM.
/// The caller supplies the exclusive physical transport and independently
/// authenticates the device identity; this set never discovers trust
/// from the TPM or grants a second logical client for the same index.
/// Channels cannot outlive this lease or be used across threads.
pub struct TransportSet<T>{
    transport:core::cell::RefCell<T>,
    definitions:core::cell::RefCell<Vec<Option<Definition>>>,
    fenced:core::cell::Cell<bool>,
}
pub struct Channel<'a,T>{set:&'a TransportSet<T>}
impl<T:Transport> TransportSet<T>{
    pub fn new(transport:T,definitions:Vec<Definition>)->Result<Self,Error>{
        validate_independent_definitions(&definitions)?;
        let identity=definitions[0].tpm_identity;
        if definitions.iter().any(|d|d.tpm_identity!=identity){return Err(Error::InvalidContext);}
        let mut unused=Vec::new();
        unused.try_reserve_exact(definitions.len()).map_err(|_|Error::InvalidContext)?;
        unused.extend(definitions.into_iter().map(Some));
        Ok(Self{transport:core::cell::RefCell::new(transport),
            definitions:core::cell::RefCell::new(unused),fenced:core::cell::Cell::new(false)})
    }
    fn take(&self,definition:&Definition)->Result<(Channel<'_,T>,Definition),Error>{
        if self.fenced.get(){return Err(Error::Authentication);}
        let mut definitions=self.definitions.try_borrow_mut().map_err(|_|Error::Authentication)?;
        let entry=definitions.iter_mut().find(|d|d.as_ref()==Some(definition)).ok_or(Error::Authentication)?;
        Ok((Channel{set:self},entry.take().ok_or(Error::Authentication)?))
    }
    /// Internal read-only preflight for explicit, independently signed
    /// genesis. No raw-auth client escapes, no index is claimed or
    /// extended. The definition must still be unused in this exclusive
    /// transport set. The caller has already authenticated the envelope.
    pub(crate) fn probe_genesis(&self,definition:&Definition,auth:&[u8;32])
        ->Result<[u8;32],Error>{
        if self.fenced.get() || definition.domain==Domain::Custody{
            return Err(Error::Authentication);
        }
        let definitions=self.definitions.try_borrow().map_err(|_|Error::Authentication)?;
        if !definitions.iter().any(|d|d.as_ref()==Some(definition)){
            return Err(Error::Authentication);
        }
        let mut client=Client::new(Channel{set:self},definition.clone(),Zeroizing::new(*auth))?;
        client.read_authenticated().map_err(|_|Error::Authentication)
    }
    pub fn independent_custodian(&self,definition:&Definition,auth:Zeroizing<[u8;32]>)
        ->Result<Client<Channel<'_,T>>,Error>{
        let (channel,definition)=self.take(definition)?;
        Client::independent_custodian(channel,definition,auth)
    }
    pub fn from_custody<P:RootProvider,S:CustodySlots>(&self,definition:&Definition,
        manager:&mut Manager<'_,P,S>,bundle:&SignedEnvelope<'_>)->Result<Client<Channel<'_,T>>,Error>{
        let (channel,definition)=self.take(definition)?;
        Client::from_custody(channel,definition,manager,bundle)
    }
}
impl<T:Transport> Transport for Channel<'_,T>{
    fn exchange(&mut self,command:&[u8],response:&mut [u8])->Result<usize,Error>{
        if self.set.fenced.get(){return Err(Error::Authentication);}
        let result=match self.set.transport.try_borrow_mut(){
            Ok(mut transport)=>transport.exchange(command,response),
            Err(_)=>Err(Error::Authentication),
        };
        if result.is_err(){self.fence();}
        result
    }
    fn fence(&mut self){
        self.set.fenced.set(true);
        if let Ok(mut transport)=self.set.transport.try_borrow_mut(){transport.fence();}
    }
}

fn mac(key:&[u8;32],data:&[u8])->[u8;32]{
    let mut m=Hmac::<Sha256>::new_from_slice(key).expect("fixed HMAC key size");
    m.update(data);
    m.finalize().into_bytes().into()
}
fn nonce()->Result<[u8;32],Error>{
    let mut nonce=[0;32];
    random(&mut nonce)?;
    Ok(nonce)
}

pub struct Client<T>{
    transport:T,
    definition:Definition,
    binding:[u8;32],
    auth:Zeroizing<[u8;32]>,
    fenced:bool,
}
impl<T:Transport> Client<T>{
    fn new(transport:T,definition:Definition,auth:Zeroizing<[u8;32]>)->Result<Self,Error>{
        let binding=definition.binding()?;
        if auth[..]==[0;32]{return Err(Error::InvalidKey);}
        Ok(Self{transport,definition,binding,auth,fenced:false})
    }

    /// Root and capacity indices require the currently selected hybrid
    /// authorized envelope. The recovered authValue is not exported.
    pub fn from_custody<P:RootProvider,S:CustodySlots>(transport:T,definition:Definition,
        manager:&mut Manager<'_,P,S>,bundle:&SignedEnvelope<'_>)->Result<Self,Error>
    {
        if definition.domain==Domain::Custody{return Err(Error::InvalidContext);}
        let binding=definition.binding()?;
        let (pin,auth)=manager.recover(bundle)?;
        if pin.binding.context.device!=definition.device
            || pin.binding.context.purpose!=Purpose::TpmNvAuth
            || pin.binding.provisioning!=binding
        {return Err(Error::Authentication);}
        Self::new(transport,definition,auth)
    }

    /// Bootstrap only the independent custody index using a separately
    /// provisioned random authValue, never the secret recovered from the
    /// custody root itself. Other domains cannot use this constructor.
    pub fn independent_custodian(transport:T,definition:Definition,
        auth:Zeroizing<[u8;32]>)->Result<Self,Error>
    {
        if definition.domain!=Domain::Custody{return Err(Error::InvalidContext);}
        Self::new(transport,definition,auth)
    }

    fn exchange(&mut self,command:&[u8],response:&mut [u8])->Result<usize,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let n=self.transport.exchange(command,response)?;
        if n<10 || n>response.len() || n>tpm::MAX_MESSAGE
            || u32::from_be_bytes(response[2..6].try_into().unwrap()) as usize!=n
        {return Err(Error::Authentication);}
        Ok(n)
    }
    fn public<'b>(&mut self,response:&'b mut [u8])->Result<NvPublic<'b>,Error>{
        let cmd=nv::read_public_command(self.definition.index).map_err(|_|Error::Authentication)?;
        let n=self.exchange(&cmd,response)?;
        let p=nv::parse_read_public(&response[..n],self.definition.index,digest)
            .map_err(|_|Error::Authentication)?;
        nv::verify_definition(&p,&self.definition.name,self.definition.attributes,32,&self.definition.policy)
            .map_err(|_|Error::Authentication)?;
        session::verify_extend_profile(&p).map_err(|_|Error::Authentication)?;
        Ok(p)
    }
    fn start(&mut self)->Result<session::Session,Error>{
        let nonce=nonce()?;
        let cmd=session::start_hmac_session_command(nonce).map_err(|_|Error::Authentication)?;
        let mut response=[0;64];
        let n=self.exchange(&cmd,&mut response)?;
        session::Session::from_start_response(&response[..n],nonce).map_err(|_|Error::Authentication)
    }
    fn read_inner(&mut self)->Result<[u8;32],Error>{
        let mut public_area=[0;128];
        let public=self.public(&mut public_area)?;
        let s=self.start()?;
        let (cmd,pending)=s.prepare_read(&public,0,32,nonce()?,digest,
            |data|mac(&self.auth,data)).map_err(|_|Error::Authentication)?;
        let mut response=[0;128];
        let n=self.exchange(&cmd,&mut response)?;
        let data=pending.finish(&response[..n],digest,|data|mac(&self.auth,data))
            .map_err(|_|Error::Authentication)?;
        data.try_into().map_err(|_|Error::Authentication)
    }
    fn extend_inner(&mut self,old:[u8;32],commitment:[u8;32])->Result<[u8;32],Error>{
        if old==[0;32] || commitment==[0;32] || self.read_inner()?!=old{
            return Err(Error::Authentication);
        }
        let mut public_area=[0;128];
        let public=self.public(&mut public_area)?;
        let s=self.start()?;
        let (cmd,pending)=s.prepare_extend(&public,commitment,nonce()?,digest,
            |data|mac(&self.auth,data)).map_err(|_|Error::Authentication)?;
        let mut response=[0;128];
        let n=self.exchange(&cmd,&mut response)?;
        pending.finish(&response[..n],digest,|data|mac(&self.auth,data))
            .map_err(|_|Error::Authentication)?;
        let expected=session::extended_digest(old,commitment,digest);
        if self.read_inner()?!=expected{return Err(Error::Authentication);}
        Ok(expected)
    }
}
impl<T:Transport> WireNvDigest for Client<T>{
    fn read_authenticated(&mut self)->Result<[u8;32],sosofs::FsError>{
        let result=self.read_inner();
        if result.is_err(){self.fenced=true;self.transport.fence();}
        result.map_err(|_|sosofs::FsError::Io)
    }
    fn extend_once(&mut self,old:[u8;32],commitment:[u8;32])->Result<[u8;32],sosofs::FsError>{
        let result=self.extend_inner(old,commitment);
        if result.is_err(){self.fenced=true;self.transport.fence();}
        result.map_err(|_|sosofs::FsError::Io)
    }
}
impl<T:Transport> NvDigest for Client<T>{
    fn domain(&self)->Domain{self.definition.domain}
    fn binding(&self)->[u8;32]{self.binding}
}

/// Host Linux resource-manager transport. The trusted caller supplies
/// a preopened exclusive device descriptor and holds a global lease.
/// No device discovery or proof of physical isolation is implied.
#[cfg(all(feature="host-tpm",target_os="linux"))]
pub mod linux{
    extern crate std;
    use super::*;
    use std::{fs::File,io::{Read,Write},os::unix::fs::FileTypeExt};

    pub struct Device{file:File,fenced:bool}
    impl Device{
        pub fn from_resource_manager(file:File)->Result<Self,Error>{
            if !file.metadata().map_err(|_|Error::Authentication)?.file_type().is_char_device(){
                return Err(Error::InvalidContext);
            }
            Ok(Self{file,fenced:false})
        }
    }
    impl Transport for Device{
        fn exchange(&mut self,command:&[u8],response:&mut [u8])->Result<usize,Error>{
            let result=(||{
                if self.fenced || command.len()<10 || command.len()>tpm::MAX_MESSAGE{
                    return Err(Error::Authentication);
                }
                if self.file.write(command).map_err(|_|Error::Authentication)?!=command.len(){
                    return Err(Error::Authentication);
                }
                // Read a complete resource-manager response in one call.
                // Do not continue partial command writes or retry reads.
                let mut raw=[0u8;tpm::MAX_MESSAGE];
                let n=self.file.read(&mut raw).map_err(|_|Error::Authentication)?;
                if n<10 || n>response.len()
                    || u32::from_be_bytes(raw[2..6].try_into().unwrap()) as usize!=n{
                    return Err(Error::Authentication);
                }
                response[..n].copy_from_slice(&raw[..n]);
                Ok(n)
            })();
            if result.is_err(){self.fenced=true;}
            result
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    fn definition(domain:Domain)->Definition{
        let mut name=[7;34];name[..2].copy_from_slice(&nv::SHA256.to_be_bytes());
        Definition{device:[2;16],tpm_identity:[3;32],domain,index:0x01501234,
            name,attributes:nv::AUTHREAD|nv::WRITTEN|(1<<2)|0x40,policy:Vec::new()}
    }
    struct Broken{calls:usize}
    impl Transport for Broken{
        fn exchange(&mut self,_:&[u8],_:&mut [u8])->Result<usize,Error>{
            self.calls+=1;Err(Error::Authentication)
        }
    }
    #[test]
    fn nv_definition_set_rejects_physical_index_aliases_across_domains(){
        let a=definition(Domain::PoolMap);
        let mut b=Definition{domain:Domain::DynamicPool,..a.clone()};
        assert_ne!(a.binding().unwrap(),b.binding().unwrap());
        assert!(validate_independent_definitions(&[a.clone(),b.clone()]).is_err());
        b.index+=1;
        b.name[2]^=1;
        assert!(validate_independent_definitions(&[a.clone(),b.clone()]).is_ok());
        let c=Definition{domain:Domain::Custody,device:[9;16],..b.clone()};
        assert!(validate_independent_definitions(&[a,b,c]).is_err());
    }
    #[test]
    fn shared_transport_issues_each_index_once_and_fences_all_channels(){
        let a=definition(Domain::Custody);
        let mut b=Definition{domain:Domain::OtaRestore,..a.clone()};
        b.index+=1;b.name[2]^=1;
        let set=TransportSet::new(Broken{calls:0},alloc::vec![a.clone(),b.clone()]).unwrap();
        let mut custodian=set.independent_custodian(&a,Zeroizing::new([8;32])).unwrap();
        assert!(set.independent_custodian(&a,Zeroizing::new([8;32])).is_err());
        let (channel,d)=set.take(&b).unwrap();
        let mut root=Client::new(channel,d,Zeroizing::new([9;32])).unwrap();
        assert!(set.take(&b).is_err());
        assert!(custodian.read_authenticated().is_err());
        assert!(root.read_authenticated().is_err());
        assert_eq!(set.transport.borrow().calls,1);
        let mut other=b.clone();other.tpm_identity=[10;32];
        assert!(TransportSet::new(Broken{calls:0},alloc::vec![a,other]).is_err());
    }
    #[test]
    fn nv_client_binds_role_hardware_definition_and_fences_errors(){
        let d=definition(Domain::Custody);
        let binding=d.binding().unwrap();
        assert_ne!(binding,Definition{domain:Domain::Root,..d.clone()}.binding().unwrap());
        assert_ne!(binding,Definition{index:d.index+1,..d.clone()}.binding().unwrap());
        assert_ne!(binding,Definition{tpm_identity:[4;32],..d.clone()}.binding().unwrap());
        assert!(Definition{attributes:d.attributes|(1<<1),..d.clone()}.binding().is_err());
        assert!(Client::independent_custodian(Broken{calls:0},definition(Domain::Root),
            Zeroizing::new([8;32])).is_err());
        let mut client=Client::independent_custodian(Broken{calls:0},d,
            Zeroizing::new([8;32])).unwrap();
        assert!(client.read_authenticated().is_err());
        assert!(client.extend_once([3;32],[4;32]).is_err());
        assert_eq!(client.transport.calls,1);
    }
}

// Host-only opt-in fixture. No raw-auth constructor is exposed to
// production code, and no path discovers or opens a physical TPM.
#[cfg(all(test,feature="host-tpm",target_os="linux"))]
mod swtpm_fixture;
