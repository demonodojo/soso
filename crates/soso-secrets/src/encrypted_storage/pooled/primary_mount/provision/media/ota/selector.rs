//! Eleventh custodian: the credential of the auxiliary OTA selector.
//! It is pinned on top of one exact inventory extension and opens only
//! together with it. Neither the signed Primary policy nor the pin of
//! the inventory extension changes. Recovery never initializes anything.
use super::*;
use super::{Extension as InventoryExtension,Recovery as InventoryRecovery};
use crate::encrypted_storage::pooled::primary_mount::ota::selector::Selector;

#[derive(Clone,Debug)]
pub struct Extension{
    pub selector:Selector,
    pub custody:CustodyPlacement,
}
impl Extension{
    pub fn ranges(&self)->[(u64,u64);2]{
        [(self.custody.provider_slot,2),(self.custody.seed_slot,2)]
    }
    pub(in super::super) fn config(&self)->Result<independent_custody::Config,Error>{
        extra_config(&self.selector.authority.definition,&self.custody)
    }
    /// Candidate pin, to be authorized independently of both disks.
    /// inventory_pin is the verified pin of the inventory extension,
    /// which already commits to the signed base media placement.
    pub fn commitment(&self,media:&Media,profile:&Profile,inventory:&InventoryExtension,
        inventory_pin:[u8;32],keys:&[Vec<u8>],bundle:&SignedEnvelope<'_>)->Result<[u8;32],Error>{
        if inventory_pin==[0;32]{return Err(Error::Authentication);}
        let mut ranges=media.ranges().to_vec();
        admit_ranges(media.blocks,&mut ranges,inventory.ranges())?;
        admit_ranges(media.blocks,&mut ranges,self.ranges())?;
        let placement=self.selector.commitment(profile,&inventory.inventory,
            inventory.inventory.commitment(profile)?)?;
        let cfg=self.config()?;
        let mut definitions=media.definitions(profile)?;
        definitions.push(inventory.inventory.authority.definition.clone());
        definitions.push(inventory.custody.definition.clone());
        definitions.push(self.selector.authority.definition.clone());
        definitions.push(self.custody.definition.clone());
        validate_independent_definitions(&definitions)?;
        if definitions.iter().any(|d|d.tpm_identity!=media.selector.tpm_identity){
            return Err(Error::Authentication);
        }
        check_bundle(&cfg,keys,bundle)?;
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso independent Primary OTA selector custody extension v1\0");
        h.update(inventory_pin);h.update(media.device);h.update(media.blocks.to_le_bytes());
        h.update(placement);h.update(keyring_commitment(keys)?);
        h.update(cfg.provider_binding);h.update(cfg.provisioning);h.update(cfg.initial);
        h.update(cfg.genesis_pin_digest);h.update(digest(bundle.manifest));
        for (start,len) in self.ranges(){h.update(start.to_le_bytes());h.update(len.to_le_bytes());}
        Ok(h.finalize().into())
    }
}

/// Separate zeroizing bootstrap material, never the raw selector auth.
pub struct Recovery<'a,'b>{
    pub extension:&'a Extension,
    pub authorized:[u8;32],
    pub bundle:&'a SignedEnvelope<'b>,
    pub secrets:BootstrapSecrets,
}
impl Recovery<'_,'_>{
    /// The caller has already checked the inventory recovery.
    pub(in super::super) fn check(&self,media:&Media,profile:&Profile,keys:&[Vec<u8>],
        inventory:&InventoryRecovery<'_,'_>,baseline:&[BootstrapSecrets;9])->Result<(),Error>{
        if self.authorized==[0;32] || self.extension.commitment(media,profile,inventory.extension,
            inventory.authorized,keys,self.bundle)?!=self.authorized{
            return Err(Error::Authentication);
        }
        check_fresh(&self.secrets,core::iter::once(&inventory.secrets).chain(baseline.iter()))
    }
    pub(in super::super) fn check_genesis(&self,plan:&GenesisPlan,inventory:&InventoryRecovery<'_,'_>,
        baseline:&[BootstrapSecrets;9])->Result<Zeroizing<[u8;32]>,Error>{
        plan.verify(genesis_commitment(self.authorized)?,&self.extension.config()?,self.bundle,
            &mut [&self.secrets,&inventory.secrets].into_iter().chain(baseline.iter()))
    }
}

