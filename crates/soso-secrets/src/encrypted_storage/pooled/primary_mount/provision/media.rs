//! Physical placement and bootstrap for the signed Primary mount policy.
//! This is an independently pinned, immutable provisioning layout, not
//! a disk-discovered configuration. The ninth custody provider unlocks
//! the policy selector without depending on the policy it selects.
//! No root, protector, seed or authValue is persisted here in plaintext.
use super::*;
pub mod ota;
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

use crate::custody::publication::Genesis;

/// External one-time authorization for provisioning. The independently
/// pinned media commitment includes all nine exact genesis pins. This
/// additional commitment binds the policy's initial NV digest too.
/// Never derive the expected authorization from the target medium.
pub fn genesis_commitment(placement:[u8;32],policy_initial:[u8;32])->Result<[u8;32],Error>{
    if placement==[0;32] || policy_initial==[0;32]{return Err(Error::InvalidContext);}
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso independent primary custody genesis v1\0");
    h.update(placement);h.update(policy_initial);Ok(h.finalize().into())
}

pub struct GenesisPlan{
    pub policy_initial:[u8;32],
    pub authorized:[u8;32],
    pub custodians:[Genesis;9],
}

fn bundle_at<'a,'b>(bundles:&'a [SignedEnvelope<'b>;8],bootstrap:&'a SignedEnvelope<'b>,i:usize)
    ->&'a SignedEnvelope<'b>{
    if i<8{&bundles[i]}else{bootstrap}
}

