//! Independently pinned addition to an existing signed Primary policy.
//! This does not change SOSOMP01 or rotate the baseline providers.
//! Recovery requires an already provisioned extra custodian. Explicit
//! genesis is separate. No raw NV credential import or mount fallback.
use super::*;
pub mod selector;
use crate::encrypted_storage::pooled::primary_mount::ota::Placement;

/// Custody of one additional NV credential on the same TPM and device.
fn extra_config(d:&Definition,p:&CustodyPlacement)->Result<independent_custody::Config,Error>{
    if p.definition.domain!=Domain::Custody || p.definition.device!=d.device ||
        p.definition.tpm_identity!=d.tpm_identity ||
        p.initial==[0;32] || p.genesis_pin_digest==[0;32]{
        return Err(Error::Authentication);
    }
    let provisioning=d.binding()?;
    let provider_binding=p.definition.binding()?;
    if provisioning==provider_binding{return Err(Error::Authentication);}
    Ok(independent_custody::Config{device:d.device,purpose:Purpose::TpmNvAuth,
        provisioning,provider_binding,initial:p.initial,genesis_pin_digest:p.genesis_pin_digest})
}
fn admit_ranges(blocks:u64,ranges:&mut Vec<(u64,u64)>,extra:[(u64,u64);2])->Result<(),Error>{
    for (start,len) in extra{
        let end=start.checked_add(len).ok_or(Error::InvalidContext)?;
        if end>blocks || ranges.iter().any(|&(s,n)|
            s.checked_add(n).is_none_or(|e|start<e && s<end)){
            return Err(Error::Authentication);
        }
        ranges.push((start,len));
    }
    Ok(())
}
fn check_bundle(cfg:&independent_custody::Config,keys:&[Vec<u8>],bundle:&SignedEnvelope<'_>)
    ->Result<(),Error>{
    let m=Manifest::decode(bundle.manifest)?;
    if m.context.device!=cfg.device || m.context.purpose!=cfg.purpose ||
        m.binding!=cfg.provisioning || bundle.keys!=keys ||
        Manifest::for_envelope(m.context,m.binding,bundle.envelope)?!=m ||
        !soso_firma::verify_secret_manifest(bundle.manifest,bundle.signature,keys){
        return Err(Error::Authentication);
    }
    Ok(())
}
fn check_fresh<'s>(new:&BootstrapSecrets,mut others:impl Iterator<Item=&'s BootstrapSecrets>)
    ->Result<(),Error>{
    if new.auth[..]==[0;32] || new.protector[..]==[0;32] || *new.auth==*new.protector ||
        others.any(|s|*s.auth==*new.auth || *s.auth==*new.protector ||
            *s.protector==*new.auth || *s.protector==*new.protector){
        return Err(Error::Authentication);
    }
    Ok(())
}

#[derive(Clone,Debug)]
pub struct Extension{
    pub inventory:Placement,
    pub custody:CustodyPlacement,
}
impl Extension{
    pub fn ranges(&self)->[(u64,u64);2]{
        [(self.custody.provider_slot,2),(self.custody.seed_slot,2)]
    }
    pub(super) fn config(&self,profile:&Profile)->Result<independent_custody::Config,Error>{
        self.inventory.commitment(profile)?;
        extra_config(&self.inventory.authority.definition,&self.custody)
    }
    /// Candidate pin must be authorized independently of both disks.
    /// base_pin is the independently verified signed media placement.
    pub fn commitment(&self,media:&Media,profile:&Profile,base_pin:[u8;32],
        keys:&[Vec<u8>],bundle:&SignedEnvelope<'_>)->Result<[u8;32],Error>{
        if base_pin==[0;32]{return Err(Error::Authentication);}
        let mut ranges=media.ranges().to_vec();
        admit_ranges(media.blocks,&mut ranges,self.ranges())?;
        let cfg=self.config(profile)?;
        let mut definitions=media.definitions(profile)?;
        definitions.push(self.inventory.authority.definition.clone());
        definitions.push(self.custody.definition.clone());
        validate_independent_definitions(&definitions)?;
        if definitions.iter().any(|d|d.tpm_identity!=media.selector.tpm_identity){
            return Err(Error::Authentication);
        }
        check_bundle(&cfg,keys,bundle)?;
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso independent Primary OTA custody extension v1\0");
        h.update(base_pin);h.update(media.device);h.update(media.blocks.to_le_bytes());
        h.update(self.inventory.commitment(profile)?);h.update(keyring_commitment(keys)?);
        h.update(cfg.provider_binding);h.update(cfg.provisioning);h.update(cfg.initial);
        h.update(cfg.genesis_pin_digest);h.update(digest(bundle.manifest));
        for (start,len) in self.ranges(){h.update(start.to_le_bytes());h.update(len.to_le_bytes());}
        Ok(h.finalize().into())
    }
}

