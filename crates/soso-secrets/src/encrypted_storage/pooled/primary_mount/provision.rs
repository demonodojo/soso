//! Independently selected, hybrid-signed immutable mount provisioning.
//! No initialization during recovery, no raw secret imports, no fallback.
//! The policy and eight custody selectors live on independently leased
//! media outside the mounted namespace. The caller authenticates their
//! physical identity, pins the provisioning keyring, and quiesces all
//! other consumers. This module does not claim hardware attestation.
use super::*;
use crate::{Purpose,digest,authority::Manifest,
    custody::publication::{Manager,RootProvider,CustodySlots,SignedEnvelope},
    nv_checkpoint::{Checkpoint,Journal,Slots},
    tpm_authority::{Transport,TransportSet,Client,Channel}};

const MAGIC:&[u8;8]=b"SOSOMP01";
const BYTES:usize=soso_firma::PRIMARY_MOUNT_POLICY_BYTES;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Policy{
    selector:[u8;32],
    profile:[u8;32],
    keyring:[u8;32],
    manifests:[[u8;32];8],
    custody:[[u8;32];8],
}

/// Keyring ordering is part of the independent provisioning pin.
/// An empty or malformed keyring is not accepted.
pub fn keyring_commitment(keys:&[Vec<u8>])->Result<[u8;32],Error>{
    use sha2::{Digest,Sha256};
    if keys.is_empty(){return Err(Error::InvalidContext);}
    let mut h=Sha256::new();
    h.update(b"soso primary provisioning keyring v1\0");
    h.update(u64::try_from(keys.len()).map_err(|_|Error::InvalidContext)?.to_le_bytes());
    for (i,key) in keys.iter().enumerate(){
        if key.len()!=soso_firma::KEY || key.iter().all(|&b|b==0) ||
            keys[..i].contains(key){return Err(Error::InvalidContext);}
        h.update(key);
    }
    Ok(h.finalize().into())
}

