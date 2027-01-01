//! Experimental offline secret wrapping: ML-KEM-1024 + HKDF-SHA256 +
//! AES-256-GCM. This is not a filesystem encryption format or a TPM
//! transport. Public-key encryption alone does not authenticate a sender.
//! The expected envelope digest and recipient binding MUST be obtained
//! from an independent authenticated, freshness-protected authority.
#![no_std]
#![forbid(unsafe_code)]

pub mod authority;
pub mod encrypted_storage;
pub mod encrypted_graph;
pub mod nv_checkpoint;
pub mod nv_pool;
pub mod nv_log;
pub mod nv_dynamic;
pub mod nv_extent_index;
mod pool_records;
pub mod capacity;
pub mod quota_registry;
pub mod nv_root;
pub mod independent_custody;
pub mod tpm_authority;
pub mod boot_keyring;
pub mod boot_root;

use aes_gcm::{Aes256Gcm,Nonce,Tag,aead::{AeadInPlace,KeyInit}};
use hkdf::Hkdf;
use ml_kem::{B32,Ciphertext,DecapsulationKey,KeyExport,MlKem1024,Seed,
    kem::{Decapsulate,EncapsulationKey}};
use sha2::{Digest,Sha256};
use zeroize::{Zeroize,Zeroizing};

const MAGIC:&[u8;8]=b"SOSOPQ01";
const SUITE:u16=1;
const DOMAIN:&[u8]=b"soso: secret envelope v1 ml-kem-1024 hkdf-sha256 aes-256-gcm";
pub const PUBLIC_KEY_BYTES:usize=1568;
pub const KEM_BYTES:usize=1568;
pub const SEED_BYTES:usize=64;
pub const SECRET_BYTES:usize=32;
const HEADER:usize=80;
const NONCE_END:usize=HEADER+12;
const AAD_END:usize=NONCE_END+KEM_BYTES;
const TAG_START:usize=AAD_END+SECRET_BYTES;
pub const ENVELOPE_BYTES:usize=TAG_START+16;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Error { Entropy, InvalidContext, InvalidKey, InvalidEnvelope, Authentication }

/// Separate purposes even when a device and recipient are the same.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u32)]
pub enum Purpose { TpmNvAuth=1, DataKey=2 }

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Context {
    pub device:[u8;16],
    pub recipient:[u8;32],
    pub revision:u64,
    pub purpose:Purpose,
}
impl Context {
    fn header(self)->Result<[u8;HEADER],Error>{
        if self.device==[0;16] || self.recipient==[0;32] || self.revision==0 {
            return Err(Error::InvalidContext);
        }
        let mut out=[0;HEADER];
        out[..8].copy_from_slice(MAGIC);
        out[8..10].copy_from_slice(&SUITE.to_le_bytes());
        out[16..32].copy_from_slice(&self.device);
        out[32..64].copy_from_slice(&self.recipient);
        out[64..72].copy_from_slice(&self.revision.to_le_bytes());
        out[72..76].copy_from_slice(&(self.purpose as u32).to_le_bytes());
        Ok(out)
    }
}

pub fn digest(bytes:&[u8])->[u8;32]{Sha256::digest(bytes).into()}

fn random(out:&mut [u8])->Result<(),Error>{
    getrandom::getrandom(out).map_err(|_|Error::Entropy)?;
    if out.iter().all(|&b|b==0){return Err(Error::Entropy);}
    Ok(())
}

/// Generate offline using the host OS CSPRNG. The 64-byte private seed
/// must itself be independently protected; never save it beside the envelope.
pub fn generate_seed()->Result<Zeroizing<[u8;SEED_BYTES]>,Error>{
    let mut seed=Zeroizing::new([0;SEED_BYTES]);
    random(&mut seed[..])?;
    Ok(seed)
}
fn decapsulation(seed:&[u8;SEED_BYTES])->Result<DecapsulationKey<MlKem1024>,Error>{
    if seed==&[0;SEED_BYTES]{return Err(Error::InvalidKey);}
    Ok(DecapsulationKey::from_seed(Seed::from(*seed)))
}
pub fn public_key(seed:&[u8;SEED_BYTES])->Result<[u8;PUBLIC_KEY_BYTES],Error>{
    Ok(decapsulation(seed)?.encapsulation_key().to_bytes().into())
}

fn key(shared:&[u8],aad:&[u8])->Result<Zeroizing<[u8;32]>,Error>{
    let salt=digest(aad);
    let mut key=Zeroizing::new([0;32]);
    Hkdf::<Sha256>::new(Some(&salt),shared)
        .expand(DOMAIN,&mut key[..]).map_err(|_|Error::Authentication)?;
    Ok(key)
}

/// Wrap one 256-bit secret with fresh KEM randomness and a fresh GCM nonce.
/// Do not interpret the resulting digest as an authorization by itself.
pub fn seal(public:&[u8;PUBLIC_KEY_BYTES],ctx:Context,secret:&[u8;SECRET_BYTES])
    ->Result<[u8;ENVELOPE_BYTES],Error>{
    let header=ctx.header()?;
    if digest(public)!=ctx.recipient || secret==&[0;SECRET_BYTES]{
        return Err(Error::InvalidKey);
    }
    let encoded=public.as_slice().try_into().map_err(|_|Error::InvalidKey)?;
    let ek=EncapsulationKey::<MlKem1024>::new(encoded).map_err(|_|Error::InvalidKey)?;
    let mut m=B32::default();
    let result=random(m.as_mut_slice());
    if let Err(e)=result {m.as_mut_slice().zeroize();return Err(e);}
    let (ciphertext,mut shared)=ek.encapsulate_deterministic(&m);
    m.as_mut_slice().zeroize();
    let mut out=[0;ENVELOPE_BYTES];
    out[..HEADER].copy_from_slice(&header);
    let nonce_result=random(&mut out[HEADER..NONCE_END]);
    if let Err(e)=nonce_result {shared.as_mut_slice().zeroize();return Err(e);}
    out[NONCE_END..AAD_END].copy_from_slice(ciphertext.as_slice());
    let derived=key(shared.as_slice(),&out[..AAD_END]);
    shared.as_mut_slice().zeroize();
    let derived=derived?;
    let cipher=Aes256Gcm::new_from_slice(&derived[..]).map_err(|_|Error::Authentication)?;
    let mut payload=Zeroizing::new(*secret);
    let tag=cipher.encrypt_in_place_detached(Nonce::from_slice(&out[HEADER..NONCE_END]),
        &out[..AAD_END],&mut payload[..]).map_err(|_|Error::Authentication)?;
    out[AAD_END..TAG_START].copy_from_slice(&payload[..]);
    out[TAG_START..].copy_from_slice(&tag);
    Ok(out)
}

/// Unwrap only the exact independently authorized envelope and context.
/// The authority must ensure freshness: an old correctly encrypted
/// envelope is not necessarily the currently permitted one.
pub fn open(seed:&[u8;SEED_BYTES],ctx:Context,expected_digest:[u8;32],bytes:&[u8])
    ->Result<Zeroizing<[u8;SECRET_BYTES]>,Error>{
    let header=ctx.header()?;
    if bytes.len()!=ENVELOPE_BYTES || bytes[..HEADER]!=header{
        return Err(Error::InvalidEnvelope);
    }
    if digest(bytes)!=expected_digest{return Err(Error::Authentication);}
    let dk=decapsulation(seed)?;
    if digest(dk.encapsulation_key().to_bytes().as_slice())!=ctx.recipient {
        return Err(Error::InvalidKey);
    }
    let ct:&Ciphertext<MlKem1024>=bytes[NONCE_END..AAD_END].try_into()
        .map_err(|_|Error::InvalidEnvelope)?;
    let mut shared=dk.decapsulate(ct);
    let derived=key(shared.as_slice(),&bytes[..AAD_END]);
    shared.as_mut_slice().zeroize();
    let derived=derived?;
    let cipher=Aes256Gcm::new_from_slice(&derived[..]).map_err(|_|Error::Authentication)?;
    let mut plain=Zeroizing::new([0;SECRET_BYTES]);
    plain.copy_from_slice(&bytes[AAD_END..TAG_START]);
    cipher.decrypt_in_place_detached(Nonce::from_slice(&bytes[HEADER..NONCE_END]),
        &bytes[..AAD_END],&mut plain[..],Tag::from_slice(&bytes[TAG_START..]))
        .map_err(|_|Error::Authentication)?;
    if plain[..]==[0;SECRET_BYTES]{return Err(Error::InvalidKey);}
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture()->([u8;64],[u8;1568],Context){
        let seed=[7;64];
        let public=public_key(&seed).unwrap();
        let ctx=Context{device:[9;16],recipient:digest(&public),
            revision:1,purpose:Purpose::TpmNvAuth};
        (seed,public,ctx)
    }
    #[test]
    fn envelope_roundtrip_uses_fresh_randomness(){
        let (seed,public,ctx)=fixture();
        let a=seal(&public,ctx,&[42;32]).unwrap();
        let b=seal(&public,ctx,&[42;32]).unwrap();
        assert_ne!(a,b);
        assert_ne!(&a[NONCE_END..AAD_END],&b[NONCE_END..AAD_END]);
        assert_eq!(&open(&seed,ctx,digest(&a),&a).unwrap()[..],&[42;32]);
        assert_eq!(&open(&seed,ctx,digest(&b),&b).unwrap()[..],&[42;32]);
        assert_ne!(&a[AAD_END..TAG_START],&[42;32]);
    }
    #[test]
    fn refuses_wrong_recipient_context_revision_and_downgrade(){
        let (seed,public,ctx)=fixture();
        let a=seal(&public,ctx,&[42;32]).unwrap();
        let authorized=digest(&a);
        for changed in [Context{device:[8;16],..ctx},
            Context{revision:2,..ctx},Context{purpose:Purpose::DataKey,..ctx},
            Context{recipient:[3;32],..ctx}]{
            assert!(open(&seed,changed,authorized,&a).is_err());
        }
        assert!(open(&[8;64],ctx,authorized,&a).is_err());
        assert!(seal(&public,Context{revision:0,..ctx},&[42;32]).is_err());
        assert!(seal(&public,Context{recipient:[3;32],..ctx},&[42;32]).is_err());
        assert!(seal(&public,ctx,&[0;32]).is_err());
        assert!(public_key(&[0;64]).is_err());
        for i in [0,8,10,76]{
            let mut changed=a;
            changed[i]^=1;
            assert!(open(&seed,ctx,digest(&changed),&changed).is_err());
        }
        for n in 0..a.len(){assert!(open(&seed,ctx,authorized,&a[..n]).is_err());}
    }
    #[test]
    fn authenticated_digest_rejects_replacement_even_by_public_key_holder(){
        let (seed,public,ctx)=fixture();
        let a=seal(&public,ctx,&[42;32]).unwrap();
        let substitute=seal(&public,ctx,&[3;32]).unwrap();
        assert!(open(&seed,ctx,digest(&a),&substitute).is_err());
        // Valid KEM/AEAD is not sender authorization. Only an independently
        // trusted digest can authorize the substitute.
        assert_eq!(&open(&seed,ctx,digest(&substitute),&substitute).unwrap()[..],&[3;32]);
        // Even when the outer digest is recomputed, an altered nonce,
        // KEM ciphertext, encrypted secret or GCM tag must not decrypt.
        for i in [HEADER,NONCE_END,AAD_END,TAG_START,ENVELOPE_BYTES-1]{
            let mut changed=a;
            changed[i]^=1;
            assert!(open(&seed,ctx,digest(&changed),&changed).is_err());
        }
    }
}


