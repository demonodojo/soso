//! Signed programs: who may ask the kernel for a capability, beyond the exact
//! binaries it was built with.
//!
//! The signature is a fixed-size trailer after the ELF, so program and
//! signature are always replaced together and nothing else has to carry it.
//! It is hybrid: ML-DSA-65 (FIPS 204) against a quantum computer, Ed25519
//! against a flaw in the much younger post-quantum code. Both must be valid.
//! `openssl` makes the keys and the signatures; no private key is read here.
//!
//! ```text
//! ELF … | name[16] | capabilities u64 | version 3×u32 | ed25519[64] | ml-dsa[3309] | magic[8]
//! ```

#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use ml_dsa::{EncodedSignature, EncodedVerifyingKey, MlDsa65};
use sha2::{Digest, Sha256};
use signature::Verifier as _;

pub const MAGIC: &[u8; 8] = b"SOSOSIG1";
/// First bytes of everything signed, so that a signature these keys made for
/// another purpose is not valid here.
const DOMAIN: &[u8] = b"soso: programa firmado v1\0";
/// Separate authorization domain: program/release signatures are never
/// valid for the persistent shared-volume quota authority.
const QUOTA_DOMAIN: &[u8] = b"soso: shared quota anchor v1\0";
pub const QUOTA_ANCHOR_BYTES: usize = 72;
const ED_KEY: usize = 32;
const ED_SIG: usize = 64;
const PQ_KEY: usize = 1952;
const PQ_SIG: usize = 3309;
/// Ed25519 followed by ML-DSA-65, in keys and in signatures.
pub const KEY: usize = ED_KEY + PQ_KEY;
pub const SIGNATURE: usize = ED_SIG + PQ_SIG;
const CLAIM: usize = 36;
pub const TRAILER: usize = CLAIM + SIGNATURE + MAGIC.len();

pub type Version = (u32, u32, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claim {
    pub name: [u8; 16],
    pub capabilities: u64,
    pub version: Version,
}

impl Claim {
    pub fn new(name: &str, capabilities: u64, version: Version) -> Option<Self> {
        let ok = !name.is_empty() && name.len() <= 16
            && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !ok { return None; }
        let mut padded = [0; 16];
        padded[..name.len()].copy_from_slice(name.as_bytes());
        Some(Self { name: padded, capabilities, version })
    }

    pub fn is_named(&self, name: &str) -> bool {
        Self::new(name, 0, (0, 0, 0)).is_some_and(|c| c.name == self.name)
    }

    fn bytes(&self) -> [u8; CLAIM] {
        let mut out = [0; CLAIM];
        out[..16].copy_from_slice(&self.name);
        out[16..24].copy_from_slice(&self.capabilities.to_le_bytes());
        for (i, n) in [self.version.0, self.version.1, self.version.2].iter().enumerate() {
            out[24 + i * 4..28 + i * 4].copy_from_slice(&n.to_le_bytes());
        }
        out
    }
}

/// The program and its trailer, if it has one. Nothing is verified yet.
pub fn split(file: &[u8]) -> Option<(&[u8], Claim, &[u8])> {
    let at = file.len().checked_sub(TRAILER)?;
    let (body, t) = file.split_at(at);
    if &t[CLAIM + SIGNATURE..] != MAGIC { return None; }
    let word = |i: usize| u32::from_le_bytes([t[i], t[i + 1], t[i + 2], t[i + 3]]);
    let claim = Claim {
        name: t[..16].try_into().ok()?,
        capabilities: u64::from_le_bytes(t[16..24].try_into().ok()?),
        version: (word(24), word(28), word(32)),
    };
    Some((body, claim, &t[CLAIM..CLAIM + SIGNATURE]))
}

/// The program without its trailer; the same bytes if it is not signed.
pub fn body(file: &[u8]) -> &[u8] {
    split(file).map_or(file, |(body, ..)| body)
}

/// What gets signed: the claim and the digest of the program it is about.
pub fn message(body: &[u8], claim: &Claim) -> Vec<u8> {
    let mut out = Vec::with_capacity(DOMAIN.len() + CLAIM + 32);
    out.extend_from_slice(DOMAIN);
    out.extend_from_slice(&claim.bytes());
    out.extend_from_slice(&Sha256::digest(body));
    out
}

pub fn attach(body: &[u8], claim: &Claim, signature: &[u8; SIGNATURE]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + TRAILER);
    out.extend_from_slice(body);
    out.extend_from_slice(&claim.bytes());
    out.extend_from_slice(signature);
    out.extend_from_slice(MAGIC);
    out
}

