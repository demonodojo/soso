//! Physical placement and bootstrap for the signed Primary mount policy.
//! This is an independently pinned, immutable provisioning layout, not
//! a disk-discovered configuration. The ninth custody provider unlocks
//! the policy selector without depending on the policy it selects.
//! No root, protector, seed or authValue is persisted here in plaintext.
use super::*;
use crate::{independent_custody::{self,BlockCustodySlots,Provider},
    nv_checkpoint::BlockSlots};
use zeroize::Zeroizing;
use soso_storage_pool::device::lease::DeviceLease;

#[derive(Clone,Debug)]
pub struct CustodyPlacement{
    pub definition:Definition,
    pub provider_slot:u64,
    pub seed_slot:u64,
    pub initial:[u8;32],
    pub genesis_pin_digest:[u8;32],
}
#[derive(Clone,Debug)]
pub struct Media{
    /// Independently authenticated namespace fingerprint, different
    /// from the payload device and the frozen raw source identity.
    pub device:[u8;32],
    pub blocks:u64,
    pub policy_slot:u64,
    pub selector:Definition,
    /// Seven NV credentials, DataKey, then policy-selector credential.
    pub custody:[CustodyPlacement;9],
}

/// Independent bootstrap material supplied by the privileged provisioner.
/// These are only the custody-index authValue and root protector, never
/// a raw mount credential or DataKey. The values zeroize on drop.
pub struct BootstrapSecrets{
    pub auth:Zeroizing<[u8;32]>,
    pub protector:Zeroizing<[u8;32]>,
}