impl GenesisPlan{
    fn check(&self,media:&Media,profile:&Profile,placement:[u8;32],
        secrets:&[BootstrapSecrets;9],bundles:&[SignedEnvelope<'_>;8],
        bootstrap:&SignedEnvelope<'_>)->Result<Vec<Zeroizing<[u8;32]>>,Error>{
        if self.authorized!=genesis_commitment(placement,self.policy_initial)?{
            return Err(Error::Authentication);
        }
        // Verify all wrapped seeds and hybrid envelopes before any NV
        // change. Retain plaintext only in zeroizing local objects; reject
        // cross-role reuse between recovered credentials and bootstrap
        // material or symmetric custody roots.
        let mut recovered:Vec<Zeroizing<[u8;32]>>=Vec::new();
        recovered.try_reserve_exact(9).map_err(|_|Error::InvalidContext)?;
        for (i,g) in self.custodians.iter().enumerate(){
            let cfg=media.config(profile,i)?;
            if digest(&g.pin.encode()?)!=cfg.genesis_pin_digest ||
                g.pin.binding.context.device!=cfg.device ||
                g.pin.binding.context.purpose!=cfg.purpose ||
                g.pin.binding.provisioning!=cfg.provisioning ||
                secrets.iter().any(|s|g.root_matches(&s.auth)||g.root_matches(&s.protector)){
                return Err(Error::Authentication);
            }
            let secret=g.verify(bundle_at(bundles,bootstrap,i))?;
            if secrets.iter().any(|s|*secret==*s.auth || *secret==*s.protector) ||
                self.custodians.iter().any(|other|other.root_matches(&secret)) ||
                recovered.iter().any(|other|**other==*secret){
                return Err(Error::Authentication);
            }
            recovered.push(secret);
        }
        // Roots themselves are independent even between providers.
        for (i,g) in self.custodians.iter().enumerate(){
            if self.custodians[..i].iter().any(|other|g.same_root(other)){
                return Err(Error::Authentication);
            }
        }
        Ok(recovered)
    }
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
    with_media_inner(media,profile,device,observed,authorized,transport,secrets,keys,trusted_keyring,
        bundles,bootstrap,signature,None,None,None,None,None,consumer)
}

/// Explicit initialization/resume of the external custody medium only.
/// All TPM indices must already be independently provisioned with the
/// exact definitions, authValues and initial digests. Never define,
/// clear or reset an NV index. No target data/pool mutation is needed.
/// The policy is selected LAST, after nine confirmed genesis records.
/// After an ambiguous failure discard the leases, reopen and present
/// the SAME authorized plan. An already selected exact plan is a no-op;
/// rotated, substituted or corrupt records are rejected, not repaired.
/// The caller keeps all roots/records in independent protected custody
/// until completion. Recovery with with_media never invokes this path.
pub fn provision_media<D:BlockDevice,T:Transport>(
    media:&Media,profile:&Profile,device:&mut D,observed:[u8;32],authorized:[u8;32],
    transport:T,secrets:[BootstrapSecrets;9],keys:&[Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[SignedEnvelope<'_>;8],bootstrap:&SignedEnvelope<'_>,signature:&[u8],
    genesis:GenesisPlan)->Result<(),Error>{
    struct Confirm;
    impl<T:Transport> AuthorizedConsumer<T> for Confirm{
        type Output=();
        fn consume(&mut self,profile:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],_:&DataKey)->Result<(),Error>{
            profile.check(profile.device,authorized,clients)
        }
    }
    with_media_inner(media,profile,device,observed,authorized,transport,secrets,keys,trusted_keyring,
        bundles,bootstrap,signature,Some(genesis),None,None,None,None,&mut Confirm)
}

fn with_media_inner<D:BlockDevice,T:Transport,C:AuthorizedConsumer<T>>(
    media:&Media,profile:&Profile,device:&mut D,observed:[u8;32],authorized:[u8;32],
    transport:T,secrets:[BootstrapSecrets;9],keys:&[Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[SignedEnvelope<'_>;8],bootstrap:&SignedEnvelope<'_>,signature:&[u8],
    genesis:Option<GenesisPlan>,extension:Option<ota::Recovery<'_,'_>>,
    extension_genesis:Option<ota::GenesisPlan>,selector:Option<ota::selector::Recovery<'_,'_>>,
    selector_genesis:Option<ota::GenesisPlan>,consumer:&mut C)->Result<C::Output,Error>{
    media.check(profile,observed,authorized,keys,trusted_keyring,bundles,bootstrap,signature)?;
    distinct_secrets(&secrets)?;
    let recovered=genesis.as_ref().map(|plan|
        plan.check(media,profile,authorized,&secrets,bundles,bootstrap)).transpose()?;
    let mut definitions=media.definitions(profile)?;
    let mut ranges=media.ranges().to_vec();
    if let Some(extra)=&extension{
        if genesis.is_some(){return Err(Error::Authentication);}
        extra.check(media,profile,authorized,keys,&secrets)?;
        definitions.try_reserve_exact(2).map_err(|_|Error::InvalidContext)?;
        definitions.push(extra.extension.inventory.authority.definition.clone());
        definitions.push(extra.extension.custody.definition.clone());
        ranges.try_reserve_exact(2).map_err(|_|Error::InvalidContext)?;
        ranges.extend(extra.extension.ranges());
    }
    let extension_secret=match (&extension,&extension_genesis){
        (Some(extra),Some(plan))=>Some(plan.check(profile,extra,&secrets)?),
        (_,None)=>None,
        _=>return Err(Error::Authentication),
    };
    // The selector custodian exists only on top of a selected inventory
    // custodian: their two one-time genesis plans never run together.
    let selector_secret=match (&selector,&extension){
        (Some(s),Some(extra)) if extension_genesis.is_none()=>{
            s.check(media,profile,keys,extra,&secrets)?;
            definitions.try_reserve_exact(2).map_err(|_|Error::InvalidContext)?;
            definitions.push(s.extension.selector.authority.definition.clone());
            definitions.push(s.extension.custody.definition.clone());
            ranges.try_reserve_exact(2).map_err(|_|Error::InvalidContext)?;
            ranges.extend(s.extension.ranges());
            selector_genesis.as_ref().map(|plan|s.check_genesis(plan,extra,&secrets)).transpose()?
        },
        (None,_) if selector_genesis.is_none()=>None,
        _=>return Err(Error::Authentication),
    };
    let transport=TransportSet::new(transport,definitions)?;
    if let (Some(s),Some(secret))=(&selector,&selector_secret){
        let authority=&s.extension.selector.authority;
        if transport.probe_genesis(&authority.definition,secret)?!=authority.initial{
            return Err(Error::Authentication);
        }
    }
    if let (Some(extra),Some(secret))=(&extension,&extension_secret){
        let authority=&extra.extension.inventory.authority;
        if transport.probe_genesis(&authority.definition,secret)?!=authority.initial{
            return Err(Error::Authentication);
        }
    }
    let policy_observed=if let Some(recovered)=recovered{
        for (i,p) in profile.authorities.iter().enumerate(){
            // The mount indices may already select a catalog. Prove
            // credentials against them; never reset or advance them.
            if transport.probe_genesis(&p.definition,&recovered[i])?==[0;32]{
                return Err(Error::Authentication);
            }
        }
        let value=transport.probe_genesis(&media.selector,&recovered[8])?;
        if value==[0;32]{return Err(Error::Authentication);}
        Some(value)
    }else{None};
    let mut lease=DeviceLease::new(device,media.blocks).map_err(|_|Error::Authentication)?;
    let mut regions=lease.split_local(&ranges).map_err(|_|Error::Authentication)?;
    let (baseline_regions,extra_regions)=regions.split_at_mut(19);
    let (policy_region,others)=baseline_regions.split_at_mut(1);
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
    // Preflight every independent selector before making any change.
    // The policy credential is itself recoverable only after its
    // bootstrap provider is selected, so confirm that provider first.
    let mut pending=None;
    if let Some(plan)=genesis{
        let mut selected=[false;9];
        for i in 0..9{
            selected[i]=managers[i].genesis_selected(&plan.custodians[i],
                bundle_at(bundles,bootstrap,i))?;
        }
        let policy_observed=policy_observed.ok_or(Error::Authentication)?;
        // Reject unreachable publication histories before writing even
        // the bootstrap root. A lost response may leave the current
        // provider selected, but no subsequent provider can be selected.
        if !reachable_genesis_selection(&selected,policy_observed!=plan.policy_initial){
            return Err(Error::Authentication);
        }
        let mut records=plan.custodians.map(Some);
        managers[8].resume_genesis(records[8].take().ok_or(Error::Authentication)?,bootstrap)?;
        pending=Some((plan.policy_initial,selected,records));
    }
    let (mount,boot)=managers.split_at_mut(8);
    let mut policy_nv=transport.from_custody(&media.selector,&mut boot[0],bootstrap)?;
    let mut policy_slots=BlockSlots::new(&mut policy_region[0])?;
    let mut journal=Journal::new(&mut policy_nv,&mut policy_slots,Domain::PrimaryMountPolicy,
        media.selector.binding()?)?;
    let custody=core::array::from_fn(|i|media.custody[i].definition.clone());
    if let Some((initial,selected,mut records))=pending{
        let policy=Policy::prepare(profile,&media.selector,&custody,keys,bundles)?;
        let checkpoint=policy.checkpoint()?;
        match journal.current_or_unused(initial)?{
            Some(c)=>{
                // A selected policy cannot coexist with an incomplete
                // genesis. Do not initialize any remaining providers.
                if c!=checkpoint || selected.iter().any(|&v|!v){
                    return Err(Error::Authentication);
                }
            },
            None=>{
                for i in 0..8{
                    mount[i].resume_genesis(records[i].take().ok_or(Error::Authentication)?,&bundles[i])?;
                }
                policy.provision(&mut journal,initial,digest(&checkpoint.payload),signature,keys,trusted_keyring)?;
            },
        }
    }
    // In explicit extension genesis the base policy must already be
    // selected. Compare new material against every selected baseline
    // root and credential before the first new custody write.
    let fresh=match (&extension,&extension_genesis,&extension_secret){
        (Some(extra),Some(plan),Some(secret))=>Some((&plan.custodian,secret,
            Zeroizing::new([*extra.secrets.auth,*extra.secrets.protector]))),
        _=>match (&selector,&selector_genesis,&selector_secret){
            (Some(s),Some(plan),Some(secret))=>Some((&plan.custodian,secret,
                Zeroizing::new([*s.secrets.auth,*s.secrets.protector]))),
            _=>None,
        },
    };
    if let Some((custodian,secret,bootstrap_pair))=&fresh{
        let policy=Policy::prepare(profile,&media.selector,&custody,keys,bundles)?;
        policy.verify(&journal,signature,keys,trusted_keyring)?;
        if journal.current()?!=policy.checkpoint()?{return Err(Error::Authentication);}
        for (manager,bundle) in mount.iter_mut().zip(bundles){
            manager.check_disjoint_genesis(bundle,custodian,secret,bootstrap_pair)?;
        }
        boot[0].check_disjoint_genesis(bootstrap,custodian,secret,bootstrap_pair)?;
    }
    let mount=mount.try_into().map_err(|_|Error::InvalidContext)?;
    // One extra custodian on its own pair of regions. Everything lives
    // until the end of the calling block, borrowed by its manager.
    macro_rules! open_custodian{
        ($manager:ident,$cfg:expr,$recovery:ident,$provider:expr,$seed:expr)=>{
            let cfg=$cfg;
            let mut client=transport.independent_custodian(&$recovery.extension.custody.definition,
                $recovery.secrets.auth)?;
            let mut slots=BlockSlots::new($provider)?;
            let provider_journal=Journal::new(&mut client,&mut slots,Domain::Custody,cfg.provider_binding)?;
            let mut provider=Provider::new(provider_journal,cfg,$recovery.secrets.protector)?;
            let mut seed=BlockCustodySlots::new($seed)?;
            let mut $manager=Manager::new(&mut provider,&mut seed,cfg.device,cfg.provisioning)?;
        }
    }
    if let Some(extra)=extension{
        let (inventory_regions,selector_regions)=extra_regions.split_at_mut(2);
        let [provider_region,seed_region]=inventory_regions else{return Err(Error::Authentication);};
        open_custodian!(manager,extra.extension.config(profile)?,extra,provider_region,seed_region);
        if let (Some(_),Some((custodian,secret,bootstrap_pair)))=(&selector_genesis,&fresh){
            manager.check_disjoint_genesis(extra.bundle,custodian,secret,bootstrap_pair)?;
        }
        drop(fresh);drop(extension_secret);drop(selector_secret);
        if let Some(s)=selector{
            let [provider_region,seed_region]=selector_regions else{return Err(Error::Authentication);};
            open_custodian!(selector_manager,s.extension.config()?,s,provider_region,seed_region);
            let mut inner=ota::selector::Scoped{extension:s.extension,bundle:s.bundle,
                manager:&mut selector_manager,transport:&transport,consumer,genesis:selector_genesis};
            let mut scoped=ota::Scoped{extension:extra.extension,bundle:extra.bundle,
                manager:&mut manager,transport:&transport,consumer:&mut inner,genesis:None};
            with_authorized(profile,&media.selector,&custody,&mut journal,signature,keys,
                trusted_keyring,bundles,mount,&transport,&mut scoped)
        }else{
            let mut scoped=ota::Scoped{extension:extra.extension,bundle:extra.bundle,
                manager:&mut manager,transport:&transport,consumer,genesis:extension_genesis};
            with_authorized(profile,&media.selector,&custody,&mut journal,signature,keys,
                trusted_keyring,bundles,mount,&transport,&mut scoped)
        }
    }else{
        with_authorized(profile,&media.selector,&custody,&mut journal,signature,keys,
            trusted_keyring,bundles,mount,&transport,consumer)
    }
}

// Genesis publishes bootstrap (8), then mount providers (0..8),
// then the policy. Only a prefix of that sequence is recoverable.
fn reachable_genesis_selection(selected:&[bool;9],policy_selected:bool)->bool{
    let mut missing=false;
    for present in core::iter::once(selected[8]).chain(selected[..8].iter().copied()){
        if present && missing{return false;}
        missing|=!present;
    }
    !policy_selected || !missing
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
    fn only_genesis_publication_prefixes_can_resume(){
        for mask in 0u16..(1<<9){
            let selected=core::array::from_fn(|i|mask&(1<<i)!=0);
            let is_prefix=(0usize..=9).any(|n|{
                let mut expected=[false;9];
                if n>0{
                    expected[8]=true;
                    expected[..n-1].fill(true);
                }
                selected==expected
            });
            assert_eq!(reachable_genesis_selection(&selected,false),is_prefix);
            assert_eq!(reachable_genesis_selection(&selected,true),mask==511);
        }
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
