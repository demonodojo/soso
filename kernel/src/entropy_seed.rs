//! Admission boundary for an experimental boot-time entropy source.
use crate::entropy_drbg::{Drbg, SEED_LEN};

pub(crate) fn from_source(mut read: impl FnMut(&mut [u8]) -> Result<(), ()>) -> Option<Drbg> {
    let mut seed = [0u8; SEED_LEN];
    let result = if read(&mut seed).is_ok() { Drbg::new(&seed) } else { None };
    for byte in &mut seed { unsafe { core::ptr::write_volatile(byte, 0); } }
    result
}

pub(crate) fn reseed_from_source(drbg: &mut Drbg, mut read: impl FnMut(&mut [u8]) -> Result<(), ()>) -> Result<(), ()> {
    let mut seed = [0u8; SEED_LEN];
    let result = if read(&mut seed).is_ok() { drbg.reseed(&seed) } else { Err(()) };
    for byte in &mut seed { unsafe { core::ptr::write_volatile(byte, 0); } }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_failed_partial_and_trivial_seeds() {
        assert!(from_source(|out| { out[..8].fill(42); Err(()) }).is_none());
        assert!(from_source(|_| Ok(())).is_none());
        assert!(from_source(|out| { out.fill(0xff); Ok(()) }).is_none());
        assert!(from_source(|out| { for (i, b) in out.iter_mut().enumerate() { *b = i as u8; } Ok(()) }).is_some());
    }

    #[test]
    fn reseed_rejects_source_errors_and_accepts_fresh_material() {
        let mut d = from_source(|out| { for (i, b) in out.iter_mut().enumerate() { *b = i as u8; } Ok(()) }).unwrap();
        assert!(reseed_from_source(&mut d, |out| { out[..8].fill(42); Err(()) }).is_err());
        assert!(reseed_from_source(&mut d, |out| { out.fill(0); Ok(()) }).is_err());
        assert!(reseed_from_source(&mut d, |out| { for (i, b) in out.iter_mut().enumerate() { *b = (i + 48) as u8; } Ok(()) }).is_ok());
    }
}