impl Media{
    pub fn ranges(&self)->[(u64,u64);19]{
        core::array::from_fn(|i|if i==0{(self.policy_slot,2)}
            else if i<=9{(self.custody[i-1].provider_slot,2)}
            else{(self.custody[i-10].seed_slot,2)})
    }
    fn definitions(&self,profile:&Profile)->Result<Vec<Definition>,Error>{
        let mut definitions=Vec::new();
        definitions.try_reserve_exact(17).map_err(|_|Error::InvalidContext)?;
        definitions.extend(profile.authorities.iter().map(|p|p.definition.clone()));
        definitions.push(self.selector.clone());
        definitions.extend(self.custody.iter().map(|p|p.definition.clone()));
        validate_independent_definitions(&definitions)?;
        if self.selector.domain!=Domain::PrimaryMountPolicy ||
            definitions.iter().any(|d|d.tpm_identity!=self.selector.tpm_identity){
            return Err(Error::Authentication);
        }
        Ok(definitions)
    }
    fn config(&self,profile:&Profile,i:usize)->Result<independent_custody::Config,Error>{
        let p=&self.custody[i];
        let (device,provisioning,purpose)=if i<7{
            let d=&profile.authorities[i].definition;
            (d.device,d.binding()?,Purpose::TpmNvAuth)
        }else if i==7{
            let r=profile.config.request;
            (r.device,r.binding,Purpose::DataKey)
        }else{(self.selector.device,self.selector.binding()?,Purpose::TpmNvAuth)};
        if p.definition.domain!=Domain::Custody || p.definition.device!=device ||
            p.initial==[0;32] || p.genesis_pin_digest==[0;32]{
            return Err(Error::InvalidContext);
        }
        let provider_binding=p.definition.binding()?;
        if provider_binding==provisioning{return Err(Error::InvalidContext);}
        Ok(independent_custody::Config{device,purpose,provisioning,provider_binding,
            initial:p.initial,genesis_pin_digest:p.genesis_pin_digest})
    }
    /// Candidate commitment to sign or pin in independent maintenance
    /// configuration. This does not confer authority by itself.
    /// The caller must NOT obtain expected from an adjacent disk file.
    pub fn commitment(&self,profile:&Profile,keys:&[Vec<u8>],bundles:&[SignedEnvelope<'_>;8],
        bootstrap:&SignedEnvelope<'_>)->Result<[u8;32],Error>{
        if self.device==[0;32] || self.device==profile.device ||
            self.device==profile.config.source || self.device==profile.config.pool{
            return Err(Error::InvalidContext);
        }
        let ranges=self.ranges();
        for (i,&(s,n)) in ranges.iter().enumerate(){
            let end=s.checked_add(n).ok_or(Error::InvalidContext)?;
            if end>self.blocks || ranges[..i].iter().any(|&(p,m)|s<p+m && p<end){
                return Err(Error::InvalidContext);
            }
        }
        self.definitions(profile)?;
        let custody=core::array::from_fn(|i|self.custody[i].definition.clone());
        let policy=Policy::prepare(profile,&self.selector,&custody,keys,bundles)?;
        let m=Manifest::decode(bootstrap.manifest)?;
        let cfg=self.config(profile,8)?;
        if m.context.device!=cfg.device || m.context.purpose!=cfg.purpose ||
            m.binding!=cfg.provisioning || bootstrap.keys!=keys ||
            Manifest::for_envelope(m.context,m.binding,bootstrap.envelope)?!=m{
            return Err(Error::Authentication);
        }
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso independent primary custody placement v1\0");
        h.update(self.device);h.update(self.blocks.to_le_bytes());
        h.update(self.policy_slot.to_le_bytes());h.update(digest(&policy.encode()?));
        h.update(digest(bootstrap.manifest));
        for (i,p) in self.custody.iter().enumerate(){
            let config=self.config(profile,i)?;
            h.update(config.provider_binding);h.update(config.device);
            h.update(config.provisioning);h.update((config.purpose as u32).to_le_bytes());
            h.update(config.initial);h.update(config.genesis_pin_digest);
            h.update(p.provider_slot.to_le_bytes());h.update(p.seed_slot.to_le_bytes());
        }
        Ok(h.finalize().into())
    }

    /// Check all public provisioning and signatures before requesting
    /// any TPM channel, opening a disk region or using a protector.
    pub fn check(&self,profile:&Profile,observed:[u8;32],authorized:[u8;32],
        keys:&[Vec<u8>],trusted_keyring:[u8;32],bundles:&[SignedEnvelope<'_>;8],
        bootstrap:&SignedEnvelope<'_>,signature:&[u8])->Result<(),Error>{
        if observed!=self.device || authorized==[0;32] ||
            self.commitment(profile,keys,bundles,bootstrap)?!=authorized ||
            keyring_commitment(keys)?!=trusted_keyring{
            return Err(Error::Authentication);
        }
        let custody=core::array::from_fn(|i|self.custody[i].definition.clone());
        let policy=Policy::prepare(profile,&self.selector,&custody,keys,bundles)?;
        if !soso_firma::verify_primary_mount_policy(&policy.encode()?,signature,keys) ||
            bundles.iter().chain(core::iter::once(bootstrap)).any(|b|
                !soso_firma::verify_secret_manifest(b.manifest,b.signature,keys)){
            return Err(Error::Authentication);
        }
        Ok(())
    }
}

fn distinct_secrets(secrets:&[BootstrapSecrets;9])->Result<(),Error>{
    for (i,p) in secrets.iter().enumerate(){
        if p.auth[..]==[0;32] || p.protector[..]==[0;32] || *p.auth==*p.protector ||
            secrets[..i].iter().any(|q|*q.auth==*p.auth || *q.auth==*p.protector ||
                *q.protector==*p.auth || *q.protector==*p.protector){
            return Err(Error::Authentication);
        }
    }
    Ok(())
}

/// Recover an already provisioned profile from the separately identified
/// custody medium. All nineteen regions share one exclusive device lease;
/// no selected root is initialized/rotated and no raw parent handle is
/// passed to the consumer. One physical TPM transport owns all seventeen
/// independent indices. The caller must authenticate hardware identities
/// and supply independently protected bootstrap material and layout pin.
/// The consumer separately acquires the payload namespace and holds its
/// physical fence through the final policy check.
pub fn with_media<D:BlockDevice,T:Transport,C:AuthorizedConsumer<T>>(
    media:&Media,profile:&Profile,device:&mut D,observed:[u8;32],authorized:[u8;32],
    transport:T,secrets:[BootstrapSecrets;9],keys:&[Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[SignedEnvelope<'_>;8],bootstrap:&SignedEnvelope<'_>,signature:&[u8],
    consumer:&mut C)->Result<C::Output,Error>{
    media.check(profile,observed,authorized,keys,trusted_keyring,bundles,bootstrap,signature)?;
    distinct_secrets(&secrets)?;
    let transport=TransportSet::new(transport,media.definitions(profile)?)?;
    let mut lease=DeviceLease::new(device,media.blocks).map_err(|_|Error::Authentication)?;
    let mut regions=lease.split_local(&media.ranges()).map_err(|_|Error::Authentication)?;
    let (policy_region,others)=regions.split_at_mut(1);
    let (provider_regions,seed_regions)=others.split_at_mut(9);
    let mut clients=Vec::new();
    let mut protectors=Vec::new();
    clients.try_reserve_exact(9).map_err(|_|Error::InvalidContext)?;
    protectors.try_reserve_exact(9).map_err(|_|Error::InvalidContext)?;
    for (p,s) in media.custody.iter().zip(secrets){
        clients.push(transport.independent_custodian(&p.definition,s.auth)?);
        protectors.push(s.protector);
    }
    let mut provider_slots=Vec::new();
    let mut seed_slots=Vec::new();
    provider_slots.try_reserve_exact(9).map_err(|_|Error::InvalidContext)?;
    seed_slots.try_reserve_exact(9).map_err(|_|Error::InvalidContext)?;
    for (p,s) in provider_regions.iter_mut().zip(seed_regions){
        provider_slots.push(BlockSlots::new(p)?);
        seed_slots.push(BlockCustodySlots::new(s)?);
    }
    let mut providers=Vec::new();
    providers.try_reserve_exact(9).map_err(|_|Error::InvalidContext)?;
    for (i,((client,slots),protector)) in clients.iter_mut().zip(provider_slots.iter_mut())
        .zip(protectors).enumerate(){
        let cfg=media.config(profile,i)?;
        let j=Journal::new(client,slots,Domain::Custody,cfg.provider_binding)?;
        providers.push(Provider::new(j,cfg,protector)?);
    }
    let mut managers=Vec::new();
    managers.try_reserve_exact(9).map_err(|_|Error::InvalidContext)?;
    for (i,(provider,slots)) in providers.iter_mut().zip(seed_slots.iter_mut()).enumerate(){
        let cfg=media.config(profile,i)?;
        managers.push(Manager::new(provider,slots,cfg.device,cfg.provisioning)?);
    }
    let (mount,boot)=managers.split_at_mut(8);
    let mut policy_nv=transport.from_custody(&media.selector,&mut boot[0],bootstrap)?;
    let mut policy_slots=BlockSlots::new(&mut policy_region[0])?;
    let mut journal=Journal::new(&mut policy_nv,&mut policy_slots,Domain::PrimaryMountPolicy,
        media.selector.binding()?)?;
    let custody=core::array::from_fn(|i|media.custody[i].definition.clone());
    let mount=mount.try_into().map_err(|_|Error::InvalidContext)?;
    with_authorized(profile,&media.selector,&custody,&mut journal,signature,keys,
        trusted_keyring,bundles,mount,&transport,consumer)
}

#[cfg(test)]
mod tests{
    use super::*;
    fn secrets()->[BootstrapSecrets;9]{
        core::array::from_fn(|i|BootstrapSecrets{
            auth:Zeroizing::new([i as u8+1;32]),
            protector:Zeroizing::new([i as u8+32;32])})
    }
    #[test]
    fn bootstrap_rejects_all_cross_role_secret_reuse(){
        assert!(distinct_secrets(&secrets()).is_ok());
        let mut s=secrets();s[0].auth=Zeroizing::new([0;32]);
        assert!(distinct_secrets(&s).is_err());
        let mut s=secrets();s[0].protector=Zeroizing::new([1;32]);
        assert!(distinct_secrets(&s).is_err());
        let mut s=secrets();s[8].auth=Zeroizing::new([1;32]);
        assert!(distinct_secrets(&s).is_err());
        let mut s=secrets();s[8].auth=Zeroizing::new([32;32]);
        assert!(distinct_secrets(&s).is_err());
        let mut s=secrets();s[8].protector=Zeroizing::new([1;32]);
        assert!(distinct_secrets(&s).is_err());
        let mut s=secrets();s[8].protector=Zeroizing::new([32;32]);
        assert!(distinct_secrets(&s).is_err());
    }
}