/// Separate one-time approval for this custodian only.
pub fn genesis_commitment(extension_pin:[u8;32])->Result<[u8;32],Error>{
    if extension_pin==[0;32]{return Err(Error::Authentication);}
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso independent Primary OTA selector custody genesis v1\0");
    h.update(extension_pin);Ok(h.finalize().into())
}

/// Open eleven custodians under one TPM lease. The consumer receives the
/// inventory and selector clients through consume_with_selector only.
pub fn with_selector_media<D:BlockDevice,T:Transport,C:AuthorizedConsumer<T>>(
    media:&Media,profile:&Profile,device:&mut D,observed:[u8;32],authorized:[u8;32],
    transport:T,secrets:[BootstrapSecrets;9],keys:&[Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[SignedEnvelope<'_>;8],bootstrap:&SignedEnvelope<'_>,signature:&[u8],
    inventory:InventoryRecovery<'_,'_>,selector:Recovery<'_,'_>,consumer:&mut C)
    ->Result<C::Output,Error>{
    with_media_inner(media,profile,device,observed,authorized,transport,secrets,keys,trusted_keyring,
        bundles,bootstrap,signature,None,Some(inventory),None,Some(selector),None,consumer)
}

/// Explicit provisioning of the eleventh custodian only. The policy and
/// the other ten custodians must already be selected, and the selector
/// index must still hold its provisioned initial digest. After any
/// uncertain result reopen with the identical authorized plan.
pub fn provision_selector_media<D:BlockDevice,T:Transport>(
    media:&Media,profile:&Profile,device:&mut D,observed:[u8;32],authorized:[u8;32],
    transport:T,secrets:[BootstrapSecrets;9],keys:&[Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[SignedEnvelope<'_>;8],bootstrap:&SignedEnvelope<'_>,signature:&[u8],
    inventory:InventoryRecovery<'_,'_>,selector:Recovery<'_,'_>,genesis:GenesisPlan)->Result<(),Error>{
    struct Confirm;
    impl<T:Transport> AuthorizedConsumer<T> for Confirm{
        type Output=();
        fn consume(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,T>>;7],
            _:&DataKey)->Result<(),Error>{Err(Error::Authentication)}
        fn consume_with_selector(&mut self,profile:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],_:&DataKey,
            placement:&Placement,pin:[u8;32],inventory:&mut Client<Channel<'_,T>>,
            selector:&Selector,selector_pin:[u8;32],selector_nv:&mut Client<Channel<'_,T>>)
            ->Result<(),Error>{
            profile.check(profile.device,authorized,clients)?;
            placement.check(profile,pin,inventory)?;
            selector.check(profile,placement,pin,selector_pin,selector_nv)?;
            use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;
            if selector_nv.read_authenticated().map_err(|_|Error::Authentication)?!=selector.authority.initial{
                return Err(Error::Authentication);
            }
            Ok(())
        }
    }
    with_media_inner(media,profile,device,observed,authorized,transport,secrets,keys,trusted_keyring,
        bundles,bootstrap,signature,None,Some(inventory),None,Some(selector),Some(genesis),&mut Confirm)
}

/// Runs inside the inventory scope: by then the selected policy, all
/// baseline credentials and the inventory credential are recovered.
pub(in super::super) struct Scoped<'a,'b,'m,T,P,S,C>{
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
    fn consume(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,T>>;7],
        _:&DataKey)->Result<Self::Output,Error>{Err(Error::Authentication)}
    fn consume_with_inventory(&mut self,profile:&Profile,authorized:[u8;32],
        clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey,
        placement:&Placement,pin:[u8;32],inventory:&mut Client<Channel<'_,T>>)
        ->Result<Self::Output,Error>{
        let selector=&self.extension.selector;
        let selector_pin=selector.commitment(profile,placement,pin)?;
        if let Some(plan)=self.genesis.take(){
            self.manager.resume_genesis(plan.custodian,self.bundle)?;
        }
        let mut nv=self.transport.from_custody(&selector.authority.definition,self.manager,self.bundle)?;
        selector.check(profile,placement,pin,selector_pin,&nv)?;
        use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;
        if nv.read_authenticated().map_err(|_|Error::Authentication)?==[0;32]{
            return Err(Error::Authentication);
        }
        self.consumer.consume_with_selector(profile,authorized,clients,key,placement,pin,inventory,
            selector,selector_pin,&mut nv)
    }
}
