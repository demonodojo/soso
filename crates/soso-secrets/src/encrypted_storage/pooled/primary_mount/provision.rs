//! Independently selected, hybrid-signed immutable mount provisioning.
//! No initialization during recovery, no raw secret imports, no fallback.
//! The policy and eight custody selectors live on independently leased
//! media outside the mounted namespace. The caller authenticates their
//! physical identity, pins the provisioning keyring, and quiesces all
//! other consumers. This module does not claim hardware attestation.
use super::*;
pub mod media;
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

    /// Opt in explicitly to the independently pinned inventory extension.
    /// The default cannot fall back to an ordinary mount consumer.
    fn consume_with_inventory(&mut self,_profile:&Profile,_authorized:[u8;32],
        _clients:&mut [Client<Channel<'_,T>>;7],_key:&DataKey,
        _placement:&super::ota::Placement,_placement_pin:[u8;32],
        _inventory:&mut Client<Channel<'_,T>>)->Result<Self::Output,Error>{
        Err(Error::Authentication)
    }

    /// Opt in to the inventory together with the auxiliary selector.
    /// The default cannot fall back to either narrower consumer.
    fn consume_with_selector(&mut self,_profile:&Profile,_authorized:[u8;32],
        _clients:&mut [Client<Channel<'_,T>>;7],_key:&DataKey,
        _placement:&super::ota::Placement,_placement_pin:[u8;32],
        _inventory:&mut Client<Channel<'_,T>>,
        _selector:&super::ota::selector::Selector,_selector_pin:[u8;32],
        _selector_nv:&mut Client<Channel<'_,T>>)->Result<Self::Output,Error>{
        Err(Error::Authentication)
    }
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

#[cfg(test)]
mod tests{
    use super::*;
    use crate::{Context,block::{self,BlockContext,Kind,PLAINTEXT_BYTES},
        custody::{self,Binding,BootstrapPin,Root,RECORD_BYTES},nv_checkpoint::BlockSlots};
    use block_dev::MemBlockDevice;
    use soso_hw::tpm::nv;
    use sosofs::shared_policy::journal::authority::nv_extend::NvDigest as WireNvDigest;
    use ed25519_dalek::Signer as _;
    use ml_dsa::{Keypair,KeyExport,MlDsa65,Seed};
    use zeroize::Zeroizing;

    fn definition(i:u8,domain:Domain,device:[u8;16])->Definition{
        let mut name=[i+1;34];name[..2].copy_from_slice(&nv::SHA256.to_be_bytes());
        Definition{device,tpm_identity:[9;32],domain,index:0x01501240+u32::from(i),name,
            attributes:nv::AUTHREAD|nv::WRITTEN|(1<<2)|0x40,policy:Vec::new()}
    }
    fn profile()->Profile{
        let request=GenesisRequest{device:[2;16],binding:[3;32],key_epoch:1,
            layout:Layout::Pairs,physical_blocks:64};
        Profile{device:[11;32],geometry:DynamicGeometry::new(544,(16,512),(0,2)).unwrap(),
            config:Config{source:[4;32],pool:[5;32],request,guarantee:64,floor:0},
            transaction:[6;32],authorities:core::array::from_fn(|i|AuthorityPlacement{
                definition:definition(i as u8,DOMAINS[i],request.device),
                slot_start:2*i as u64,initial:[i as u8+10;32]})}
    }
    struct Nv{binding:[u8;32],value:[u8;32]}
    impl WireNvDigest for Nv{
        fn read_authenticated(&mut self)->Result<[u8;32],sosofs::FsError>{Ok(self.value)}
        fn extend_once(&mut self,old:[u8;32],c:[u8;32])->Result<[u8;32],sosofs::FsError>{
            if old!=self.value{return Err(sosofs::FsError::Io);}
            let mut input=[0;64];input[..32].copy_from_slice(&old);
            input[32..].copy_from_slice(&c);self.value=digest(&input);Ok(self.value)
        }
    }
    impl NvDigest for Nv{
        fn domain(&self)->Domain{Domain::PrimaryMountPolicy}
        fn binding(&self)->[u8;32]{self.binding}
    }
    struct Provider{identity:[u8;32],root:[u8;32],pin:BootstrapPin,calls:usize}
    impl RootProvider for Provider{
        fn checkpoint_binding(&self)->Option<[u8;32]>{Some(self.identity)}
        fn current(&mut self)->Result<Option<(Root,BootstrapPin)>,Error>{
            self.calls+=1;Ok(Some((Root::import(Zeroizing::new(self.root))?,self.pin)))
        }
        fn compare_exchange(&mut self,_:Option<BootstrapPin>,_:Root,_:BootstrapPin)->Result<(),Error>{
            panic!("mount must never update custody")
        }
    }
    struct SeedSlots{record:[u8;RECORD_BYTES],slot:u8}
    impl CustodySlots for SeedSlots{
        fn read(&mut self,slot:u8)->Result<[u8;RECORD_BYTES],Error>{
            if slot!=self.slot{return Err(Error::Authentication);}Ok(self.record)
        }
        fn write(&mut self,_:u8,_:&[u8;RECORD_BYTES])->Result<(),Error>{panic!("read-only custody")}
        fn flush(&mut self)->Result<(),Error>{panic!("read-only custody")}
    }
    struct NoWire;
    impl Transport for NoWire{
        fn exchange(&mut self,_:&[u8],_:&mut [u8])->Result<usize,Error>{
            panic!("credential recovery does not submit a mount NV command")
        }
    }
    struct Check{calls:usize}
    impl AuthorizedConsumer<NoWire> for Check{
        type Output=();
        fn consume(&mut self,p:&Profile,pin:[u8;32],clients:&mut [Client<Channel<'_,NoWire>>;7],
            key:&DataKey)->Result<(),Error>{
            p.check(p.device,pin,clients)?;
            let r=p.config.request;
            let c=BlockContext{device:r.device,key_epoch:r.key_epoch,generation:1,
                physical:2,owner:1,logical:0,kind:Kind::Data};
            let bytes=block::seal_block(key,c,&[0x5a;PLAINTEXT_BYTES])?;
            assert_eq!(&block::open_block(key,c,digest(&bytes),&bytes)?[..],&[0x5a;PLAINTEXT_BYTES]);
            self.calls+=1;Ok(())
        }
    }
    #[test]
    fn provisioned_primary_requires_selected_hybrid_policy_and_exact_custody(){
        let p=profile();let request=p.config.request;
        let selector=definition(7,Domain::PrimaryMountPolicy,request.device);
        let custody=core::array::from_fn(|i|definition(8+i as u8,Domain::Custody,request.device));
        let ed=ed25519_dalek::SigningKey::from_bytes(&[1;32]);
        let mut seed=Seed::default();seed.fill(2);
        let pq=ml_dsa::SigningKey::<MlDsa65>::from_seed(&seed);
        let sign=|message:&[u8]|{
            let sig:ml_dsa::Signature<MlDsa65>=signature::Signer::sign(&pq,message);
            let mut bytes=Vec::from(ed.sign(message).to_bytes());
            bytes.extend_from_slice(sig.encode().as_slice());bytes
        };
        let mut public=Vec::from(ed.verifying_key().to_bytes());
        public.extend_from_slice(pq.verifying_key().to_bytes().as_slice());
        let keys=[public];
        let trusted=keyring_commitment(&keys).unwrap();
        let mut providers=Vec::new();let mut slots=Vec::new();let mut material=Vec::new();
        for i in 0..8{
            let purpose=if i<7{Purpose::TpmNvAuth}else{Purpose::DataKey};
            let binding=if i<7{p.authorities[i].definition.binding().unwrap()}else{request.binding};
            let seed=[0x31+i as u8;crate::SEED_BYTES];
            let public=crate::public_key(&seed).unwrap();
            let context=Context{device:request.device,recipient:digest(&public),
                revision:1,purpose};
            let envelope=crate::seal(&public,context,&[0x41+i as u8;32]).unwrap();
            let manifest=Manifest::for_envelope(context,binding,&envelope).unwrap().encode().unwrap();
            let signature=sign(&soso_firma::secret_manifest_message(&manifest).unwrap());
            let root_bytes=[0x51+i as u8;32];
            let root=Root::import(Zeroizing::new(root_bytes)).unwrap();
            let custody_binding=Binding{context,provisioning:binding,root_epoch:1};
            let record=custody::seal_seed(&root,custody_binding,&seed).unwrap();
            let pin=BootstrapPin{binding:custody_binding,manifest_digest:digest(&manifest),
                custody_digest:digest(&record)};
            providers.push(Provider{identity:custody[i].binding().unwrap(),
                root:root_bytes,pin,calls:0});
            slots.push(SeedSlots{record,slot:pin.slot().unwrap()});
            material.push((manifest,signature,envelope));
        }
        let bundles=core::array::from_fn(|i|SignedEnvelope{manifest:&material[i].0,
            signature:&material[i].1,envelope:&material[i].2,keys:&keys});
        let policy=Policy::prepare(&p,&selector,&custody,&keys,&bundles).unwrap();
        let record=policy.encode().unwrap();
        let sig=sign(&soso_firma::primary_mount_policy_message(&record).unwrap());
        assert!(!soso_firma::verify_primary_mount_policy(&record,&sig[..64],&keys));
        assert!(!soso_firma::verify_primary_mount_policy(&record,&material[0].1,&keys));
        // Independent, ninth custody: the selector's authValue is
        // itself a hybrid envelope and is not unlocked by its policy.
        let seed=[0x79;crate::SEED_BYTES];
        let public=crate::public_key(&seed).unwrap();
        let context=Context{device:selector.device,recipient:digest(&public),
            revision:1,purpose:Purpose::TpmNvAuth};
        let envelope=crate::seal(&public,context,&[0x7a;32]).unwrap();
        let manifest=Manifest::for_envelope(context,selector.binding().unwrap(),&envelope)
            .unwrap().encode().unwrap();
        let bootstrap_sig=sign(&soso_firma::secret_manifest_message(&manifest).unwrap());
        let bootstrap=SignedEnvelope{manifest:&manifest,signature:&bootstrap_sig,envelope:&envelope,keys:&keys};
        use super::media::{Media,CustodyPlacement,BootstrapSecrets,with_media};
        let media=Media{device:[0x70;32],blocks:64,policy_slot:1,selector:selector.clone(),
            custody:core::array::from_fn(|i|CustodyPlacement{
                definition:if i<8{custody[i].clone()}else{definition(16,Domain::Custody,selector.device)},
                provider_slot:3+2*i as u64,seed_slot:23+2*i as u64,
                initial:[0x80+i as u8;32],genesis_pin_digest:[0x90+i as u8;32]})};
        let media_pin=media.commitment(&p,&keys,&bundles,&bootstrap).unwrap();
        media.check(&p,media.device,media_pin,&keys,trusted,&bundles,&bootstrap,&sig).unwrap();
        let mut other=media.clone();other.device=p.device;
        assert!(other.commitment(&p,&keys,&bundles,&bootstrap).is_err());
        let mut other=media.clone();other.custody[8].definition=other.custody[7].definition.clone();
        assert!(other.commitment(&p,&keys,&bundles,&bootstrap).is_err());
        let mut other=media.clone();other.custody[8].seed_slot=other.custody[0].provider_slot;
        assert!(other.commitment(&p,&keys,&bundles,&bootstrap).is_err());
        let mut other=media.clone();other.policy_slot=u64::MAX;
        assert!(other.commitment(&p,&keys,&bundles,&bootstrap).is_err());
        let mut other=media.clone();other.custody[0].seed_slot=63;
        assert!(other.commitment(&p,&keys,&bundles,&bootstrap).is_err());
        let mut other=media.clone();other.custody[0].seed_slot=43;
        assert_ne!(other.commitment(&p,&keys,&bundles,&bootstrap).unwrap(),media_pin);
        assert!(other.check(&p,media.device,media_pin,&keys,trusted,&bundles,&bootstrap,&sig).is_err());
        let mut other=media.clone();other.custody[0].initial=[0x77;32];
        assert_ne!(other.commitment(&p,&keys,&bundles,&bootstrap).unwrap(),media_pin);
        assert!(other.check(&p,media.device,media_pin,&keys,trusted,&bundles,&bootstrap,&sig).is_err());
        assert!(media.check(&p,[0x71;32],media_pin,&keys,trusted,&bundles,&bootstrap,&sig).is_err());
        assert!(media.commitment(&p,&keys,&bundles,&bundles[0]).is_err());
        let bad_bootstrap=SignedEnvelope{manifest:&manifest,signature:&bootstrap_sig[..64],envelope:&envelope,keys:&keys};
        assert!(media.check(&p,media.device,media_pin,&keys,trusted,&bundles,&bad_bootstrap,&sig).is_err());
        // OTA extension is independently pinned without changing the
        // existing signed policy format. Use a direct Primary profile.
        {
            use super::media::ota::{Extension,Recovery,with_ota_media};
            let mut direct=p.clone();direct.config.source=[0;32];
            let direct_policy=Policy::prepare(&direct,&selector,&custody,&keys,&bundles).unwrap();
            let direct_sig=sign(&soso_firma::primary_mount_policy_message(&direct_policy.encode().unwrap()).unwrap());
            let base_pin=media.commitment(&direct,&keys,&bundles,&bootstrap).unwrap();
            let inventory=super::super::ota::Placement{authority:AuthorityPlacement{
                definition:definition(17,Domain::OtaInventory,request.device),
                slot_start:14,initial:[0xa1;32]}};
            let extension=Extension{inventory,custody:CustodyPlacement{
                definition:definition(18,Domain::Custody,request.device),
                provider_slot:43,seed_slot:45,initial:[0xa2;32],genesis_pin_digest:[0xa3;32]}};
            let seed=[0xa4;crate::SEED_BYTES];
            let public=crate::public_key(&seed).unwrap();
            let context=Context{device:request.device,recipient:digest(&public),
                revision:1,purpose:Purpose::TpmNvAuth};
            let envelope=crate::seal(&public,context,&[0xa5;32]).unwrap();
            let manifest=Manifest::for_envelope(context,
                extension.inventory.authority.definition.binding().unwrap(),&envelope)
                .unwrap().encode().unwrap();
            let signature=sign(&soso_firma::secret_manifest_message(&manifest).unwrap());
            let bundle=SignedEnvelope{manifest:&manifest,signature:&signature,envelope:&envelope,keys:&keys};
            let pin=extension.commitment(&media,&direct,base_pin,&keys,&bundle).unwrap();
            assert_ne!(extension.commitment(&media,&direct,[0xa6;32],&keys,&bundle).unwrap(),pin);
            assert!(extension.commitment(&media,&p,base_pin,&keys,&bundle).is_err());
            assert!(extension.commitment(&media,&direct,base_pin,&keys,&bundles[0]).is_err());
            let bad=SignedEnvelope{signature:&signature[..64],..bundle};
            assert!(extension.commitment(&media,&direct,base_pin,&keys,&bad).is_err());
            let mut changed=extension.clone();changed.custody.provider_slot=media.policy_slot;
            assert!(changed.commitment(&media,&direct,base_pin,&keys,&bundle).is_err());
            changed=extension.clone();changed.custody.seed_slot=changed.custody.provider_slot;
            assert!(changed.commitment(&media,&direct,base_pin,&keys,&bundle).is_err());
            changed=extension.clone();changed.custody.seed_slot=u64::MAX;
            assert!(changed.commitment(&media,&direct,base_pin,&keys,&bundle).is_err());
            changed=extension.clone();changed.custody.definition.index=media.selector.index;
            assert!(changed.commitment(&media,&direct,base_pin,&keys,&bundle).is_err());
            changed=extension.clone();changed.custody.definition.tpm_identity=[0xa7;32];
            assert!(changed.commitment(&media,&direct,base_pin,&keys,&bundle).is_err());
            changed=extension.clone();changed.custody.seed_slot=47;
            assert_ne!(changed.commitment(&media,&direct,base_pin,&keys,&bundle).unwrap(),pin);
            for (extra,approval,reuse) in [(&extension,[0;32],false),(&changed,pin,false),(&extension,pin,true)]{
                let baseline=core::array::from_fn(|i|BootstrapSecrets{
                    auth:Zeroizing::new([0x10+i as u8;32]),protector:Zeroizing::new([0x20+i as u8;32])});
                let recovery=Recovery{extension:extra,authorized:approval,bundle:&bundle,
                    secrets:BootstrapSecrets{auth:Zeroizing::new([if reuse{0x10}else{0xb1};32]),
                        protector:Zeroizing::new([0xb2;32])}};
                let mut disk=MemBlockDevice::new(media.blocks);disk.data_mut().fill(0xa5);
                let mut refused=Check{calls:0};
                assert!(with_ota_media(&media,&direct,&mut disk,media.device,base_pin,NoWire,baseline,
                    &keys,trusted,&bundles,&bootstrap,&direct_sig,recovery,&mut refused).is_err());
                assert_eq!(refused.calls,0);assert!(disk.data().iter().all(|&b|b==0xa5));
            }
            // The selector custodian is pinned on top of that exact
            // inventory extension, again without touching its pin.
            use super::media::ota::selector::{self as upper,with_selector_media};
            use super::super::ota::selector::Selector;
            let top=upper::Extension{selector:Selector{authority:AuthorityPlacement{
                definition:definition(19,Domain::OtaAuxiliary,request.device),
                slot_start:528,initial:[0xc1;32]}},custody:CustodyPlacement{
                definition:definition(20,Domain::Custody,request.device),
                provider_slot:47,seed_slot:49,initial:[0xc2;32],genesis_pin_digest:[0xc3;32]}};
            let seal=|binding:[u8;32]|{
                let envelope=crate::seal(&public,context,&[0xc5;32]).unwrap();
                let manifest=Manifest::for_envelope(context,binding,&envelope).unwrap().encode().unwrap();
                let signature=sign(&soso_firma::secret_manifest_message(&manifest).unwrap());
                (manifest,signature,envelope)
            };
            let sealed=seal(top.selector.authority.definition.binding().unwrap());
            let top_bundle=SignedEnvelope{manifest:&sealed.0,signature:&sealed.1,envelope:&sealed.2,keys:&keys};
            let commit=|e:&upper::Extension|e.commitment(&media,&direct,&extension,pin,&keys,&top_bundle);
            let top_pin=commit(&top).unwrap();
            assert_ne!(top.commitment(&media,&direct,&extension,[0xa6;32],&keys,&top_bundle).unwrap(),top_pin);
            assert!(top.commitment(&media,&direct,&extension,[0;32],&keys,&top_bundle).is_err());
            assert!(top.commitment(&media,&direct,&extension,pin,&keys,&bundle).is_err());
            assert_ne!(upper::genesis_commitment(pin).unwrap(),super::media::ota::genesis_commitment(pin).unwrap());
            // Slots of the base, of the inventory custodian, or outside.
            for slot in [media.policy_slot,42,43,45,46,48,50,63,u64::MAX]{
                let mut bad=top.clone();bad.custody.provider_slot=slot;
                assert!(commit(&bad).is_err(),"provider slot {slot}");
            }
            let mut bad=top.clone();bad.custody.definition=extension.custody.definition.clone();
            assert!(commit(&bad).is_err());
            bad=top.clone();bad.custody.definition.tpm_identity=[0xa7;32];
            assert!(commit(&bad).is_err());
            bad=top.clone();bad.custody.genesis_pin_digest=[0;32];
            assert!(commit(&bad).is_err());
            bad=top.clone();bad.selector.authority.slot_start=14;
            assert!(commit(&bad).is_err());
            let mut moved=top.clone();moved.custody.seed_slot=51;
            assert_ne!(commit(&moved).unwrap(),top_pin);
            for (extra,approval,auth) in [(&top,[0;32],0xd1),(&moved,top_pin,0xd1),
                (&top,top_pin,0x10),(&top,top_pin,0xb2)]{
                let baseline=core::array::from_fn(|i|BootstrapSecrets{
                    auth:Zeroizing::new([0x10+i as u8;32]),protector:Zeroizing::new([0x20+i as u8;32])});
                let lower=Recovery{extension:&extension,authorized:pin,bundle:&bundle,
                    secrets:BootstrapSecrets{auth:Zeroizing::new([0xb1;32]),protector:Zeroizing::new([0xb2;32])}};
                let recovery=upper::Recovery{extension:extra,authorized:approval,bundle:&top_bundle,
                    secrets:BootstrapSecrets{auth:Zeroizing::new([auth;32]),protector:Zeroizing::new([0xd2;32])}};
                let mut disk=MemBlockDevice::new(media.blocks);disk.data_mut().fill(0xa5);
                let mut refused=Check{calls:0};
                assert!(with_selector_media(&media,&direct,&mut disk,media.device,base_pin,NoWire,baseline,
                    &keys,trusted,&bundles,&bootstrap,&direct_sig,lower,recovery,&mut refused).is_err());
                assert_eq!(refused.calls,0);assert!(disk.data().iter().all(|&b|b==0xa5));
            }
        }

        // Valid public metadata but reused independent protector must
        // fail before TPM or disk IO (NoWire panics on any exchange).
        let mut media_disk=MemBlockDevice::new(media.blocks);
        media_disk.data_mut().fill(0xa5);
        let mut secrets=core::array::from_fn(|i|BootstrapSecrets{
            auth:Zeroizing::new([0x10+i as u8;32]),protector:Zeroizing::new([0x20+i as u8;32])});
        secrets[8].protector=Zeroizing::new([0x20;32]);
        let mut refused=Check{calls:0};
        assert!(with_media(&media,&p,&mut media_disk,media.device,media_pin,NoWire,secrets,
            &keys,trusted,&bundles,&bootstrap,&sig,&mut refused).is_err());
        assert_eq!(refused.calls,0);assert!(media_disk.data().iter().all(|&b|b==0xa5));

        let mut swapped=core::array::from_fn(|i|custody[i].clone());
        swapped[0]=swapped[1].clone();
        assert!(Policy::prepare(&p,&selector,&swapped,&keys,&bundles).is_err());
        let mut nv=Nv{binding:selector.binding().unwrap(),value:[0x60;32]};
        let mut disk=MemBlockDevice::new(2);let mut journal_slots=BlockSlots::new(&mut disk).unwrap();
        let binding=nv.binding;
        let mut journal=Journal::new(&mut nv,&mut journal_slots,Domain::PrimaryMountPolicy,binding).unwrap();
        assert!(policy.provision(&mut journal,[0x60;32],[0x61;32],&sig,&keys,trusted).is_err());
        journal.check_unused([0x60;32]).unwrap();
        policy.provision(&mut journal,[0x60;32],digest(&record),&sig,&keys,trusted).unwrap();
        let transport=TransportSet::new(NoWire,p.authorities.iter().map(|a|a.definition.clone()).collect()).unwrap();
        let mut consumer=Check{calls:0};
        {
            let mut managers:Vec<_>=providers.iter_mut().zip(slots.iter_mut()).enumerate().map(|(i,(provider,slot))|{
                let binding=if i<7{p.authorities[i].definition.binding().unwrap()}else{request.binding};
                Manager::new(provider,slot,request.device,binding).unwrap()
            }).collect();
            let managers:&mut [Manager<'_,Provider,SeedSlots>;8]=managers.as_mut_slice().try_into().unwrap();
            assert!(with_authorized(&p,&selector,&custody,&mut journal,&sig[..64],&keys,trusted,
                &bundles,managers,&transport,&mut consumer).is_err());
            assert!(with_authorized(&p,&selector,&custody,&mut journal,&sig,&keys,[8;32],
                &bundles,managers,&transport,&mut consumer).is_err());
            managers.swap(0,1);
            assert!(with_authorized(&p,&selector,&custody,&mut journal,&sig,&keys,trusted,
                &bundles,managers,&transport,&mut consumer).is_err());
            managers.swap(0,1);
            let mut bad=core::array::from_fn(|i|SignedEnvelope{manifest:&material[i].0,
                signature:&material[i].1,envelope:&material[i].2,keys:&keys});
            bad[7].signature=&material[7].1[..64];
            assert!(with_authorized(&p,&selector,&custody,&mut journal,&sig,&keys,trusted,
                &bad,managers,&transport,&mut consumer).is_err());
        }
        assert_eq!(consumer.calls,0);assert!(providers.iter().all(|p|p.calls==0));
        {
            let mut managers:Vec<_>=providers.iter_mut().zip(slots.iter_mut()).enumerate().map(|(i,(provider,slot))|{
                let binding=if i<7{p.authorities[i].definition.binding().unwrap()}else{request.binding};
                Manager::new(provider,slot,request.device,binding).unwrap()
            }).collect();
            let managers:&mut [Manager<'_,Provider,SeedSlots>;8]=managers.as_mut_slice().try_into().unwrap();
            with_authorized(&p,&selector,&custody,&mut journal,&sig,&keys,trusted,
                &bundles,managers,&transport,&mut consumer).unwrap();
        }
        assert_eq!(consumer.calls,1);assert!(providers.iter().all(|p|p.calls==1));
        assert_eq!(journal.current().unwrap(),policy.checkpoint().unwrap());
    }
}
