//! Authenticated secret authorization and explicit private-key custody.
//! Signatures authenticate a manifest; an independently trusted freshness
//! anchor selects the exact currently authorized manifest. Neither one
//! can be derived from an untrusted envelope or adjacent disk file.
extern crate alloc;
use alloc::vec::Vec;
use crate::{Context,Error,Purpose,SECRET_BYTES,SEED_BYTES,ENVELOPE_BYTES,digest};
use zeroize::Zeroizing;

pub const MANIFEST_BYTES:usize=soso_firma::SECRET_MANIFEST_BYTES;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Manifest {
    pub context:Context,
    /// SHA-256 of the specific trusted provisioning definition (for NV:
    /// the device identity, NV Name, attributes and authorization purpose).
    /// The caller must compute/pin this independently of disk contents.
    pub binding:[u8;32],
    pub envelope_digest:[u8;32],
}

impl Manifest {
    pub fn encode(self)->Result<[u8;MANIFEST_BYTES],Error>{
        if self.binding==[0;32] || self.envelope_digest==[0;32]{
            return Err(Error::InvalidContext);
        }
        let mut out=[0;MANIFEST_BYTES];
        out[..80].copy_from_slice(&self.context.header()?);
        out[..8].copy_from_slice(b"SOSOSM01");
        out[80..112].copy_from_slice(&self.binding);
        out[112..].copy_from_slice(&self.envelope_digest);
        Ok(out)
    }
    pub fn decode(bytes:&[u8])->Result<Self,Error>{
        if bytes.len()!=MANIFEST_BYTES{return Err(Error::InvalidEnvelope);}
        let purpose=match u32::from_le_bytes(bytes[72..76].try_into().unwrap()){
            1=>Purpose::TpmNvAuth,2=>Purpose::DataKey,_=>return Err(Error::InvalidContext),
        };
        let m=Self{context:Context{
            device:bytes[16..32].try_into().unwrap(),
            recipient:bytes[32..64].try_into().unwrap(),
            revision:u64::from_le_bytes(bytes[64..72].try_into().unwrap()),
            purpose,
        },binding:bytes[80..112].try_into().unwrap(),
            envelope_digest:bytes[112..144].try_into().unwrap()};
        // Re-encoding rejects all noncanonical magic, suite and reserved bytes.
        if m.encode()?.as_slice()!=bytes{return Err(Error::InvalidEnvelope);}
        Ok(m)
    }
    /// Prepare a detached record to sign, not an authorization to unlock.
    pub fn for_envelope(context:Context,binding:[u8;32],envelope:&[u8])->Result<Self,Error>{
        if envelope.len()!=ENVELOPE_BYTES || envelope[..80]!=context.header()?{
            return Err(Error::InvalidEnvelope);
        }
        let m=Self{context,binding,envelope_digest:digest(envelope)};
        m.encode()?;
        Ok(m)
    }
}

/// Independently authenticated, current selection. Never construct this
/// from the untrusted manifest itself. Its source must enforce freshness,
/// device identity and the precise digest, not only a revision counter.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CurrentSelection {
    pub context:Context,
    pub binding:[u8;32],
    pub manifest_digest:[u8;32],
}

/// A trusted custodian provides the private seed for a specific verified
/// recipient. Implementations must protect the seed separately from the
/// envelope, must not log it and must not silently fall back to a
/// classical-only wrapping mechanism. No production backend is implied.
/// The first profile allows one short-lived seed lease; a future HSM
/// implementation may instead perform decapsulation without exporting it.
pub trait SeedCustody {
    fn unlock_seed(&mut self,context:Context,binding:[u8;32])
        ->Result<Zeroizing<[u8;SEED_BYTES]>,Error>;
}