/// Experimental offline custody. The independent random root must be
/// obtained through a trusted channel, never from the filesystem holding
/// these records or from the TPM authValue being recovered. This module
/// performs no I/O and provides no durable or monotonic storage.
pub mod custody {
    extern crate alloc;
    use super::*;
    use crate::authority::SeedCustody;

    const MAGIC: &[u8; 8] = b"SOSOSC01";
    const DOMAIN: &[u8] = b"soso: seed custody v1 hkdf-sha256 aes-256-gcm";
    const BINDING_END: usize = HEADER + 32;
    const EPOCH_END: usize = BINDING_END + 8;
    const SALT_END: usize = EPOCH_END + 32;
    const NONCE_END: usize = SALT_END + 12;
    const PAYLOAD_END: usize = NONCE_END + SEED_BYTES;
    pub const RECORD_BYTES: usize = PAYLOAD_END + 16;

    /// A 256-bit high-entropy secret, not a password. No Debug or Clone.
    /// The caller is responsible for independently protecting its backup.
    pub struct Root(Zeroizing<[u8; 32]>);

    impl Root {
        pub fn generate() -> Result<Self, Error> {
            let mut secret = Zeroizing::new([0; 32]);
            random(&mut secret[..])?;
            Self::import(secret)
        }

        /// Explicitly transfer ownership to an independent provisioning or
        /// backup provider. Never write these bytes beside a custody record.
        pub fn into_secret(self) -> Zeroizing<[u8; 32]> { self.0 }

        /// Import only a uniformly random root from trusted provisioning.
        pub fn import(secret: Zeroizing<[u8; 32]>) -> Result<Self, Error> {
            if secret[..] == [0; 32] { return Err(Error::InvalidKey); }
            Ok(Self(secret))
        }
    }