/// Separate zeroizing bootstrap material, never raw inventory auth.
pub struct Recovery<'a,'b>{
    pub extension:&'a Extension,
    pub authorized:[u8;32],
    pub bundle:&'a SignedEnvelope<'b>,
    pub secrets:BootstrapSecrets,
}
impl Recovery<'_,'_>{
    pub(super) fn check(&self,media:&Media,profile:&Profile,base_pin:[u8;32],
        keys:&[Vec<u8>],baseline:&[BootstrapSecrets;9])->Result<(),Error>{
        if self.authorized==[0;32] ||
            self.extension.commitment(media,profile,base_pin,keys,self.bundle)?!=self.authorized{
            return Err(Error::Authentication);
        }
        check_fresh(&self.secrets,baseline.iter())
    }
}

/// Open ten custodians under one physical TPM lease and the same
/// disjoint custody medium. The base signature and selected policy,
/// the separate extension pin, and its hybrid envelope are mandatory.
/// No recovery path initializes either the custodian or inventory NV.
pub fn with_ota_media<D:BlockDevice,T:Transport,C:AuthorizedConsumer<T>>(
    media:&Media,profile:&Profile,device:&mut D,observed:[u8;32],authorized:[u8;32],
    transport:T,secrets:[BootstrapSecrets;9],keys:&[Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[SignedEnvelope<'_>;8],bootstrap:&SignedEnvelope<'_>,signature:&[u8],
    extra:Recovery<'_,'_>,consumer:&mut C)->Result<C::Output,Error>{
    with_media_inner(media,profile,device,observed,authorized,transport,secrets,keys,trusted_keyring,
        bundles,bootstrap,signature,None,Some(extra),None,None,None,consumer)
}

/// Separate one-time approval. The extension pin already binds the
/// exact genesis pin, physical ranges and both NV definitions.
pub fn genesis_commitment(extension_pin:[u8;32])->Result<[u8;32],Error>{
    if extension_pin==[0;32]{return Err(Error::Authentication);}
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso independent Primary OTA custody genesis v1\0");
    h.update(extension_pin);Ok(h.finalize().into())
}

pub struct GenesisPlan{
    pub authorized:[u8;32],
    pub custodian:Genesis,
}
impl GenesisPlan{
    pub(super) fn check(&self,profile:&Profile,extra:&Recovery<'_,'_>,
        baseline:&[BootstrapSecrets;9])->Result<Zeroizing<[u8;32]>,Error>{
        self.verify(genesis_commitment(extra.authorized)?,&extra.extension.config(profile)?,
            extra.bundle,&mut core::iter::once(&extra.secrets).chain(baseline.iter()))
    }
    /// Shared by every extra custodian. The expected approval is domain
    /// separated by its caller, so plans cannot be exchanged.
    fn verify<'s>(&self,expected:[u8;32],cfg:&independent_custody::Config,
        bundle:&SignedEnvelope<'_>,secrets:&mut dyn Iterator<Item=&'s BootstrapSecrets>)
        ->Result<Zeroizing<[u8;32]>,Error>{
        let g=&self.custodian;
        if self.authorized!=expected ||
            digest(&g.pin.encode()?)!=cfg.genesis_pin_digest ||
            g.pin.binding.context.device!=cfg.device ||
            g.pin.binding.context.purpose!=cfg.purpose ||
            g.pin.binding.provisioning!=cfg.provisioning{return Err(Error::Authentication);}
        let secret=g.verify(bundle)?;
        if secret[..]==[0;32] || g.root_matches(&secret){return Err(Error::Authentication);}
        for s in secrets{
            if g.root_matches(&s.auth) || g.root_matches(&s.protector) ||
                *secret==*s.auth || *secret==*s.protector{
                return Err(Error::Authentication);
            }
        }
        Ok(secret)
    }
}

/// Explicit provisioning of the tenth custodian only. The base policy
/// and all nine baseline custodians must already be selected, and the
/// inventory NV must still select its independently provisioned initial
/// digest. No definition, reset or inventory initialization occurs.
/// Reopen with the identical authorized plan after any uncertain result.
pub fn provision_ota_media<D:BlockDevice,T:Transport>(
    media:&Media,profile:&Profile,device:&mut D,observed:[u8;32],authorized:[u8;32],
    transport:T,secrets:[BootstrapSecrets;9],keys:&[Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[SignedEnvelope<'_>;8],bootstrap:&SignedEnvelope<'_>,signature:&[u8],
    extra:Recovery<'_,'_>,genesis:GenesisPlan)->Result<(),Error>{
    struct Confirm;
    impl<T:Transport> AuthorizedConsumer<T> for Confirm{
        type Output=();
        fn consume(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,T>>;7],
            _:&DataKey)->Result<(),Error>{Err(Error::Authentication)}
        fn consume_with_inventory(&mut self,profile:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],_:&DataKey,
            placement:&Placement,pin:[u8;32],inventory:&mut Client<Channel<'_,T>>)
            ->Result<(),Error>{
            profile.check(profile.device,authorized,clients)?;
            placement.check(profile,pin,inventory)?;
            use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;
            if inventory.read_authenticated().map_err(|_|Error::Authentication)?!=placement.authority.initial{
                return Err(Error::Authentication);
            }
            Ok(())
        }
    }
    with_media_inner(media,profile,device,observed,authorized,transport,secrets,keys,trusted_keyring,
        bundles,bootstrap,signature,None,Some(extra),Some(genesis),None,None,&mut Confirm)
}

pub(super) struct Scoped<'a,'b,'m,T,P,S,C>{
    pub extension:&'a Extension,
    pub bundle:&'a SignedEnvelope<'b>,
    pub manager:&'a mut Manager<'m,P,S>,
    pub transport:&'a TransportSet<T>,
    pub consumer:&'a mut C,
    pub genesis:Option<GenesisPlan>,
}
impl<T:Transport,P:RootProvider,S:CustodySlots,C:AuthorizedConsumer<T>> AuthorizedConsumer<T>
    for Scoped<'_,'_,'_,T,P,S,C>{
    type Output=C::Output;
    fn consume(&mut self,profile:&Profile,authorized:[u8;32],
        clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey)->Result<Self::Output,Error>{
        let placement=&self.extension.inventory;
        let pin=placement.commitment(profile)?;
        if let Some(plan)=self.genesis.take(){
            // The base callback is reached only after the selected
            // policy and all baseline credentials have been recovered.
            self.manager.resume_genesis(plan.custodian,self.bundle)?;
        }
        let mut inventory=self.transport.from_custody(&placement.authority.definition,self.manager,self.bundle)?;
        placement.check(profile,pin,&inventory)?;
        use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;
        if inventory.read_authenticated().map_err(|_|Error::Authentication)?==[0;32]{
            return Err(Error::Authentication);
        }
        self.consumer.consume_with_inventory(profile,authorized,clients,key,placement,pin,&mut inventory)
    }
}