fn signed_by(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    if key.len() != KEY || signature.len() != SIGNATURE { return false; }
    let (ed_key, pq_key) = key.split_at(ED_KEY);
    let (ed_sig, pq_sig) = signature.split_at(ED_SIG);
    ed25519(ed_key, message, ed_sig) && ml_dsa(pq_key, message, pq_sig)
}

fn ed25519(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let (Ok(key), Ok(signature)) = (key.try_into(), signature.try_into()) else { return false };
    ed25519_dalek::VerifyingKey::from_bytes(key).is_ok_and(|k|
        k.verify_strict(message, &ed25519_dalek::Signature::from_bytes(signature)).is_ok())
}

// Apart from its caller: the expanded matrix lives on this stack frame.
#[inline(never)]
fn ml_dsa(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let mut encoded = EncodedVerifyingKey::<MlDsa65>::default();
    let mut sig = EncodedSignature::<MlDsa65>::default();
    if key.len() != encoded.len() || signature.len() != sig.len() { return false; }
    encoded.copy_from_slice(key);
    sig.copy_from_slice(signature);
    let Some(sig) = ml_dsa::Signature::<MlDsa65>::decode(&sig) else { return false };
    ml_dsa::VerifyingKey::<MlDsa65>::decode(&encoded).verify(message, &sig).is_ok()
}

/// Stack for `verify`: with room to spare, and far more than a kernel stack has
/// (unoptimized it needs between 320 and 384 KiB).
pub const STACK: usize = 1024 * 1024;

/// The claim of `file` if one of `keys` signed it for exactly these bytes.
pub fn verify(file: &[u8], keys: &[Vec<u8>]) -> Option<Claim> {
    let (body, claim, signature) = split(file)?;
    let message = message(body, &claim);
    keys.iter().any(|k| signed_by(k, &message, signature)).then_some(claim)
}

/// The exact detached message to sign for a canonical quota anchor.
pub fn quota_anchor_message(record: &[u8]) -> Option<Vec<u8>> {
    if record.len() != QUOTA_ANCHOR_BYTES || &record[..8] != b"SOSOQA01"
        || record[8..24] == [0; 16] || record[24..32] == [0; 8]
        || record[32] > 1 || record[33..40] != [0; 7] {
        return None;
    }
    let mut out = Vec::with_capacity(QUOTA_DOMAIN.len() + QUOTA_ANCHOR_BYTES);
    out.extend_from_slice(QUOTA_DOMAIN);
    out.extend_from_slice(record);
    Some(out)
}

/// Use a separately provisioned quota keyring. Both signatures must be
/// valid under the same hybrid key. Caller supplies the monotonic anchor
/// storage; a valid signature does not establish freshness by itself.
/// The same STACK contract as verify() applies to ML-DSA verification.
pub fn verify_quota_anchor(record: &[u8], signature: &[u8], keys: &[Vec<u8>]) -> bool {
    quota_anchor_message(record).is_some_and(|msg|
        keys.iter().any(|key| signed_by(key, &msg, signature)))
}

/// A secret envelope authorization is not a program or quota signature.
/// The record includes the specific provisioning binding and envelope digest.
pub const SECRET_MANIFEST_BYTES:usize=144;
const SECRET_DOMAIN:&[u8]=b"soso: secret envelope authorization v1\0";

pub fn secret_manifest_message(record:&[u8])->Option<Vec<u8>> {
    if record.len()!=SECRET_MANIFEST_BYTES || &record[..8]!=b"SOSOSM01"
        || record[8..10]!=[1,0] || record[10..16]!=[0;6]
        || record[16..32]==[0;16] || record[32..64]==[0;32]
        || record[64..72]==[0;8] || !matches!(&record[72..76],[1,0,0,0]|[2,0,0,0])
        || record[76..80]!=[0;4] || record[80..112]==[0;32]
        || record[112..144]==[0;32] {
        return None;
    }
    let mut out=Vec::with_capacity(SECRET_DOMAIN.len()+SECRET_MANIFEST_BYTES);
    out.extend_from_slice(SECRET_DOMAIN);
    out.extend_from_slice(record);
    Some(out)
}

/// A dedicated provisioning keyring is mandatory; neither signature alone
/// authorizes a record. The caller must independently enforce freshness.
/// The ML-DSA STACK contract applies here too.
pub fn verify_secret_manifest(record:&[u8],signature:&[u8],keys:&[Vec<u8>])->bool {
    secret_manifest_message(record).is_some_and(|msg|
        keys.iter().any(|key|signed_by(key,&msg,signature)))
}