/// Verify current selection, canonical record, both signatures and the
/// exact envelope BEFORE asking the custodian for private material.
/// The caller supplies the dedicated provisioning keyring from trusted
/// configuration. Respect soso_firma::STACK (not a normal kernel stack).
pub fn open_authorized(selection:CurrentSelection,record:&[u8],signature:&[u8],
    envelope:&[u8],keys:&[Vec<u8>],custody:&mut impl SeedCustody)
    ->Result<Zeroizing<[u8;SECRET_BYTES]>,Error>{
    let m=Manifest::decode(record)?;
    if selection.manifest_digest==[0;32] || digest(record)!=selection.manifest_digest ||
        m.context!=selection.context || m.binding!=selection.binding ||
        !soso_firma::verify_secret_manifest(record,signature,keys) {
        return Err(Error::Authentication);
    }
    if envelope.len()!=ENVELOPE_BYTES || envelope[..80]!=m.context.header()? ||
        digest(envelope)!=m.envelope_digest{
        return Err(Error::Authentication);
    }
    let seed=custody.unlock_seed(m.context,m.binding)?;
    crate::open(&seed,m.context,m.envelope_digest,envelope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer as _;
    use ml_dsa::{Keypair,KeyExport,MlDsa65,Seed};
    fn sign(record:&[u8])->(Vec<u8>,Vec<u8>){
        let msg=soso_firma::secret_manifest_message(record).unwrap();
        let ed=ed25519_dalek::SigningKey::from_bytes(&[1;32]);
        let mut seed=Seed::default();
        seed.fill(2);
        let pq=ml_dsa::SigningKey::<MlDsa65>::from_seed(&seed);
        let sig:ml_dsa::Signature<MlDsa65>=signature::Signer::sign(&pq,&msg);
        let mut public=Vec::from(ed.verifying_key().to_bytes());
        public.extend_from_slice(pq.verifying_key().to_bytes().as_slice());
        let mut out=Vec::from(ed.sign(&msg).to_bytes());
        out.extend_from_slice(sig.encode().as_slice());
        (public,out)
    }
    struct Custodian{calls:usize,fail:bool}
    impl SeedCustody for Custodian{
        fn unlock_seed(&mut self,_:Context,_:[u8;32])->Result<Zeroizing<[u8;SEED_BYTES]>,Error>{
            self.calls+=1;
            if self.fail{return Err(Error::Authentication);}
            Ok(Zeroizing::new([7;SEED_BYTES]))
        }
    }
    #[test]
    fn encrypted_block_key_requires_hybrid_authorized_data_envelope() {
        use crate::block::{self,BlockContext,DataKey,Kind,PLAINTEXT_BYTES};
        use crate::custody::{Binding,OfflineCustody,Root,seal_seed};
        let seed=[7;SEED_BYTES];
        let public=crate::public_key(&seed).unwrap();
        let context=Context{device:[9;16],recipient:digest(&public),
            revision:1,purpose:Purpose::DataKey};
        let binding=Binding{context,provisioning:[4;32],root_epoch:1};
        let key=DataKey::generate(context.device,binding.provisioning,context.revision).unwrap();
        let block_context=BlockContext{device:context.device,key_epoch:context.revision,
            generation:1,physical:2,owner:9,logical:0,kind:Kind::Data};
        let bytes=block::seal_block(&key,block_context,&[42;PLAINTEXT_BYTES]).unwrap();
        let secret=key.into_secret();
        let envelope=crate::seal(&public,context,&secret).unwrap();
        let record=Manifest::for_envelope(context,binding.provisioning,&envelope)
            .unwrap().encode().unwrap();
        let (key,sig)=sign(&record);
        let keys=[key];
        let selection=CurrentSelection{context,binding:binding.provisioning,
            manifest_digest:digest(&record)};
        let root=Root::generate().unwrap();
        let wrapped=seal_seed(&root,binding,&seed).unwrap();
        let mut custody=OfflineCustody::new(root,binding,digest(&wrapped),&wrapped);
        let wrong=CurrentSelection{context:Context{purpose:Purpose::TpmNvAuth,..context},..selection};
        assert!(DataKey::from_authorized(wrong,&record,&sig,&envelope,&keys,&mut custody).is_err());
        assert!(DataKey::from_authorized(selection,&record,&sig[..64],&envelope,&keys,&mut custody).is_err());
        let recovered=DataKey::from_authorized(selection,&record,&sig,&envelope,&keys,&mut custody).unwrap();
        assert_eq!(&block::open_block(&recovered,block_context,digest(&bytes),&bytes).unwrap()[..],
            &[42;PLAINTEXT_BYTES]);
        assert!(DataKey::from_authorized(selection,&record,&sig,&envelope,&keys,&mut custody).is_err());
    }

    #[test]
    fn bootstrap_publication_recovers_only_external_current_pin_after_cuts() {
        use crate::custody::{self, Binding, BootstrapPin, Root, RECORD_BYTES,
            publication::{CustodySlots, Manager, RootProvider, SignedEnvelope}};
        struct Provider {
            current: Option<(Zeroizing<[u8;32]>,BootstrapPin)>,
            fail: u8,
            commits: usize,
        }
        impl RootProvider for Provider {
            fn current(&mut self)->Result<Option<(Root,BootstrapPin)>,Error> {
                self.current.as_ref().map(|(root,pin)| {
                    Ok((Root::import(Zeroizing::new(**root))?,*pin))
                }).transpose()
            }
            fn compare_exchange(&mut self,old:Option<BootstrapPin>,root:Root,next:BootstrapPin)
                ->Result<(),Error>
            {
                if self.current.as_ref().map(|(_,pin)|*pin)!=old || self.fail==1 {
                    return Err(Error::Authentication);
                }
                self.current=Some((root.into_secret(),next));
                self.commits+=1;
                if self.fail==2 {return Err(Error::Authentication);}
                Ok(())
            }
        }
        struct Slots { bytes:[[u8;RECORD_BYTES];2], fail:u8 }
        impl CustodySlots for Slots {
            fn read(&mut self,slot:u8)->Result<[u8;RECORD_BYTES],Error> {
                let mut bytes=*self.bytes.get(slot as usize).ok_or(Error::InvalidEnvelope)?;
                if self.fail==3 && slot==1 { bytes[0]^=1; }
                Ok(bytes)
            }
            fn write(&mut self,slot:u8,record:&[u8;RECORD_BYTES])->Result<(),Error> {
                let dst=self.bytes.get_mut(slot as usize).ok_or(Error::InvalidEnvelope)?;
                if self.fail==1 {
                    dst[..32].copy_from_slice(&record[..32]);
                    return Err(Error::Authentication);
                }
                *dst=*record;
                Ok(())
            }
            fn flush(&mut self)->Result<(),Error> {
                if self.fail==2 {return Err(Error::Authentication);}
                Ok(())
            }
        }
        let seed=[7;SEED_BYTES];
        let public=crate::public_key(&seed).unwrap();
        let context=Context{device:[9;16],recipient:digest(&public),
            revision:1,purpose:Purpose::TpmNvAuth};
        let binding=Binding{context,provisioning:[4;32],root_epoch:1};
        let envelope=crate::seal(&public,context,&[42;SECRET_BYTES]).unwrap();
        let manifest=Manifest::for_envelope(context,binding.provisioning,&envelope)
            .unwrap().encode().unwrap();
        let (key,sig)=sign(&manifest);
        let keys=[key];
        let bundle=SignedEnvelope{manifest:&manifest,signature:&sig,envelope:&envelope,keys:&keys};
        for (disk_fail,provider_fail) in [(0,0),(1,0),(2,0),(3,0),(0,1),(0,2)] {
            let root=Root::generate().unwrap();
            let record=custody::seal_seed(&root,binding,&seed).unwrap();
            let pin=BootstrapPin{binding,manifest_digest:digest(&manifest),custody_digest:digest(&record)};
            let mut provider=Provider{current:None,fail:0,commits:0};
            let mut slots=Slots{bytes:[[0;RECORD_BYTES];2],fail:0};
            {
                let mut manager=Manager::new(&mut provider,&mut slots,context.device,binding.provisioning).unwrap();
                assert!(manager.recover(&bundle).is_err());
                // Ordinary boot failure must not become implicit provisioning.
                assert!(manager.provision(root,pin,&record,&bundle).is_err());
            }
            let root=Root::generate().unwrap();
            let record=custody::seal_seed(&root,binding,&seed).unwrap();
            let pin=BootstrapPin{custody_digest:digest(&record),..pin};
            {
                let mut manager=Manager::new(&mut provider,&mut slots,context.device,binding.provisioning).unwrap();
                manager.provision(root,pin,&record,&bundle).unwrap();
                assert_eq!(&manager.recover(&bundle).unwrap().1[..],&[42;SECRET_BYTES]);
            }
            let old_slots=slots.bytes;
            provider.fail=provider_fail;
            slots.fail=disk_fail;
            {
                let mut manager=Manager::new(&mut provider,&mut slots,context.device,binding.provisioning).unwrap();
                let result=manager.rotate(pin,&bundle);
                if disk_fail==0 && provider_fail==0 {
                    assert_eq!(result.unwrap().binding.root_epoch,2);
                } else {
                    assert!(result.is_err());
                    assert!(manager.recover(&bundle).is_err());
                    assert!(manager.rotate(pin,&bundle).is_err());
                }
            }
            assert_eq!(slots.bytes[0],old_slots[0]);
            let committed=disk_fail==0 && provider_fail!=1;
            assert_eq!(provider.commits,if committed {2} else {1});
            provider.fail=0;
            slots.fail=0;
            let selected;
            {
                let mut manager=Manager::new(&mut provider,&mut slots,context.device,binding.provisioning).unwrap();
                let (actual,auth)=manager.recover(&bundle).unwrap();
                assert_eq!(&auth[..],&[42;SECRET_BYTES]);
                assert_eq!(actual.binding.root_epoch,if committed {2} else {1});
                selected=actual;
            }
            if committed {
                let current_slots=slots.bytes;
                slots.bytes=old_slots;
                {
                    let mut manager=Manager::new(&mut provider,&mut slots,context.device,binding.provisioning).unwrap();
                    assert!(manager.recover(&bundle).is_err());
                }
                slots.bytes=current_slots;
            }
            let mut manager=Manager::new(&mut provider,&mut slots,context.device,binding.provisioning).unwrap();
            assert_eq!(manager.rotate(selected,&bundle).unwrap().binding.root_epoch,
                selected.binding.root_epoch+1);
        }
    }

    #[test]
    fn nv_bootstrap_requires_exact_external_pin_and_both_signatures() {
        use crate::custody::{Binding, BootstrapPin, Root, recover_nv_auth, seal_seed};
        fn root() -> Root { Root::import(Zeroizing::new([12;32])).unwrap() }
        let seed=[7;SEED_BYTES];
        let public=crate::public_key(&seed).unwrap();
        let context=Context{device:[9;16],recipient:digest(&public),
            revision:1,purpose:Purpose::TpmNvAuth};
        let binding=Binding{context,provisioning:[4;32],root_epoch:1};
        let wrapped=seal_seed(&root(),binding,&seed).unwrap();
        let envelope=crate::seal(&public,context,&[42;SECRET_BYTES]).unwrap();
        let manifest=Manifest::for_envelope(context,binding.provisioning,&envelope)
            .unwrap().encode().unwrap();
        let (key,sig)=sign(&manifest);
        let keys=[key];
        let pin=BootstrapPin{binding,manifest_digest:digest(&manifest),custody_digest:digest(&wrapped)};
        let other=seal_seed(&root(),binding,&seed).unwrap();
        assert!(recover_nv_auth(root(),pin,&manifest,&sig,&envelope,&other,&keys).is_err());
        assert!(recover_nv_auth(root(),pin,&manifest,&sig[..64],&envelope,&wrapped,&keys).is_err());
        for bad in [
            BootstrapPin{manifest_digest:[1;32],..pin},
            BootstrapPin{custody_digest:[0;32],..pin},
            BootstrapPin{binding:Binding{root_epoch:2,..binding},..pin},
            BootstrapPin{binding:Binding{context:Context{purpose:Purpose::DataKey,..context},..binding},..pin},
        ] {
            assert!(recover_nv_auth(root(),bad,&manifest,&sig,&envelope,&wrapped,&keys).is_err());
        }
        let wrong=Root::import(Zeroizing::new([13;32])).unwrap();
        assert!(recover_nv_auth(wrong,pin,&manifest,&sig,&envelope,&wrapped,&keys).is_err());
        assert_eq!(&recover_nv_auth(root(),pin,&manifest,&sig,&envelope,&wrapped,&keys)
            .unwrap()[..],&[42;SECRET_BYTES]);
    }

    #[test]
    fn hybrid_manifest_opens_with_independent_root_custody() {
        use crate::custody::{Binding, Root, OfflineCustody, seal_seed};
        let seed = [7; SEED_BYTES];
        let public = crate::public_key(&seed).unwrap();
        let context = Context { device: [9;16], recipient: digest(&public),
            revision: 1, purpose: Purpose::TpmNvAuth };
        let binding = [4;32];
        let custody_binding = Binding { context, provisioning: binding, root_epoch: 1 };
        let root = Root::generate().unwrap();
        let wrapped = seal_seed(&root, custody_binding, &seed).unwrap();
        let envelope = crate::seal(&public, context, &[42;SECRET_BYTES]).unwrap();
        let record = Manifest::for_envelope(context, binding, &envelope).unwrap().encode().unwrap();
        let selection = CurrentSelection { context, binding, manifest_digest: digest(&record) };
        let (key, sig) = sign(&record);
        let keys = [key];
        let mut custody = OfflineCustody::new(root, custody_binding, digest(&wrapped), &wrapped);
        // Invalid signatures must not consume the one-use root.
        assert!(open_authorized(selection, &record, &sig[..64], &envelope, &keys, &mut custody).is_err());
        assert_eq!(&open_authorized(selection, &record, &sig, &envelope, &keys, &mut custody)
            .unwrap()[..], &[42;SECRET_BYTES]);
        assert!(open_authorized(selection, &record, &sig, &envelope, &keys, &mut custody).is_err());
    }

    #[test]
    fn verify_before_unlock_and_reject_historical_or_substituted_envelopes(){
        let public=crate::public_key(&[7;SEED_BYTES]).unwrap();
        let context=Context{device:[9;16],recipient:digest(&public),
            revision:1,purpose:Purpose::TpmNvAuth};
        let binding=[4;32];
        let envelope=crate::seal(&public,context,&[42;SECRET_BYTES]).unwrap();
        let m=Manifest::for_envelope(context,binding,&envelope).unwrap();
        let record=m.encode().unwrap();
        assert_eq!(Manifest::decode(&record).unwrap(),m);
        let selection=CurrentSelection{context,binding,manifest_digest:digest(&record)};
        let (key,sig)=sign(&record);
        let keys=[key];
        let mut custody=Custodian{calls:0,fail:false};
        // Every rejection below occurs before touching private material.
        let substitute=crate::seal(&public,context,&[3;SECRET_BYTES]).unwrap();
        assert!(open_authorized(selection,&record,&sig,&substitute,&keys,&mut custody).is_err());
        assert!(open_authorized(CurrentSelection{context:Context{revision:2,..context},..selection},
            &record,&sig,&envelope,&keys,&mut custody).is_err());
        assert!(open_authorized(CurrentSelection{binding:[5;32],..selection},
            &record,&sig,&envelope,&keys,&mut custody).is_err());
        assert!(open_authorized(CurrentSelection{manifest_digest:[8;32],..selection},
            &record,&sig,&envelope,&keys,&mut custody).is_err());
        assert!(open_authorized(selection,&record,&sig[..64],&envelope,&keys,&mut custody).is_err());
        assert!(open_authorized(selection,&record,&sig,&envelope,&[],&mut custody).is_err());
        let mut changed=sig.clone();
        changed[64]^=1;
        assert!(open_authorized(selection,&record,&changed,&envelope,&keys,&mut custody).is_err());
        assert_eq!(custody.calls,0);
        // A second fully valid signed record of the same revision cannot
        // replace the precise digest selected by the trusted authority.
        let replacement=Manifest::for_envelope(context,binding,&substitute).unwrap().encode().unwrap();
        let (key2,sig2)=sign(&replacement);
        assert!(open_authorized(selection,&replacement,&sig2,&substitute,&[key2],&mut custody).is_err());
        assert_eq!(custody.calls,0);
        assert_eq!(&open_authorized(selection,&record,&sig,&envelope,&keys,&mut custody).unwrap()[..],
            &[42;SECRET_BYTES]);
        assert_eq!(custody.calls,1);
        custody.fail=true;
        assert!(open_authorized(selection,&record,&sig,&envelope,&keys,&mut custody).is_err());
        assert_eq!(custody.calls,2);
    }
}
