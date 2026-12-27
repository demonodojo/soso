//! HMAC_DRBG using SHA-256 (SP 800-90A Rev.1 update/instantiate/generate).
//! Only used by the experimental trusted-hypervisor entropy backend.
//! There is no deterministic fallback and no public seed injection API.
use hmac::{Hmac, Mac};
use sha2::Sha256;

pub(crate) const SEED_LEN: usize = 48;
const MAX_REQUEST: usize = 65_536;
// Deliberately stricter than the standard's 2^48 request limit.
// No reseeding path yet: refuse more output rather than exceed it.
const MAX_REQUESTS: u64 = 1 << 20;
type H = Hmac<Sha256>;

pub(crate) struct Drbg {
    key: [u8; 32],
    value: [u8; 32],
    requests: u64,
}

fn mac(key: &[u8; 32], chunks: &[&[u8]]) -> [u8; 32] {
    let mut h = H::new_from_slice(key).expect("fixed HMAC key size");
    for data in chunks { h.update(data); }
    h.finalize().into_bytes().into()
}

impl Drbg {
    /// Caller supplies 256 bits entropy + 128-bit nonce from trusted source.
    /// Reject trivial device failure patterns, not a statistical health test.
    pub(crate) fn new(seed: &[u8; SEED_LEN]) -> Option<Self> {
        if seed.iter().all(|&b| b == seed[0]) { return None; }
        let mut s = Self { key: [0; 32], value: [1; 32], requests: 0 };
        s.update(seed);
        Some(s)
    }
    fn update(&mut self, data: &[u8]) {
        self.key = mac(&self.key, &[&self.value, &[0], data]);
        self.value = mac(&self.key, &[&self.value]);
        if !data.is_empty() {
            self.key = mac(&self.key, &[&self.value, &[1], data]);
            self.value = mac(&self.key, &[&self.value]);
        }
    }
    /// Apply a fresh seed supplied by a separately validated entropy source.
    /// On rejection, preserve both state and the previous request limit.
    pub(crate) fn reseed(&mut self, seed: &[u8; SEED_LEN]) -> Result<(), ()> {
        if seed.iter().all(|&b| b == seed[0]) { return Err(()); }
        self.update(seed);
        self.requests = 0;
        Ok(())
    }
    pub(crate) fn generate(&mut self, dst: &mut [u8]) -> Result<(), ()> {
        if dst.is_empty() { return Ok(()); }
        if dst.len() > MAX_REQUEST || self.requests >= MAX_REQUESTS { return Err(()); }
        for chunk in dst.chunks_mut(32) {
            self.value = mac(&self.key, &[&self.value]);
            chunk.copy_from_slice(&self.value[..chunk.len()]);
        }
        self.update(&[]);
        self.requests += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn seed() -> [u8; SEED_LEN] { core::array::from_fn(|i| i as u8) }
    #[test]
    fn independent_reference_vector_two_requests() {
        // Cross-checked with Python stdlib hmac/hashlib and SP800-90A update.
        let mut d = Drbg::new(&seed()).unwrap();
        let mut out = [0; 64];
        for expected in [
            "0ffb80875a3e9022a4941a3fa1b0d3611df14e1cf651a73ce9229b9f3ad56887680428845710288ea4391ca6f21df8cd88b7b27a8dfc16559540739759480c16",
            "cac8490ba9b23ffc16f14f9b05d42adbabc2f9b96b2abe2561240450cdd38b52b99c232018196a00059115679eebe7a008d1b17782e91af7357cfeda72415fe4",
        ] {
            d.generate(&mut out).unwrap();
            let hex = out.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join("");
            assert_eq!(hex, expected);
        }
    }
    #[test]
    fn refuses_bad_seed_request_and_exhaustion() {
        assert!(Drbg::new(&[0; SEED_LEN]).is_none());
        assert!(Drbg::new(&[0xff; SEED_LEN]).is_none());
        let mut d = Drbg::new(&seed()).unwrap();
        assert!(d.generate(&mut vec![0; MAX_REQUEST + 1]).is_err());
        assert_eq!(d.requests, 0);
        d.requests = MAX_REQUESTS;
        let mut dst = [0x55; 32];
        assert!(d.generate(&mut dst).is_err());
        assert_eq!(dst, [0x55; 32]);
    }
    #[test]
    fn reseed_resets_limit_only_after_valid_seed() {
        let mut d = Drbg::new(&seed()).unwrap();
        d.requests = MAX_REQUESTS;
        assert!(d.reseed(&[0; SEED_LEN]).is_err());
        assert_eq!(d.requests, MAX_REQUESTS);
        let next = core::array::from_fn(|i| (i + SEED_LEN) as u8);
        d.reseed(&next).unwrap();
        assert_eq!(d.requests, 0);
        let mut bytes = [0; 32];
        d.generate(&mut bytes).unwrap();
        let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join("");
        assert_eq!(hex, "0cbf5aa4b86d4f228f8fce2ab033a70c2414f78daa4e9b993ed13f4fd8ec0188");
    }
}