/// Detached authorization of the exact immutable Primary maintenance
/// profile and its eight custody manifests. Distinct from executable,
/// quota and secret-envelope signatures; both hybrid signatures required.
pub const PRIMARY_MOUNT_POLICY_BYTES:usize=616;
pub fn primary_mount_policy_message(record:&[u8])->Option<Vec<u8>>{
    if record.len()!=PRIMARY_MOUNT_POLICY_BYTES || &record[..8]!=b"SOSOMP01" ||
        record[8..].chunks_exact(32).any(|field|field==[0;32]){
        return None;
    }
    let domain=b"soso: primary mount provisioning policy v1\0";
    let mut msg=Vec::with_capacity(domain.len()+record.len());
    msg.extend_from_slice(domain);msg.extend_from_slice(record);Some(msg)
}
pub fn verify_primary_mount_policy(record:&[u8],signature:&[u8],keys:&[Vec<u8>])->bool{
    primary_mount_policy_message(record).is_some_and(|msg|
        keys.iter().any(|key|signed_by(key,&msg,signature)))
}

/// Public keys in hexadecimal, separated by commas. All of them or none.
pub fn parse_keys(text: &str) -> Option<Vec<Vec<u8>>> {
    text.split(',').filter(|k| !k.is_empty()).map(|k| {
        if k.len() != KEY * 2 || !k.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        (0..KEY).map(|i| u8::from_str_radix(&k[i * 2..i * 2 + 2], 16).ok()).collect()
    }).collect()
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::string::String;
    use ed25519_dalek::Signer as _;
    use ml_dsa::{Keypair, KeyExport, Seed};

    const CAP: u64 = 1 << 5;

    fn pq(seed: u8) -> ml_dsa::SigningKey<MlDsa65> {
        let mut s = Seed::default();
        s.fill(seed);
        ml_dsa::SigningKey::from_seed(&s)
    }
    fn ed(seed: u8) -> ed25519_dalek::SigningKey { ed25519_dalek::SigningKey::from_bytes(&[seed; 32]) }
    fn signature(message: &[u8], ed_seed: u8, pq_seed: u8) -> [u8; SIGNATURE] {
        let mut out = [0; SIGNATURE];
        out[..ED_SIG].copy_from_slice(&ed(ed_seed).sign(message).to_bytes());
        let sig: ml_dsa::Signature<MlDsa65> = signature::Signer::sign(&pq(pq_seed), message);
        out[ED_SIG..].copy_from_slice(sig.encode().as_slice());
        out
    }
    fn sign(body: &[u8], claim: &Claim, ed_seed: u8, pq_seed: u8) -> Vec<u8> {
        attach(body, claim, &signature(&message(body, claim), ed_seed, pq_seed))
    }
    fn public(seed: u8) -> Vec<u8> {
        let mut k = Vec::from(ed(seed).verifying_key().to_bytes());
        k.extend_from_slice(pq(seed).verifying_key().to_bytes().as_slice());
        k
    }
    fn claim() -> Claim { Claim::new("soso-update", CAP, (0, 1, 23)).unwrap() }

    #[test]
    fn either_key_admits_and_a_stranger_does_not() {
        let keys = [public(1), public(2)];
        for seed in [1, 2] {
            let file = sign(b"\x7fELF program", &claim(), seed, seed);
            assert_eq!(verify(&file, &keys), Some(claim()));
            assert_eq!(body(&file), b"\x7fELF program");
        }
        let stranger = sign(b"\x7fELF program", &claim(), 3, 3);
        assert_eq!(verify(&stranger, &keys), None);
        assert_eq!(verify(&stranger, &[]), None);
    }

    #[test]
    fn quota_anchor_has_separate_domain_and_hybrid_verification() {
        let mut record = [0; QUOTA_ANCHOR_BYTES];
        record[..8].copy_from_slice(b"SOSOQA01");
        record[8..24].fill(7);
        record[24..32].copy_from_slice(&2u64.to_le_bytes());
        record[32] = 1;
        record[40..].fill(9);
        let keys = [public(1), public(2)];
        let msg = quota_anchor_message(&record).unwrap();
        let sig = signature(&msg, 1, 1);
        assert!(verify_quota_anchor(&record, &sig, &keys));
        assert!(!verify_quota_anchor(&record, &sig, &[public(3)]));
        assert!(!verify_quota_anchor(&record, &signature(&msg, 1, 2), &keys));
        assert!(!verify_quota_anchor(&record, &signature(&message(&record, &claim()), 1, 1), &keys));
        for offset in [8, 24, 32, 40, 71] {
            let mut changed = record;
            changed[offset] ^= 1;
            assert!(!verify_quota_anchor(&changed, &sig, &keys));
        }
        let mut reserved = record;
        reserved[33] = 1;
        assert!(quota_anchor_message(&reserved).is_none());
        assert!(quota_anchor_message(&record[..71]).is_none());
        assert!(!verify_quota_anchor(&record, &sig[..SIGNATURE-1], &keys));
    }

    #[test]
    fn secret_manifest_requires_both_signatures_and_its_own_domain() {
        let mut r=[0;SECRET_MANIFEST_BYTES];
        r[..8].copy_from_slice(b"SOSOSM01");
        r[8]=1;
        r[16..32].fill(7);
        r[32..64].fill(8);
        r[64]=1;
        r[72]=1;
        r[80..112].fill(9);
        r[112..144].fill(10);
        let keys=[public(1),public(2)];
        let msg=secret_manifest_message(&r).unwrap();
        let sig=signature(&msg,1,1);
        assert!(verify_secret_manifest(&r,&sig,&keys));
        assert!(!verify_secret_manifest(&r,&sig,&[public(3)]));
        assert!(!verify_secret_manifest(&r,&signature(&msg,1,2),&keys));
        assert!(!verify_secret_manifest(&r,&signature(&message(&r,&claim()),1,1),&keys));
        for offset in [16,32,64,72,80,112,143] {
            let mut changed=r;
            changed[offset]^=1;
            assert!(!verify_secret_manifest(&changed,&sig,&keys));
        }
        let mut bad=r;
        bad[10]=1;
        assert!(secret_manifest_message(&bad).is_none());
        assert!(secret_manifest_message(&r[..143]).is_none());
        assert!(!verify_secret_manifest(&r,&sig[..SIGNATURE-1],&keys));
    }

    #[test]
    fn one_algorithm_is_never_enough() {
        for (e, p) in [(1, 3), (3, 1), (1, 2), (2, 1)] {
            assert_eq!(verify(&sign(b"x", &claim(), e, p), &[public(1), public(2)]), None);
        }
    }

    #[test]
    fn no_byte_can_change() {
        let good = sign(b"\x7fELF program", &claim(), 1, 1);
        let keys = [public(1)];
        let body = good.len() - TRAILER;
        // Every byte of what is signed and of Ed25519; a sample of the long rest.
        for i in (0..body + CLAIM + ED_SIG).chain((body + CLAIM + ED_SIG..good.len()).step_by(97)) {
            let mut bad = good.clone();
            bad[i] ^= 1;
            assert_eq!(verify(&bad, &keys), None, "byte {i}");
        }
        assert_eq!(verify(&good[1..], &keys), None);
        assert_eq!(verify(&good[..good.len() - 1], &keys), None);
    }

    #[test]
    fn unsigned_and_short_files_are_left_alone() {
        assert_eq!(split(b""), None);
        assert_eq!(split(&[0; TRAILER]), None);
        assert_eq!(body(b"\x7fELF"), b"\x7fELF");
    }

    #[test]
    fn names_and_keys_are_strict() {
        assert!(Claim::new("", 0, (0, 0, 0)).is_none());
        assert!(Claim::new("a-name-of-17-char", 0, (0, 0, 0)).is_none());
        assert!(Claim::new("Soso", 0, (0, 0, 0)).is_none());
        assert_eq!(parse_keys("").unwrap().len(), 0);
        assert!(parse_keys("zz").is_none());
        assert!(parse_keys(&"g".repeat(KEY * 2)).is_none());
        let hex: String = public(1).iter().map(|b| alloc::format!("{b:02x}")).collect();
        assert_eq!(parse_keys(&hex).unwrap(), [public(1)]);
        assert!(parse_keys(&(hex + ",00")).is_none());
    }

    /// The kernel verifies on a stack of its own (`task/pila.rs`): this is what
    /// it has to hold. Unoptimized, which needs more than the kernel's build.
    #[test]
    fn verification_fits_in_the_stack_the_kernel_gives_it() {
        let file = sign(b"program", &claim(), 1, 1);
        let keys = [public(1)];
        let limit = std::env::var("PILA_KIB").map_or(STACK / 2, |k| k.parse::<usize>().unwrap() * 1024);
        assert!(std::thread::Builder::new().stack_size(limit)
            .spawn(move || verify(&file, &keys).is_some()).unwrap().join().unwrap());
    }
}