    /// The epoch must be pinned independently, not inferred from a record.
    /// Revision, recipient, purpose and device are bound through Context.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Binding {
        pub context: Context,
        pub provisioning: [u8; 32],
        pub root_epoch: u64,
    }

    impl Binding {
        fn prefix(self) -> Result<[u8; EPOCH_END], Error> {
            if self.provisioning == [0; 32] || self.root_epoch == 0 {
                return Err(Error::InvalidContext);
            }
            let mut out = [0; EPOCH_END];
            out[..HEADER].copy_from_slice(&self.context.header()?);
            out[..8].copy_from_slice(MAGIC);
            out[HEADER..BINDING_END].copy_from_slice(&self.provisioning);
            out[BINDING_END..EPOCH_END].copy_from_slice(&self.root_epoch.to_le_bytes());
            Ok(out)
        }
    }

    fn derive(root: &Root, aad: &[u8]) -> Result<Zeroizing<[u8; 32]>, Error> {
        let mut derived = Zeroizing::new([0; 32]);
        let context_hash = digest(aad);
        Hkdf::<Sha256>::new(Some(&aad[EPOCH_END..SALT_END]), &root.0[..])
            .expand_multi_info(&[DOMAIN, &context_hash], &mut derived[..])
            .map_err(|_| Error::Authentication)?;
        Ok(derived)
    }

    /// New per-record 256-bit salt and 96-bit nonce from the OS CSPRNG.
    /// The complete header, provisioning binding, epoch, salt and nonce
    /// are authenticated. Never persist the input seed in plaintext.
    pub fn seal_seed(root: &Root, binding: Binding, seed: &[u8; SEED_BYTES])
        -> Result<[u8; RECORD_BYTES], Error>
    {
        let prefix = binding.prefix()?;
        if digest(&public_key(seed)?) != binding.context.recipient {
            return Err(Error::InvalidKey);
        }
        let mut out = [0; RECORD_BYTES];
        out[..EPOCH_END].copy_from_slice(&prefix);
        random(&mut out[EPOCH_END..SALT_END])?;
        random(&mut out[SALT_END..NONCE_END])?;
        let derived = derive(root, &out[..NONCE_END])?;
        let cipher = Aes256Gcm::new_from_slice(&derived[..])
            .map_err(|_| Error::Authentication)?;
        let mut payload = Zeroizing::new(*seed);
        let tag = cipher.encrypt_in_place_detached(
            Nonce::from_slice(&out[SALT_END..NONCE_END]),
            &out[..NONCE_END], &mut payload[..],
        ).map_err(|_| Error::Authentication)?;
        out[NONCE_END..PAYLOAD_END].copy_from_slice(&payload[..]);
        out[PAYLOAD_END..].copy_from_slice(&tag);
        Ok(out)
    }

    /// Require the exact record digest from independently authenticated
    /// provisioning. Do not select an old record or epoch from disk.
    pub fn open_seed(root: &Root, binding: Binding, expected_digest: [u8; 32],
        bytes: &[u8]) -> Result<Zeroizing<[u8; SEED_BYTES]>, Error>
    {
        let prefix = binding.prefix()?;
        if bytes.len() != RECORD_BYTES || bytes[..EPOCH_END] != prefix {
            return Err(Error::InvalidEnvelope);
        }
        if expected_digest == [0; 32] || digest(bytes) != expected_digest {
            return Err(Error::Authentication);
        }
        let derived = derive(root, &bytes[..NONCE_END])?;
        let cipher = Aes256Gcm::new_from_slice(&derived[..])
            .map_err(|_| Error::Authentication)?;
        let mut seed = Zeroizing::new([0; SEED_BYTES]);
        seed.copy_from_slice(&bytes[NONCE_END..PAYLOAD_END]);
        cipher.decrypt_in_place_detached(
            Nonce::from_slice(&bytes[SALT_END..NONCE_END]),
            &bytes[..NONCE_END], &mut seed[..],
            Tag::from_slice(&bytes[PAYLOAD_END..]),
        ).map_err(|_| Error::Authentication)?;
        if digest(&public_key(&seed)?) != binding.context.recipient {
            return Err(Error::InvalidKey);
        }
        Ok(seed)
    }

    /// One-use adapter for open_authorized. The digest and binding must
    /// originate from trusted provisioning, independent of the disk.
    /// Consumes the root even when the unlock fails; no automatic retry.
    pub struct OfflineCustody<'a> {
        root: Option<Root>,
        binding: Binding,
        expected_digest: [u8; 32],
        record: &'a [u8],
    }

    impl<'a> OfflineCustody<'a> {
        pub fn new(root: Root, binding: Binding, expected_digest: [u8; 32],
            record: &'a [u8]) -> Self
        {
            Self { root: Some(root), binding, expected_digest, record }
        }
    }

    impl SeedCustody for OfflineCustody<'_> {
        fn unlock_seed(&mut self, context: Context, binding: [u8; 32])
            -> Result<Zeroizing<[u8; SEED_BYTES]>, Error>
        {
            let root = self.root.take().ok_or(Error::Authentication)?;
            if self.binding.context != context || self.binding.provisioning != binding {
                return Err(Error::Authentication);
            }
            open_seed(&root, self.binding, self.expected_digest, self.record)
        }
    }

    /// One independently authenticated and freshness-protected bootstrap
    /// selection, obtained *before* attempting TPM NV authentication.
    /// The external provider pins these fields together with the root.
    /// Never reconstruct this pin from the disk records or read it from
    /// the NV index whose authValue it is required to recover.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct BootstrapPin {
        pub binding: Binding,
        pub manifest_digest: [u8;32],
        pub custody_digest: [u8;32],
    }

    /// Canonical public selection metadata for an independent provider.
    /// This encoding is not authentication or freshness by itself.
    pub const BOOTSTRAP_PIN_BYTES: usize = EPOCH_END + 64;

    impl BootstrapPin {
        pub fn encode(self) -> Result<[u8;BOOTSTRAP_PIN_BYTES], Error> {
            if self.manifest_digest == [0;32] || self.custody_digest == [0;32]
            {
                return Err(Error::InvalidContext);
            }
            let mut out = [0;BOOTSTRAP_PIN_BYTES];
            out[..EPOCH_END].copy_from_slice(&self.binding.prefix()?);
            out[..8].copy_from_slice(match self.binding.context.purpose{
                Purpose::TpmNvAuth=>b"SOSOBP01",Purpose::DataKey=>b"SOSOBP02",
            });
            out[EPOCH_END..EPOCH_END+32].copy_from_slice(&self.manifest_digest);
            out[EPOCH_END+32..].copy_from_slice(&self.custody_digest);
            Ok(out)
        }

        pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
            if bytes.len() != BOOTSTRAP_PIN_BYTES { return Err(Error::InvalidEnvelope); }
            let pin = Self {
                binding: Binding {
                    context: Context {
                        device: bytes[16..32].try_into().unwrap(),
                        recipient: bytes[32..64].try_into().unwrap(),
                        revision: u64::from_le_bytes(bytes[64..72].try_into().unwrap()),
                        purpose: match u32::from_le_bytes(bytes[72..76].try_into().unwrap()){
                            1=>Purpose::TpmNvAuth,2=>Purpose::DataKey,_=>return Err(Error::InvalidContext),
                        },
                    },
                    provisioning: bytes[HEADER..BINDING_END].try_into().unwrap(),
                    root_epoch: u64::from_le_bytes(bytes[BINDING_END..EPOCH_END].try_into().unwrap()),
                },
                manifest_digest: bytes[EPOCH_END..EPOCH_END+32].try_into().unwrap(),
                custody_digest: bytes[EPOCH_END+32..].try_into().unwrap(),
            };
            // Re-encoding checks version, suite, purpose, reserved bytes,
            // length, and every canonical binding field.
            if pin.encode()?.as_slice() != bytes { return Err(Error::InvalidEnvelope); }
            Ok(pin)
        }

        pub fn slot(self) -> Result<u8,Error> {
            self.encode()?;
            Ok(((self.binding.root_epoch - 1) & 1) as u8)
        }
    }

    /// Recover only the NV authValue selected by the independent bootstrap
    /// provider, with both signatures mandatory and no fallback. The root
    /// is moved into this function and dropped on every return path.
    /// A valid historic pin is not evidence that the external provider has
    /// supplied the current selection.
    pub fn recover_nv_auth(root: Root, pin: BootstrapPin, manifest: &[u8],
        signature: &[u8], envelope: &[u8], custody_record: &[u8],
        keys: &[alloc::vec::Vec<u8>])
        -> Result<Zeroizing<[u8;SECRET_BYTES]>, Error>
    {
        if pin.binding.context.purpose != Purpose::TpmNvAuth
            || pin.manifest_digest == [0;32] || pin.custody_digest == [0;32]
        {
            return Err(Error::InvalidContext);
        }
        pin.binding.prefix()?;
        let selection = crate::authority::CurrentSelection {
            context: pin.binding.context,
            binding: pin.binding.provisioning,
            manifest_digest: pin.manifest_digest,
        };
        let mut custody = OfflineCustody::new(root, pin.binding, pin.custody_digest, custody_record);
        crate::authority::open_authorized(selection, manifest, signature, envelope, keys, &mut custody)
    }

    /// Prepare a root rotation offline. The caller must supply a freshly
    /// generated independent new root and commit its epoch and record
    /// digest via an external crash-safe authority before retiring the old
    /// root. This function does not publish or revoke anything.
    pub fn prepare_rotation(old: &Root, new: &Root, binding: Binding,
        expected_digest: [u8; 32], record: &[u8], next_epoch: u64)
        -> Result<[u8; RECORD_BYTES], Error>
    {
        if binding.root_epoch.checked_add(1) != Some(next_epoch) {
            return Err(Error::InvalidContext);
        }
        // A new epoch is not a rotation if the same root is supplied.
        if old.0[..] == new.0[..] { return Err(Error::InvalidKey); }
        let seed = open_seed(old, binding, expected_digest, record)?;
        seal_seed(new, Binding { root_epoch: next_epoch, ..binding }, &seed)
    }

    /// Crash-safe publication over an *external* trusted root provider.
    /// No filesystem-backed provider is implied by these traits.
    pub mod publication {
        use super::*;

        /// Secret root and selected pin must be read/committed as a single
        /// authenticated, rollback-resistant unit. The provider must
        /// enforce device identity and freshness and hold an exclusive
        /// maintenance lease until the transaction ends. Ordinary files
        /// on the target disk cannot implement this contract.
        pub trait RootProvider {
            /// Optional independently provisioned selector identity.
            /// Generic offline providers without this evidence cannot
            /// participate in the installed Primary provisioner.
            fn checkpoint_binding(&self)->Option<[u8;32]>{None}
            fn current(&mut self) -> Result<Option<(Root, BootstrapPin)>, Error>;
            /// Commit atomically and durably. On error the result may be
            /// ambiguous; the next operation must recover, not retry.
            fn compare_exchange(&mut self, old: Option<BootstrapPin>,
                root: Root, next: BootstrapPin) -> Result<(), Error>;
        }

        /// Two separately provisioned untrusted storage slots. The active
        /// slot is never overwritten. Flush/readback must be durable and
        /// bypass stale caches; actual I/O failures must be errors.
        pub trait CustodySlots {
            fn read(&mut self, slot: u8) -> Result<[u8;RECORD_BYTES], Error>;
            fn write(&mut self, slot: u8, record: &[u8;RECORD_BYTES]) -> Result<(), Error>;
            fn flush(&mut self) -> Result<(), Error>;
        }

        pub struct SignedEnvelope<'a> {
            pub manifest: &'a [u8],
            pub signature: &'a [u8],
            pub envelope: &'a [u8],
            /// Dedicated provisioning keyring from independent trusted
            /// configuration, not from either disk slot.
            pub keys: &'a [alloc::vec::Vec<u8>],
        }

        struct BorrowedCustody<'a> {
            root: &'a Root,
            pin: BootstrapPin,
            record: &'a [u8;RECORD_BYTES],
        }

        impl SeedCustody for BorrowedCustody<'_> {
            fn unlock_seed(&mut self, context: Context, binding: [u8;32])
                -> Result<Zeroizing<[u8;SEED_BYTES]>, Error>
            {
                if context != self.pin.binding.context || binding != self.pin.binding.provisioning {
                    return Err(Error::Authentication);
                }
                open_seed(self.root, self.pin.binding, self.pin.custody_digest, self.record)
            }
        }

        fn verify(root: &Root, pin: BootstrapPin, record: &[u8;RECORD_BYTES],
            bundle: &SignedEnvelope<'_>) -> Result<Zeroizing<[u8;SECRET_BYTES]>, Error>
        {
            pin.encode()?;
            let selection = crate::authority::CurrentSelection {
                context: pin.binding.context,
                binding: pin.binding.provisioning,
                manifest_digest: pin.manifest_digest,
            };
            let mut custody = BorrowedCustody { root, pin, record };
            crate::authority::open_authorized(selection, bundle.manifest, bundle.signature,
                bundle.envelope, bundle.keys, &mut custody)
        }

        /// Independently authorized genesis material, retained outside
        /// the target medium until all selectors are confirmed. The root
        /// is zeroized when this object is dropped. Not a recovery fallback.
        pub struct Genesis{
            pub root:Root,
            pub pin:BootstrapPin,
            pub record:[u8;RECORD_BYTES],
        }
        impl Genesis{
            pub(crate) fn verify(&self,bundle:&SignedEnvelope<'_>)
                ->Result<Zeroizing<[u8;SECRET_BYTES]>,Error>{
                if self.pin.binding.root_epoch!=1 || digest(&self.record)!=self.pin.custody_digest{
                    return Err(Error::Authentication);
                }
                verify(&self.root,self.pin,&self.record,bundle)
            }
            pub(crate) fn root_matches(&self,secret:&[u8;32])->bool{
                &*self.root.0==secret
            }
            pub(crate) fn same_root(&self,other:&Self)->bool{
                self.root_matches(&other.root.0)
            }
        }

        /// All callers must exclusively own the provider and both slots.
        /// Recovery never learns the expected device/binding from disk.
        pub struct Manager<'a, P, S> {
            provider: &'a mut P,
            slots: &'a mut S,
            device: [u8;16],
            provisioning: [u8;32],
            fenced: bool,
        }

        impl<'a, P: RootProvider, S: CustodySlots> Manager<'a,P,S> {
            pub fn new(provider: &'a mut P, slots: &'a mut S,
                device: [u8;16], provisioning: [u8;32]) -> Result<Self,Error>
            {
                if device == [0;16] || provisioning == [0;32] {
                    return Err(Error::InvalidContext);
                }
                Ok(Self { provider, slots, device, provisioning, fenced: false })
            }

            pub fn checkpoint_binding(&self)->Option<[u8;32]>{
                self.provider.checkpoint_binding()
            }

            fn check(&self, pin: BootstrapPin) -> Result<(),Error> {
                if self.fenced || pin.binding.context.device != self.device
                    || pin.binding.provisioning != self.provisioning
                {
                    return Err(Error::Authentication);
                }
                pin.encode()?;
                Ok(())
            }

            fn current(&mut self) -> Result<(Root,BootstrapPin),Error> {
                let (root,pin) = self.provider.current()?.ok_or(Error::Authentication)?;
                self.check(pin)?;
                Ok((root,pin))
            }

            fn selected(&mut self, pin: BootstrapPin) -> Result<[u8;RECORD_BYTES],Error> {
                self.check(pin)?;
                let record = self.slots.read(pin.slot()?)?;
                if digest(&record) != pin.custody_digest { return Err(Error::Authentication); }
                Ok(record)
            }

            fn stage(&mut self, pin: BootstrapPin, record: &[u8;RECORD_BYTES])
                -> Result<(),Error>
            {
                self.check(pin)?;
                if digest(record) != pin.custody_digest { return Err(Error::Authentication); }
                self.slots.write(pin.slot()?,record)?;
                self.slots.flush()?;
                if self.selected(pin)? != *record { return Err(Error::Authentication); }
                Ok(())
            }

            fn recover_inner(&mut self, bundle: &SignedEnvelope<'_>)
                -> Result<(BootstrapPin,Zeroizing<[u8;SECRET_BYTES]>),Error>
            {
                if self.fenced { return Err(Error::Authentication); }
                let (root,pin) = self.current()?;
                let record = self.selected(pin)?;
                let auth = verify(&root,pin,&record,bundle)?;
                Ok((pin,auth))
            }

            /// Boot/recovery never initializes a missing provider or
            /// falls back to another slot or a historical root.
            pub fn recover(&mut self, bundle: &SignedEnvelope<'_>)
                -> Result<(BootstrapPin,Zeroizing<[u8;SECRET_BYTES]>),Error>
            {
                let result = self.recover_inner(bundle);
                if result.is_err() { self.fenced = true; }
                result
            }

            /// Compare a new independent custodian with this selected
            /// custodian without exporting either root or credential.
            /// Used only during extension provisioning preflight.
            pub(crate) fn check_disjoint_genesis(&mut self,bundle:&SignedEnvelope<'_>,
                candidate:&Genesis,secret:&[u8;32],bootstrap:&[[u8;32];2])->Result<(),Error>{
                let result=(||{
                    let (root,pin)=self.current()?;
                    let record=self.selected(pin)?;
                    let existing=verify(&root,pin,&record,bundle)?;
                    if candidate.root_matches(&root.0) || candidate.root_matches(&existing) ||
                        &*root.0==secret || &*existing==secret ||
                        bootstrap.iter().any(|b|b==&*root.0 || b==&*existing){
                        return Err(Error::Authentication);
                    }
                    Ok(())
                })();
                if result.is_err(){self.fenced=true;}
                result
            }

            /// Explicit genesis, using root and pin already authorized by
            /// independent provisioning. Never called by normal recovery.
            pub fn provision(&mut self, root: Root, pin: BootstrapPin,
                record: &[u8;RECORD_BYTES], bundle: &SignedEnvelope<'_>)
                -> Result<(),Error>
            {
                let result = (|| {
                    self.check(pin)?;
                    if pin.binding.root_epoch != 1 || self.provider.current()?.is_some() {
                        return Err(Error::Authentication);
                    }
                    drop(verify(&root,pin,record,bundle)?);
                    self.stage(pin,record)?;
                    self.provider.compare_exchange(None,root,pin)?;
                    let (confirmed,auth) = self.recover_inner(bundle)?;
                    drop(auth);
                    if confirmed != pin { return Err(Error::Authentication); }
                    Ok(())
                })();
                if result.is_err() { self.fenced = true; }
                result
            }

            /// Read-only preflight for explicit genesis/resume. A selected
            /// provider must be the exact original pin and root, with the
            /// selected seed record authenticated. A rotated or corrupt
            /// provider is never treated as unused.
            pub fn genesis_selected(&mut self,genesis:&Genesis,bundle:&SignedEnvelope<'_>)
                ->Result<bool,Error>{
                let result=(||{
                    self.check(genesis.pin)?;
                    if genesis.pin.binding.root_epoch!=1{return Err(Error::Authentication);}
                    let Some((root,pin))=self.provider.current()? else{return Ok(false);};
                    if pin!=genesis.pin || !genesis.root_matches(&root.0) ||
                        self.selected(pin)?!=genesis.record{return Err(Error::Authentication);}
                    drop(verify(&root,pin,&genesis.record,bundle)?);
                    Ok(true)
                })();
                if result.is_err(){self.fenced=true;}
                result
            }

            /// Explicit idempotent genesis only, under an independently
            /// authorized plan. Reopen after any ambiguous I/O or NV
            /// result. Never rewrite a selected provider or its seed.
            pub fn resume_genesis(&mut self,genesis:Genesis,bundle:&SignedEnvelope<'_>)
                ->Result<(),Error>{
                if self.genesis_selected(&genesis,bundle)?{return Ok(());}
                self.provision(genesis.root,genesis.pin,&genesis.record,bundle)
            }

            /// Root-only rotation: the recipient, envelope, authValue,
            /// device and provisioning definition remain unchanged. Root
            /// replacement and pin selection share one durable commit.
            /// Keep the active slot and external backup until confirmation.
            pub fn rotate(&mut self, expected: BootstrapPin,
                bundle: &SignedEnvelope<'_>) -> Result<BootstrapPin,Error>
            {
                let result = (|| {
                    self.check(expected)?;
                    let (old,pin) = self.current()?;
                    if pin != expected { return Err(Error::Authentication); }
                    let record = self.selected(pin)?;
                    drop(verify(&old,pin,&record,bundle)?);
                    let epoch = pin.binding.root_epoch.checked_add(1).ok_or(Error::InvalidContext)?;
                    let root = Root::generate()?;
                    let next_record = prepare_rotation(&old,&root,pin.binding,
                        pin.custody_digest,&record,epoch)?;
                    let next = BootstrapPin {
                        binding: Binding { root_epoch: epoch, ..pin.binding },
                        custody_digest: digest(&next_record), ..pin
                    };
                    if next.slot()? == pin.slot()? { return Err(Error::Authentication); }
                    drop(verify(&root,next,&next_record,bundle)?);
                    self.stage(next,&next_record)?;
                    self.provider.compare_exchange(Some(pin),root,next)?;
                    let (confirmed,auth) = self.recover_inner(bundle)?;
                    drop(auth);
                    if confirmed != next { return Err(Error::Authentication); }
                    Ok(next)
                })();
                if result.is_err() { self.fenced = true; }
                result
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn root(byte: u8) -> Root {
            Root::import(Zeroizing::new([byte; 32])).unwrap()
        }
        fn binding() -> Binding {
            Binding {
                context: Context { device: [9; 16],
                    recipient: digest(&public_key(&[7; SEED_BYTES]).unwrap()),
                    revision: 1, purpose: Purpose::TpmNvAuth },
                provisioning: [4; 32], root_epoch: 1,
            }
        }

        #[test]
        fn independent_root_roundtrip_and_authenticated_context() {
            let r = root(11);
            let b = binding();
            let a = seal_seed(&r, b, &[7; SEED_BYTES]).unwrap();
            let other = seal_seed(&r, b, &[7; SEED_BYTES]).unwrap();
            assert_ne!(a, other);
            assert_eq!(&open_seed(&r, b, digest(&a), &a).unwrap()[..], &[7; SEED_BYTES]);
            assert!(open_seed(&root(12), b, digest(&a), &a).is_err());
            assert!(open_seed(&r, b, digest(&a), &other).is_err());
            assert!(seal_seed(&r, b, &[8; SEED_BYTES]).is_err());
            assert!(Root::import(Zeroizing::new([0; 32])).is_err());
            for wrong in [
                Binding { root_epoch: 2, ..b },
                Binding { provisioning: [5; 32], ..b },
                Binding { context: Context { revision: 2, ..b.context }, ..b },
                Binding { context: Context { purpose: Purpose::DataKey, ..b.context }, ..b },
                Binding { context: Context { device: [8; 16], ..b.context }, ..b },
                Binding { context: Context { recipient: [8; 32], ..b.context }, ..b },
            ] {
                assert!(open_seed(&r, wrong, digest(&a), &a).is_err());
            }
            for i in [0, 8, 10, 76, HEADER, BINDING_END, EPOCH_END,
                SALT_END, NONCE_END, PAYLOAD_END, RECORD_BYTES - 1] {
                let mut changed = a;
                changed[i] ^= 1;
                assert!(open_seed(&r, b, digest(&changed), &changed).is_err());
            }
            for n in 0..a.len() {
                assert!(open_seed(&r, b, digest(&a), &a[..n]).is_err());
            }
        }

        #[test]
        fn bootstrap_pin_is_canonical_and_epoch_selects_slot() {
            let pin=BootstrapPin{binding:binding(),manifest_digest:[3;32],custody_digest:[4;32]};
            let bytes=pin.encode().unwrap();
            assert_eq!(BootstrapPin::decode(&bytes).unwrap(),pin);
            assert_eq!(pin.slot().unwrap(),0);
            let next=BootstrapPin{binding:Binding{root_epoch:2,..pin.binding},..pin};
            assert_eq!(next.slot().unwrap(),1);
            let invalid=BootstrapPin{binding:Binding{root_epoch:0,..pin.binding},..pin};
            assert!(invalid.slot().is_err());
            for n in 0..bytes.len() { assert!(BootstrapPin::decode(&bytes[..n]).is_err()); }
            for i in [0,8,10,72,76] {
                let mut changed=bytes;
                changed[i]^=1;
                assert!(BootstrapPin::decode(&changed).is_err());
            }
        }

        #[test]
        fn rotation_and_one_use_custody() {
            let old = root(11);
            let new = root(12);
            let b = binding();
            let a = seal_seed(&old, b, &[7; SEED_BYTES]).unwrap();
            assert!(prepare_rotation(&old, &new, b, digest(&a), &a, 1).is_err());
            assert!(prepare_rotation(&old, &new, b, digest(&a), &a, 3).is_err());
            assert!(prepare_rotation(&old, &old, b, digest(&a), &a, 2).is_err());
            let next = prepare_rotation(&old, &new, b, digest(&a), &a, 2).unwrap();
            let next_b = Binding { root_epoch: 2, ..b };
            assert!(open_seed(&old, next_b, digest(&next), &next).is_err());
            assert!(open_seed(&new, next_b, digest(&a), &a).is_err());
            let mut c = OfflineCustody::new(new, next_b, digest(&next), &next);
            assert_eq!(&c.unlock_seed(b.context, b.provisioning).unwrap()[..], &[7; SEED_BYTES]);
            assert!(c.unlock_seed(b.context, b.provisioning).is_err());
            let mut c = OfflineCustody::new(root(12), next_b, digest(&next), &next);
            assert!(c.unlock_seed(b.context, [3; 32]).is_err());
            assert!(c.unlock_seed(b.context, b.provisioning).is_err());
        }
    }
}

 
/// Experimental host-only authenticated CoW block records. Not yet an
/// on-disk SosoFS format; no legacy mount or production integration.
pub mod block {
    extern crate alloc;
    use super::*;
    use crate::authority::{CurrentSelection, SeedCustody};

    const MAGIC: &[u8;8] = b"SOSOEB01";
    const DOMAIN: &[u8] = b"soso: encrypted cow block v1 hkdf-sha256 aes-256-gcm";
    const HEADER_BYTES: usize = 80;
    const SALT_END: usize = HEADER_BYTES + 32;
    pub(crate) const NONCE_END: usize = SALT_END + 12;
    pub const PLAINTEXT_BYTES: usize = 4096;
    pub(crate) const TAG_START: usize = NONCE_END + PLAINTEXT_BYTES;
    pub const RECORD_BYTES: usize = TAG_START + 16;

    /// A separately provisioned 256-bit data key, never the TPM authValue
    /// or custody root. No Debug/Clone; the key is zeroized on drop.
    pub struct DataKey {
        device: [u8;16],
        binding: [u8;32],
        epoch: u64,
        secret: Zeroizing<[u8;SECRET_BYTES]>,
    }

    impl DataKey {
        pub fn generate(device: [u8;16], binding: [u8;32], epoch: u64) -> Result<Self,Error> {
            if device == [0;16] || binding == [0;32] || epoch == 0 { return Err(Error::InvalidContext); }
            let mut secret = Zeroizing::new([0;SECRET_BYTES]);
            random(&mut secret[..])?;
            Ok(Self { device, binding, epoch, secret })
        }

        // Only the isolated emulator test runner may use a raw random
        // fixture key across two separate test processes. No production
        // key import or custody bypass is exposed.
        #[cfg(all(test,feature="host-tpm"))]
        pub(crate) fn swtpm_fixture_key(device:[u8;16],binding:[u8;32],epoch:u64,
            secret:Zeroizing<[u8;SECRET_BYTES]>)->Result<Self,Error>{
            if device==[0;16] || binding==[0;32] || epoch==0 || secret[..]==[0;SECRET_BYTES]{
                return Err(Error::InvalidContext);
            }
            Ok(Self{device,binding,epoch,secret})
        }

        pub(crate) fn matches_root(&self,root:RootCommitment)->bool {
            self.device==root.device && self.binding==root.binding && self.epoch==root.key_epoch
        }

        /// Recover a volume data key from the independently current
        /// durable custody provider. The TPM authValue purpose is never
        /// accepted as a data key, even with valid hybrid signatures.
        pub fn from_custody_manager<P:crate::custody::publication::RootProvider,
            S:crate::custody::publication::CustodySlots>(
            manager:&mut crate::custody::publication::Manager<'_,P,S>,
            bundle:&crate::custody::publication::SignedEnvelope<'_>,
            device:[u8;16],binding:[u8;32],epoch:u64)->Result<Self,Error>
        {
            let (pin,secret)=manager.recover(bundle)?;
            if pin.binding.context.purpose!=Purpose::DataKey
                || pin.binding.context.device!=device || pin.binding.provisioning!=binding
                || pin.binding.context.revision!=epoch
            {return Err(Error::Authentication);}
            Ok(Self{device,binding,epoch,secret})
        }

        /// Transfer for ML-KEM envelope provisioning only. Never persist
        /// plaintext key material with the encrypted records.
        pub fn into_secret(self) -> Zeroizing<[u8;SECRET_BYTES]> { self.secret }

        /// A key may be recovered only from an independently selected,
        /// hybrid-authorized ML-KEM-1024 envelope with the DataKey purpose.
        /// Revision of this envelope is the data-key epoch, not the CoW
        /// generation or the TPM quota revision.
        pub fn from_authorized(selection: CurrentSelection, manifest: &[u8],
            signature: &[u8], envelope: &[u8], keys: &[alloc::vec::Vec<u8>],
            custody: &mut impl SeedCustody) -> Result<Self,Error>
        {
            if selection.context.purpose != Purpose::DataKey {
                return Err(Error::InvalidContext);
            }
            let secret = crate::authority::open_authorized(selection,manifest,signature,
                envelope,keys,custody)?;
            Ok(Self { device: selection.context.device,
                binding: selection.binding, epoch: selection.context.revision, secret })
        }
    }

    // Separately domain-separated AEAD for small immutable OTA
    // metadata bundles stored outside the encrypted catalog. Selection
    // and freshness are supplied by the independently selected inventory.
    // No raw key export, no reuse of the filesystem block key domain.
    #[cfg(feature="a2-confirmation")]
    fn ota_archive_key(key:&DataKey,context:[u8;32],salt:&[u8])
        ->Result<Zeroizing<[u8;32]>,Error>{
        if context==[0;32]{return Err(Error::InvalidContext);}
        let mut derived=Zeroizing::new([0;32]);
        Hkdf::<Sha256>::new(Some(salt),&key.secret[..])
            .expand_multi_info(&[b"soso encrypted OTA evidence v1",&key.device,&key.binding,
                &key.epoch.to_le_bytes(),&context],&mut derived[..])
            .map_err(|_|Error::Authentication)?;
        Ok(derived)
    }

    #[cfg(feature="a2-confirmation")]
    pub(crate) fn seal_ota_archive(key:&DataKey,context:[u8;32],plain:&[u8])
        ->Result<alloc::vec::Vec<u8>,Error>{
        use alloc::vec::Vec;
        // Envelope overhead is 8-byte magic, 32-byte salt, 12-byte
        // nonce, 16-byte tag. Bound payload lengths at the typed caller.
        let mut out=Vec::new();
        out.try_reserve_exact(plain.len().checked_add(68).ok_or(Error::InvalidContext)?)
            .map_err(|_|Error::InvalidContext)?;
        let mut header=[0;52];header[..8].copy_from_slice(b"SOSOAE01");
        random(&mut header[8..40])?;random(&mut header[40..52])?;
        let derived=ota_archive_key(key,context,&header[8..40])?;
        let cipher=Aes256Gcm::new_from_slice(&derived[..]).map_err(|_|Error::Authentication)?;
        let mut payload=Zeroizing::new(Vec::new());
        payload.try_reserve_exact(plain.len()).map_err(|_|Error::InvalidContext)?;
        payload.extend_from_slice(plain);
        let tag=cipher.encrypt_in_place_detached(Nonce::from_slice(&header[40..52]),
            &header,&mut payload[..]).map_err(|_|Error::Authentication)?;
        out.extend_from_slice(&header);out.extend_from_slice(&payload);out.extend_from_slice(&tag);
        Ok(out)
    }

    #[cfg(feature="a2-confirmation")]
    pub(crate) fn open_ota_archive(key:&DataKey,context:[u8;32],expected:[u8;32],bytes:&[u8])
        ->Result<Zeroizing<alloc::vec::Vec<u8>>,Error>{
        use alloc::vec::Vec;
        if bytes.len()<68 || &bytes[..8]!=b"SOSOAE01" || expected==[0;32] || digest(bytes)!=expected{
            return Err(Error::Authentication);
        }
        let derived=ota_archive_key(key,context,&bytes[8..40])?;
        let cipher=Aes256Gcm::new_from_slice(&derived[..]).map_err(|_|Error::Authentication)?;
        let end=bytes.len()-16;
        let mut plain=Zeroizing::new(Vec::new());
        plain.try_reserve_exact(end-52).map_err(|_|Error::InvalidContext)?;
        plain.extend_from_slice(&bytes[52..end]);
        cipher.decrypt_in_place_detached(Nonce::from_slice(&bytes[40..52]),&bytes[..52],
            &mut plain[..],Tag::from_slice(&bytes[end..])).map_err(|_|Error::Authentication)?;
        Ok(plain)
    }

    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    #[repr(u8)]
    pub enum Kind { Data=1, Tree=2, Bitmap=3 }

    /// The expected identity is supplied by authenticated parent metadata
    /// or the authenticated root commitment, never inferred from ciphertext.
    /// For data, owner is the inode and logical is the logical block index.
    /// For tree/bitmap metadata owner must be zero; logical identifies
    /// the node/bitmap position in the authenticated parent.
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    pub struct BlockContext {
        pub device: [u8;16],
        pub key_epoch: u64,
        pub generation: u64,
        pub physical: u64,
        pub owner: u64,
        pub logical: u64,
        pub kind: Kind,
    }

    impl BlockContext {
        fn header(self, key: &DataKey) -> Result<[u8;HEADER_BYTES],Error> {
            if self.device != key.device || self.key_epoch != key.epoch
                || self.generation == 0 || self.physical < 2
                || (self.kind == Kind::Data && self.owner == 0)
                || (self.kind != Kind::Data && self.owner != 0)
            {
                return Err(Error::InvalidContext);
            }
            let mut out = [0;HEADER_BYTES];
            out[..8].copy_from_slice(MAGIC);
            out[8..10].copy_from_slice(&SUITE.to_le_bytes());
            out[10] = self.kind as u8;
            out[16..32].copy_from_slice(&self.device);
            out[32..40].copy_from_slice(&self.key_epoch.to_le_bytes());
            out[40..48].copy_from_slice(&self.generation.to_le_bytes());
            out[48..56].copy_from_slice(&self.physical.to_le_bytes());
            out[56..64].copy_from_slice(&self.owner.to_le_bytes());
            out[64..72].copy_from_slice(&self.logical.to_le_bytes());
            Ok(out)
        }
    }

    fn derive(key: &DataKey, aad: &[u8]) -> Result<Zeroizing<[u8;32]>,Error> {
        let mut derived = Zeroizing::new([0;32]);
        let context_hash = digest(aad);
        Hkdf::<Sha256>::new(Some(&aad[HEADER_BYTES..SALT_END]), &key.secret[..])
            .expand_multi_info(&[DOMAIN,&key.binding,&context_hash], &mut derived[..])
            .map_err(|_|Error::Authentication)?;
        Ok(derived)
    }

    /// A fresh 256-bit salt derives a per-write key, and a fresh 96-bit
    /// nonce is generated for every invocation. Repeating a CoW address
    /// or generation after an interrupted write therefore does not
    /// deterministically repeat a key/nonce pair. This assumes a healthy
    /// OS CSPRNG even after reboot; snapshot rollback of RNG state is not
    /// supported. Entropy failure returns an error, never a fallback.
    pub fn seal_block(key: &DataKey, context: BlockContext,
        plain: &[u8;PLAINTEXT_BYTES]) -> Result<[u8;RECORD_BYTES],Error>
    {
        let mut out = [0;RECORD_BYTES];
        out[..HEADER_BYTES].copy_from_slice(&context.header(key)?);
        random(&mut out[HEADER_BYTES..SALT_END])?;
        random(&mut out[SALT_END..NONCE_END])?;
        let derived = derive(key,&out[..NONCE_END])?;
        let cipher = Aes256Gcm::new_from_slice(&derived[..]).map_err(|_|Error::Authentication)?;
        let mut payload = Zeroizing::new(*plain);
        let tag = cipher.encrypt_in_place_detached(
            Nonce::from_slice(&out[SALT_END..NONCE_END]),&out[..NONCE_END],&mut payload[..],
        ).map_err(|_|Error::Authentication)?;
        out[NONCE_END..TAG_START].copy_from_slice(&payload[..]);
        out[TAG_START..].copy_from_slice(&tag);
        Ok(out)
    }

    /// The expected digest must come from an authenticated parent or
    /// independently pinned current root. AEAD alone cannot detect replay
    /// of an older valid record at the same logical/physical address.
    /// No plaintext is returned on any validation or authentication error.
    pub fn open_block(key: &DataKey, context: BlockContext, expected_digest: [u8;32],
        bytes: &[u8]) -> Result<Zeroizing<[u8;PLAINTEXT_BYTES]>,Error>
    {
        let header = context.header(key)?;
        if bytes.len() != RECORD_BYTES || bytes[..HEADER_BYTES] != header {
            return Err(Error::InvalidEnvelope);
        }
        if expected_digest == [0;32] || digest(bytes) != expected_digest {
            return Err(Error::Authentication);
        }
        let derived = derive(key,&bytes[..NONCE_END])?;
        let cipher = Aes256Gcm::new_from_slice(&derived[..]).map_err(|_|Error::Authentication)?;
        let mut plain = Zeroizing::new([0;PLAINTEXT_BYTES]);
        plain.copy_from_slice(&bytes[NONCE_END..TAG_START]);
        cipher.decrypt_in_place_detached(
            Nonce::from_slice(&bytes[SALT_END..NONCE_END]),&bytes[..NONCE_END],
            &mut plain[..],Tag::from_slice(&bytes[TAG_START..]),
        ).map_err(|_|Error::Authentication)?;
        Ok(plain)
    }

    /// Reference carried by an authenticated parent. The generation is
    /// the generation that created this immutable record, not necessarily
    /// the generation of its parent: CoW may reuse unchanged subtrees.
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    pub struct RecordRef {
        pub physical: u64,
        pub logical: u64,
        pub generation: u64,
        pub digest: [u8;32],
    }

    const REF_BYTES: usize = 56;
    impl RecordRef {
        fn validate(self, geometry: u64, generation: u64) -> Result<(),Error> {
            if self.physical < 2 || self.physical >= geometry || self.generation == 0
                || self.generation > generation || self.digest == [0;32]
            {
                return Err(Error::InvalidContext);
            }
            Ok(())
        }
        fn encode(self) -> [u8;REF_BYTES] {
            let mut out=[0;REF_BYTES];
            out[..8].copy_from_slice(&self.physical.to_le_bytes());
            out[8..16].copy_from_slice(&self.logical.to_le_bytes());
            out[16..24].copy_from_slice(&self.generation.to_le_bytes());
            out[24..].copy_from_slice(&self.digest);
            out
        }
        fn decode(bytes: &[u8]) -> Self {
            // Private helper called only with exactly REF_BYTES bytes.
            Self {
                physical:u64::from_le_bytes(bytes[..8].try_into().unwrap()),
                logical:u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
                generation:u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
                digest:bytes[24..].try_into().unwrap(),
            }
        }
    }

    pub const ROOT_BYTES: usize=120+2*REF_BYTES;

    /// Physical mapping is part of the authenticated commitment. The
    /// existing isolated pair format keeps its original encoding (0).
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    #[repr(u8)]
    pub enum Layout { Pairs=0, Packed=2 }

    impl Layout {
        pub(crate) fn decode(value:u8)->Result<Self,Error>{
            match value {0=>Ok(Self::Pairs),2=>Ok(Self::Packed),_=>Err(Error::InvalidEnvelope)}
        }
    }

    /// A catalog volume cannot be interpreted as a reference-only graph.
    /// The profile is part of the independently pinned root digest.
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    #[repr(u8)]
    pub enum Profile { Graph=0, Catalog=1 }

    impl Profile {
        pub(crate) fn decode(value:u8)->Result<Self,Error>{
            match value {0=>Ok(Self::Graph),1=>Ok(Self::Catalog),_=>Err(Error::InvalidEnvelope)}
        }
    }

    /// Experimental root commitment for one CoW generation. Bitmap refers
    /// to the authenticated root of its descriptor tree, not an assumption
    /// that all allocation bits fit in one record. The real tree/bitmap
    /// layout and its mapping to physical sectors are not implemented.
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    pub struct RootCommitment {
        pub layout:Layout,
        pub profile:Profile,
        pub device:[u8;16],
        pub binding:[u8;32],
        pub key_epoch:u64,
        pub generation:u64,
        pub geometry:u64,
        pub previous:[u8;32],
        pub tree:RecordRef,
        pub bitmap:RecordRef,
    }

    /// The current root's digest and identity must be authenticated and
    /// freshness-protected outside the filesystem, e.g. by a trusted
    /// checkpoint authority. Never construct this from an untrusted
    /// superblock, even one containing a valid previous digest.
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    pub struct RootPin {
        pub device:[u8;16],
        pub binding:[u8;32],
        pub key_epoch:u64,
        pub generation:u64,
        pub digest:[u8;32],
    }

    impl RootCommitment {
        pub fn encode(self)->Result<[u8;ROOT_BYTES],Error> {
            if self.device==[0;16] || self.binding==[0;32] || self.key_epoch==0
                || self.generation==0 || self.geometry<4
                || (self.generation==1)!=(self.previous==[0;32])
                || self.tree.physical==self.bitmap.physical
            {
                return Err(Error::InvalidContext);
            }
            self.tree.validate(self.geometry,self.generation)?;
            self.bitmap.validate(self.geometry,self.generation)?;
            let mut out=[0;ROOT_BYTES];
            out[..8].copy_from_slice(b"SOSOER01");
            out[8..10].copy_from_slice(&SUITE.to_le_bytes());
            out[10]=self.layout as u8;
            out[11]=self.profile as u8;
            out[16..32].copy_from_slice(&self.device);
            out[32..40].copy_from_slice(&self.key_epoch.to_le_bytes());
            out[40..48].copy_from_slice(&self.generation.to_le_bytes());
            out[48..56].copy_from_slice(&self.geometry.to_le_bytes());
            out[56..88].copy_from_slice(&self.previous);
            out[88..120].copy_from_slice(&self.binding);
            out[120..120+REF_BYTES].copy_from_slice(&self.tree.encode());
            out[120+REF_BYTES..].copy_from_slice(&self.bitmap.encode());
            Ok(out)
        }

        pub(crate) fn decode(bytes:&[u8])->Result<Self,Error> {
            if bytes.len()!=ROOT_BYTES {return Err(Error::InvalidEnvelope);}
            let root=Self {
                layout:Layout::decode(bytes[10])?,
                profile:Profile::decode(bytes[11])?,
                device:bytes[16..32].try_into().unwrap(),
                key_epoch:u64::from_le_bytes(bytes[32..40].try_into().unwrap()),
                generation:u64::from_le_bytes(bytes[40..48].try_into().unwrap()),
                geometry:u64::from_le_bytes(bytes[48..56].try_into().unwrap()),
                previous:bytes[56..88].try_into().unwrap(),
                binding:bytes[88..120].try_into().unwrap(),
                tree:RecordRef::decode(&bytes[120..120+REF_BYTES]),
                bitmap:RecordRef::decode(&bytes[120+REF_BYTES..]),
            };
            if root.encode()?.as_slice()!=bytes {return Err(Error::InvalidEnvelope);}
            Ok(root)
        }

        /// Construct the next generation only for the same key epoch and
        /// geometry. Offline grow/key migration require separate protocols.
        /// This validates the link, but does not publish an authenticated pin.
        pub fn successor(self, next:Self)->Result<[u8;ROOT_BYTES],Error> {
            let old=self.encode()?;
            if self.layout!=next.layout || self.profile!=next.profile || self.device!=next.device || self.binding!=next.binding
                || self.key_epoch!=next.key_epoch || self.geometry!=next.geometry
                || self.generation.checked_add(1)!=Some(next.generation)
                || digest(&old)!=next.previous
            {
                return Err(Error::InvalidContext);
            }
            next.encode()
        }
    }

    /// Only obtained by matching an independently trusted current pin.
    /// No API selects the largest generation by scanning disk records.
    pub struct SelectedRoot(RootCommitment);

    impl SelectedRoot {
        pub fn recover(pin:RootPin, bytes:&[u8])->Result<Self,Error> {
            if pin.digest==[0;32] || digest(bytes)!=pin.digest {
                return Err(Error::Authentication);
            }
            let root=RootCommitment::decode(bytes)?;
            if root.device!=pin.device || root.binding!=pin.binding
                || root.key_epoch!=pin.key_epoch || root.generation!=pin.generation
            {
                return Err(Error::Authentication);
            }
            Ok(Self(root))
        }

        pub fn commitment(&self)->RootCommitment {self.0}

        fn open_metadata(&self,key:&DataKey,r:RecordRef,kind:Kind,bytes:&[u8])
            ->Result<Zeroizing<[u8;PLAINTEXT_BYTES]>,Error>
        {
            let root=self.0;
            if !key.matches_root(root){return Err(Error::Authentication);}
            r.validate(root.geometry,root.generation)?;
            let context=BlockContext {
                device:root.device,key_epoch:root.key_epoch,generation:r.generation,
                physical:r.physical,owner:0,logical:r.logical,kind,
            };
            open_block(key,context,r.digest,bytes)
        }

        pub fn open_tree(&self,key:&DataKey,bytes:&[u8])
            ->Result<Zeroizing<[u8;PLAINTEXT_BYTES]>,Error>
        {
            self.open_metadata(key,self.0.tree,Kind::Tree,bytes)
        }

        pub fn open_bitmap(&self,key:&DataKey,bytes:&[u8])
            ->Result<Zeroizing<[u8;PLAINTEXT_BYTES]>,Error>
        {
            self.open_metadata(key,self.0.bitmap,Kind::Bitmap,bytes)
        }
    }

    /// Protocol for publication of an encrypted root. Requires a separate
    /// freshness authority; neither AEAD nor a chain of on-disk hashes
    /// alone can establish that a root is current.
    pub mod journal {
        use super::*;

        /// Must authenticate the current pin and implement durable,
        /// atomic CAS under an exclusive volume maintenance lease.
        /// Not implemented by a plain superblock or rollbackable file.
        pub trait RootAuthority {
            fn current(&mut self) -> Result<RootPin,Error>;
            fn compare_exchange(&mut self,old:RootPin,next:RootPin) -> Result<(),Error>;
            /// Mandatory independent physical-reservation admission for
            /// Storage. Bare checkpoint authorities are not writable
            /// volume authorities; no missing-policy fallback.
            fn physical_floor(&mut self,_root:RootCommitment,_physical_blocks:u64)
                ->Result<u64,Error>{Err(Error::Authentication)}

        }

        /// Reserved root slots and the storage backing the staged graph.
        /// Flush must cover all staged data/metadata writes, and readback
        /// must bypass stale caches. Unreachable records must not be
        /// reclaimed or overwritten while the old root is authoritative.
        pub trait RootStorage {
            fn flush_records(&mut self) -> Result<(),Error>;
            fn read_root(&mut self,slot:u8) -> Result<[u8;ROOT_BYTES],Error>;
            fn write_root(&mut self,slot:u8,record:&[u8;ROOT_BYTES]) -> Result<(),Error>;
            fn flush_roots(&mut self) -> Result<(),Error>;
        }

        fn slot(generation:u64) -> Result<u8,Error> {
            if generation==0 {return Err(Error::InvalidContext);}
            Ok(((generation-1)&1) as u8)
        }

        /// Prototype only: exclusive ownership of authority, root slots,
        /// staged graph and allocator is required. The actual filesystem
        /// transaction implementation must supply this ownership.
        pub struct Journal<'a,A,S> {
            authority:&'a mut A,
            storage:&'a mut S,
            device:[u8;16],
            binding:[u8;32],
            fenced:bool,
        }

        impl<'a,A:RootAuthority,S:RootStorage> Journal<'a,A,S> {
            pub fn new(authority:&'a mut A,storage:&'a mut S,
                device:[u8;16],binding:[u8;32])->Result<Self,Error>
            {
                if device==[0;16] || binding==[0;32] {return Err(Error::InvalidContext);}
                Ok(Self{authority,storage,device,binding,fenced:false})
            }

            fn recover_inner(&mut self)->Result<(RootPin,SelectedRoot),Error> {
                if self.fenced {return Err(Error::Authentication);}
                let pin=self.authority.current()?;
                if pin.device!=self.device || pin.binding!=self.binding {
                    return Err(Error::Authentication);
                }
                let bytes=self.storage.read_root(slot(pin.generation)?)?;
                let selected=SelectedRoot::recover(pin,&bytes)?;
                Ok((pin,selected))
            }

            /// Select the exact root only. Before exposing any writable
            /// mount, the caller must authenticate and validate its
            /// complete data/metadata graph against this commitment.
            pub fn recover(&mut self)->Result<(RootPin,SelectedRoot),Error> {
                let result=self.recover_inner();
                if result.is_err() {self.fenced=true;}
                result
            }

            /// Publish exactly the successor of the currently pinned root.
            /// The validator MUST authenticate the entire durable staged
            /// graph using the data key, check allocator ownership,
            /// bounds/aliasing and reachability, perform no staged writes,
            /// and preserve the old root
            /// until CAS confirmation. A successful callback is a trusted
            /// filesystem contract, not evidence supplied by this codec.
            /// On ambiguous error discard this journal and recover first.
            pub fn publish(&mut self,expected:RootPin,next:RootCommitment,
                validate:impl FnOnce(&mut S,&RootCommitment)->Result<(),Error>)
                ->Result<RootPin,Error>
            {
                let result=(|| {
                    let (old,selected)=self.recover_inner()?;
                    if old!=expected {return Err(Error::Authentication);}
                    let bytes=selected.commitment().successor(next)?;
                    let pin=RootPin{device:next.device,binding:next.binding,
                        key_epoch:next.key_epoch,generation:next.generation,digest:digest(&bytes)};
                    let inactive=slot(pin.generation)?;
                    if inactive==slot(old.generation)? {return Err(Error::InvalidContext);}
                    self.storage.flush_records()?;
                    validate(self.storage,&next)?;
                    self.storage.write_root(inactive,&bytes)?;
                    self.storage.flush_roots()?;
                    if self.storage.read_root(inactive)?!=bytes {
                        return Err(Error::Authentication);
                    }
                    self.authority.compare_exchange(old,pin)?;
                    let (confirmed,root)=self.recover_inner()?;
                    if confirmed!=pin || root.commitment()!=next {
                        return Err(Error::Authentication);
                    }
                    Ok(pin)
                })();
                if result.is_err() {self.fenced=true;}
                result
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn fixture() -> (DataKey,BlockContext) {
            let device=[3;16];
            let key=DataKey::generate(device,[6;32],1).unwrap();
            let context=BlockContext{device,key_epoch:1,generation:7,physical:42,
                owner:9,logical:0,kind:Kind::Data};
            (key,context)
        }

        #[test]
        fn root_journal_never_selects_uncommitted_or_historical_generation() {
            use super::journal::{Journal,RootAuthority,RootStorage};
            struct Authority { pin:RootPin,fail:u8,writes:usize }
            impl RootAuthority for Authority {
                fn current(&mut self)->Result<RootPin,Error>{Ok(self.pin)}
                fn compare_exchange(&mut self,old:RootPin,next:RootPin)->Result<(),Error>{
                    if old!=self.pin || self.fail==1 {return Err(Error::Authentication);}
                    self.pin=next;
                    self.writes+=1;
                    if self.fail==2 {return Err(Error::Authentication);}
                    Ok(())
                }
            }
            struct Storage { slots:[[u8;ROOT_BYTES];2],fail:u8,events:u8 }
            impl RootStorage for Storage {
                fn flush_records(&mut self)->Result<(),Error>{
                    if self.fail==1 {return Err(Error::Authentication);}
                    self.events=1;
                    Ok(())
                }
                fn read_root(&mut self,slot:u8)->Result<[u8;ROOT_BYTES],Error>{
                    let mut bytes=*self.slots.get(slot as usize).ok_or(Error::InvalidEnvelope)?;
                    if self.fail==4 && slot==1 {bytes[0]^=1;}
                    Ok(bytes)
                }
                fn write_root(&mut self,slot:u8,record:&[u8;ROOT_BYTES])->Result<(),Error>{
                    // The validation callback must run after record flush
                    // and before the root record is staged.
                    assert_eq!(self.events,2);
                    let dst=self.slots.get_mut(slot as usize).ok_or(Error::InvalidEnvelope)?;
                    if self.fail==2 {
                        dst[..32].copy_from_slice(&record[..32]);
                        return Err(Error::Authentication);
                    }
                    *dst=*record;
                    self.events=3;
                    Ok(())
                }
                fn flush_roots(&mut self)->Result<(),Error>{
                    assert_eq!(self.events,3);
                    if self.fail==3 {return Err(Error::Authentication);}
                    self.events=4;
                    Ok(())
                }
            }

            let device=[3;16];
            let binding=[4;32];
            let old=RootCommitment{layout:Layout::Pairs,profile:Profile::Graph,device,binding,key_epoch:1,generation:1,geometry:512,
                previous:[0;32],tree:RecordRef{physical:2,logical:0,generation:1,digest:[5;32]},
                bitmap:RecordRef{physical:3,logical:0,generation:1,digest:[6;32]}};
            let old_bytes=old.encode().unwrap();
            let pin=RootPin{device,binding,key_epoch:1,generation:1,digest:digest(&old_bytes)};
            let next=RootCommitment{generation:2,previous:pin.digest,
                tree:RecordRef{physical:4,generation:2,digest:[7;32],..old.tree},..old};
            let next_bytes=old.successor(next).unwrap();
            let next_pin=RootPin{generation:2,digest:digest(&next_bytes),..pin};
            for (disk_fail,authority_fail,validation_fail) in [
                (0,0,false),(1,0,false),(2,0,false),(3,0,false),(4,0,false),
                (0,1,false),(0,2,false),(0,0,true),
            ] {
                let mut authority=Authority{pin,fail:authority_fail,writes:0};
                let mut storage=Storage{slots:[old_bytes,[0;ROOT_BYTES]],fail:disk_fail,events:0};
                {
                    let mut journal=Journal::new(&mut authority,&mut storage,device,binding).unwrap();
                    let result=journal.publish(pin,next,|storage,root|{
                        assert_eq!(storage.events,1);
                        assert_eq!(*root,next);
                        if validation_fail {return Err(Error::Authentication);}
                        storage.events=2;
                        Ok(())
                    });
                    if disk_fail==0 && authority_fail==0 && !validation_fail {
                        assert_eq!(result.unwrap(),next_pin);
                    } else {
                        assert!(result.is_err());
                        assert!(journal.recover().is_err());
                    }
                }
                assert_eq!(storage.slots[0],old_bytes);
                let committed=disk_fail==0 && authority_fail!=1 && !validation_fail;
                assert_eq!(authority.writes,if committed {1} else {0});
                storage.fail=0;
                authority.fail=0;
                {
                    let mut journal=Journal::new(&mut authority,&mut storage,device,binding).unwrap();
                    let (actual,root)=journal.recover().unwrap();
                    assert_eq!(actual,if committed {next_pin} else {pin});
                    assert_eq!(root.commitment(),if committed {next} else {old});
                }
                if committed {
                    storage.slots[1]=[0;ROOT_BYTES];
                    let mut journal=Journal::new(&mut authority,&mut storage,device,binding).unwrap();
                    // A valid historical root remains on disk but cannot
                    // be selected after the independent commit.
                    assert!(journal.recover().is_err());
                }
            }
        }

        #[test]
        fn current_root_binds_tree_bitmap_and_immutable_generation() {
            let (key,data)=fixture();
            let tree=BlockContext{kind:Kind::Tree,owner:0,logical:19,..data};
            let bitmap=BlockContext{kind:Kind::Bitmap,owner:0,logical:0,physical:43,..tree};
            let tree_bytes=seal_block(&key,tree,&[11;PLAINTEXT_BYTES]).unwrap();
            let bitmap_bytes=seal_block(&key,bitmap,&[22;PLAINTEXT_BYTES]).unwrap();
            let root=RootCommitment{layout:Layout::Pairs,profile:Profile::Graph,device:data.device,binding:[6;32],key_epoch:1,generation:7,
                geometry:512,previous:[8;32],
                tree:RecordRef{physical:tree.physical,logical:tree.logical,
                    generation:tree.generation,digest:digest(&tree_bytes)},
                bitmap:RecordRef{physical:bitmap.physical,logical:bitmap.logical,
                    generation:bitmap.generation,digest:digest(&bitmap_bytes)},
            };
            let bytes=root.encode().unwrap();
            let pin=RootPin{device:root.device,binding:root.binding,key_epoch:root.key_epoch,
                generation:root.generation,digest:digest(&bytes)};
            let selected=SelectedRoot::recover(pin,&bytes).unwrap();
            assert_eq!(selected.commitment(),root);
            assert_eq!(&selected.open_tree(&key,&tree_bytes).unwrap()[..],&[11;PLAINTEXT_BYTES]);
            assert_eq!(&selected.open_bitmap(&key,&bitmap_bytes).unwrap()[..],&[22;PLAINTEXT_BYTES]);
            assert!(selected.open_tree(&key,&bitmap_bytes).is_err());
            assert!(selected.open_bitmap(&key,&tree_bytes).is_err());
            let replacement=seal_block(&key,tree,&[11;PLAINTEXT_BYTES]).unwrap();
            assert!(selected.open_tree(&key,&replacement).is_err());

            // Unchanged immutable children remain valid in a newer
            // generation. Their creation generation is not rewritten.
            let next=RootCommitment{generation:8,previous:pin.digest,..root};
            let next_bytes=root.successor(next).unwrap();
            let next_pin=RootPin{generation:8,digest:digest(&next_bytes),..pin};
            let selected=SelectedRoot::recover(next_pin,&next_bytes).unwrap();
            assert_eq!(&selected.open_tree(&key,&tree_bytes).unwrap()[..],&[11;PLAINTEXT_BYTES]);
            assert!(SelectedRoot::recover(next_pin,&bytes).is_err());
            assert!(SelectedRoot::recover(pin,&next_bytes).is_err());
            assert!(SelectedRoot::recover(RootPin{binding:[7;32],..next_pin},&next_bytes).is_err());
            for wrong in [
                RootCommitment{generation:9,..next},
                RootCommitment{previous:[1;32],..next},
                RootCommitment{key_epoch:2,..next},
                RootCommitment{profile:Profile::Catalog,..next},
                RootCommitment{geometry:513,..next},
                RootCommitment{binding:[7;32],..next},
                RootCommitment{tree:RecordRef{generation:9,..root.tree},..next},
                RootCommitment{bitmap:RecordRef{physical:root.tree.physical,..root.bitmap},..next},
                RootCommitment{tree:RecordRef{physical:512,..root.tree},..next},
            ] {
                assert!(root.successor(wrong).is_err());
            }
            for n in 0..bytes.len() {
                assert!(SelectedRoot::recover(pin,&bytes[..n]).is_err());
            }
            for i in [0,8,10,15] {
                let mut changed=bytes;
                changed[i]^=1;
                assert!(SelectedRoot::recover(RootPin{digest:digest(&changed),..pin},&changed).is_err());
            }
        }

        #[test]
        fn cow_retry_uses_fresh_keys_and_exact_record_selection() {
            let (key,context)=fixture();
            let plain=[42;PLAINTEXT_BYTES];
            let old=seal_block(&key,context,&plain).unwrap();
            let retry=seal_block(&key,context,&plain).unwrap();
            assert_ne!(&old[HEADER_BYTES..SALT_END],&retry[HEADER_BYTES..SALT_END]);
            assert_ne!(&old[NONCE_END..TAG_START],&retry[NONCE_END..TAG_START]);
            assert_eq!(&open_block(&key,context,digest(&retry),&retry).unwrap()[..],&plain);
            assert!(open_block(&key,context,digest(&retry),&old).is_err());
            // A historic record remains cryptographically valid if its
            // historic digest is explicitly supplied: freshness is external.
            assert_eq!(&open_block(&key,context,digest(&old),&old).unwrap()[..],&plain);
        }

        #[test]
        fn block_rejects_context_substitution_corruption_and_downgrade() {
            let (key,context)=fixture();
            let bytes=seal_block(&key,context,&[42;PLAINTEXT_BYTES]).unwrap();
            let expected=digest(&bytes);
            for wrong in [
                BlockContext{device:[4;16],..context},
                BlockContext{key_epoch:2,..context},
                BlockContext{generation:8,..context},
                BlockContext{physical:43,..context},
                BlockContext{owner:10,..context},
                BlockContext{logical:1,..context},
                BlockContext{kind:Kind::Tree,owner:0,..context},
            ] {
                assert!(open_block(&key,wrong,expected,&bytes).is_err());
            }
            let other=DataKey::generate(context.device,key.binding,context.key_epoch).unwrap();
            assert!(open_block(&other,context,expected,&bytes).is_err());
            // Even deliberately reusing the same master secret and
            // device UUID under another provisioning identity cannot
            // authenticate a record from this volume.
            let wrong_binding=DataKey{device:key.device,epoch:key.epoch,
                binding:[99;32],secret:Zeroizing::new(*key.secret)};
            assert!(open_block(&wrong_binding,context,expected,&bytes).is_err());
            for i in [0,8,10,11,72,HEADER_BYTES,SALT_END,NONCE_END,TAG_START,RECORD_BYTES-1] {
                let mut changed=bytes;
                changed[i]^=1;
                assert!(open_block(&key,context,digest(&changed),&changed).is_err());
            }
            for n in 0..bytes.len() {
                assert!(open_block(&key,context,expected,&bytes[..n]).is_err());
            }
            assert!(open_block(&key,context,[0;32],&bytes).is_err());
            assert!(seal_block(&key,BlockContext{generation:0,..context},&[0;PLAINTEXT_BYTES]).is_err());
        }

        #[test]
        fn data_and_metadata_domains_are_not_interchangeable() {
            let (key,data)=fixture();
            let tree=BlockContext{owner:0,kind:Kind::Tree,..data};
            let bitmap=BlockContext{kind:Kind::Bitmap,..tree};
            let plain=[0;PLAINTEXT_BYTES];
            let bytes=seal_block(&key,tree,&plain).unwrap();
            assert_eq!(&open_block(&key,tree,digest(&bytes),&bytes).unwrap()[..],&plain);
            assert!(open_block(&key,data,digest(&bytes),&bytes).is_err());
            assert!(open_block(&key,bitmap,digest(&bytes),&bytes).is_err());
            assert!(seal_block(&key,BlockContext{owner:0,..data},&plain).is_err());
            assert!(seal_block(&key,BlockContext{owner:1,..tree},&plain).is_err());
        }
    }
}