impl Policy{
    /// Construct a signing candidate, not an authorization. All eight
    /// custody definitions and the separate policy index must be pinned
    /// and on the same TPM as the seven mount indices. Actual custody
    /// slot geometry and protection of independent roots remain the
    /// responsibility of the trusted maintenance provisioner.
    pub fn prepare(profile:&Profile,selector:&Definition,custody:&[Definition;8],
        keys:&[Vec<u8>],bundles:&[SignedEnvelope<'_>;8])->Result<Self,Error>{
        if selector.domain!=Domain::PrimaryMountPolicy{return Err(Error::InvalidContext);}
        let mut definitions=Vec::new();
        definitions.try_reserve_exact(16).map_err(|_|Error::InvalidContext)?;
        definitions.extend(profile.authorities.iter().map(|p|p.definition.clone()));
        definitions.push(selector.clone());
        definitions.extend(custody.iter().cloned());
        validate_independent_definitions(&definitions)?;
        if definitions.iter().any(|d|d.tpm_identity!=selector.tpm_identity){
            return Err(Error::InvalidContext);
        }
        let keyring=keyring_commitment(keys)?;
        let mut result=Self{selector:selector.binding()?,profile:profile.commitment()?,keyring,
            manifests:[[0;32];8],custody:[[0;32];8]};
        let request=profile.config.request;
        for i in 0..8{
            let (device,binding,purpose)=if i<7{
                let d=&profile.authorities[i].definition;
                (d.device,d.binding()?,Purpose::TpmNvAuth)
            }else{(request.device,request.binding,Purpose::DataKey)};
            let m=Manifest::decode(bundles[i].manifest)?;
            if custody[i].domain!=Domain::Custody || custody[i].device!=device ||
                m.context.device!=device || m.context.purpose!=purpose || m.binding!=binding ||
                (i==7 && m.context.revision!=request.key_epoch) ||
                bundles[i].keys!=keys ||
                Manifest::for_envelope(m.context,m.binding,bundles[i].envelope)?!=m{
                return Err(Error::Authentication);
            }
            result.manifests[i]=digest(bundles[i].manifest);
            result.custody[i]=custody[i].binding()?;
        }
        result.encode()?;
        Ok(result)
    }
    pub fn encode(self)->Result<[u8;BYTES],Error>{
        let mut out=[0;BYTES];out[..8].copy_from_slice(MAGIC);
        for (i,field) in [self.selector,self.profile,self.keyring].iter()
            .chain(self.manifests.iter()).chain(self.custody.iter()).enumerate(){
            out[8+i*32..40+i*32].copy_from_slice(field);
        }
        if soso_firma::primary_mount_policy_message(&out).is_none() ||
            self.manifests.iter().enumerate().any(|(i,m)|self.manifests[..i].contains(m)) ||
            self.custody.iter().enumerate().any(|(i,c)|*c==self.selector || self.custody[..i].contains(c)){
            return Err(Error::InvalidContext);
        }
        Ok(out)
    }
    fn checkpoint(self)->Result<Checkpoint,Error>{
        Ok(Checkpoint{revision:1,payload:self.encode()?.to_vec()})
    }
    fn verify<N:NvDigest,S:Slots>(&self,journal:&Journal<'_,N,S>,
        signature:&[u8],keys:&[Vec<u8>],trusted_keyring:[u8;32])->Result<(),Error>{
        if journal.domain()!=Domain::PrimaryMountPolicy || journal.binding()!=self.selector ||
            trusted_keyring!=self.keyring || keyring_commitment(keys)?!=trusted_keyring ||
            !soso_firma::verify_primary_mount_policy(&self.encode()?,signature,keys){
            return Err(Error::Authentication);
        }
        Ok(())
    }
    /// Explicit one-time selection of an independently authorized policy.
    /// No in-place rotation: a changed profile/keyring requires a new
    /// provisioned selector and externally coordinated migration.
    pub fn provision<N:NvDigest,S:Slots>(&self,journal:&mut Journal<'_,N,S>,
        initial:[u8;32],authorized:[u8;32],signature:&[u8],keys:&[Vec<u8>],
        trusted_keyring:[u8;32])->Result<(),Error>{
        self.verify(journal,signature,keys,trusted_keyring)?;
        let checkpoint=self.checkpoint()?;
        if digest(&checkpoint.payload)!=authorized{return Err(Error::Authentication);}
        journal.initialize(initial,&checkpoint)?;
        if journal.current()?!=checkpoint{return Err(Error::Authentication);}
        Ok(())
    }
}

/// Scoped consumer of already recovered credentials, not an export API.
/// Implementations must maintain the physical namespace lease and must
/// not send plaintext credentials to userspace or persistent storage.
pub trait AuthorizedConsumer<T:Transport>{
    type Output;
    fn consume(&mut self,profile:&Profile,authorized:[u8;32],
        clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey)->Result<Self::Output,Error>;
}

/// Open only an already selected immutable policy. Before secret
/// recovery validate every envelope, physical NV definition and custody
/// selector binding, including the independent keyring pin. Managers
/// exclusively borrow their providers and seed slots for this call.
/// Re-check the policy after recovery and after the operation. Failed
/// recovery consumes any claimed TPM channels; reopen the lease rather
/// than silently retry. Requires the hybrid verification stack budget.
pub fn with_authorized<T:Transport,N:NvDigest,U:Slots,P:RootProvider,S:CustodySlots,
    C:AuthorizedConsumer<T>>(profile:&Profile,selector:&Definition,custody:&[Definition;8],
    journal:&mut Journal<'_,N,U>,signature:&[u8],keys:&[Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[SignedEnvelope<'_>;8],managers:&mut [Manager<'_,P,S>;8],
    transport:&TransportSet<T>,consumer:&mut C)->Result<C::Output,Error>{
    let policy=Policy::prepare(profile,selector,custody,keys,bundles)?;
    policy.verify(journal,signature,keys,trusted_keyring)?;
    let checkpoint=policy.checkpoint()?;
    if journal.current()?!=checkpoint{return Err(Error::Authentication);}
    for (i,manager) in managers.iter().enumerate(){
        if manager.checkpoint_binding()!=Some(policy.custody[i]) ||
            !soso_firma::verify_secret_manifest(bundles[i].manifest,bundles[i].signature,keys){
            return Err(Error::Authentication);
        }
    }
    let mut clients=Vec::new();
    clients.try_reserve_exact(7).map_err(|_|Error::InvalidContext)?;
    for i in 0..7{
        clients.push(transport.from_custody(&profile.authorities[i].definition,
            &mut managers[i],&bundles[i])?);
    }
    let mut clients:[Client<Channel<'_,T>>;7]=clients.try_into().map_err(|_|Error::InvalidContext)?;
    let request=profile.config.request;
    let key=DataKey::from_custody_manager(&mut managers[7],&bundles[7],
        request.device,request.binding,request.key_epoch)?;
    if journal.current()?!=checkpoint{return Err(Error::Authentication);}
    profile.check(profile.device,policy.profile,&clients)?;
    let output=consumer.consume(profile,policy.profile,&mut clients,&key)?;
    if journal.current()?!=checkpoint{return Err(Error::Authentication);}
    Ok(output)
}
