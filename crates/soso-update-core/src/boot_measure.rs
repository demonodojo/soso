//! What the measured shim records about the kernel it is about to start, and
//! the PCR value that results. The shim and whoever seals secrets to the next
//! kernel must compute exactly the same, so both use this.
use sha2::{Digest, Sha256};

/// Free for the operating system; the firmware does not extend it. The shim
/// and the bootloader themselves are in PCR 4, which the firmware extends.
pub const PCR: u32 = 11;
pub const DESCRIPTOR_SIZE: usize = 96;
const MAGIC: &[u8; 8] = b"SOSOBM01";

/// Names the exact bytes of the kernel and of the bootloader configuration.
/// A missing configuration is not the same as an empty one.
pub fn describe(kernel: &[u8], config: Option<&[u8]>) -> [u8; DESCRIPTOR_SIZE] {
    let mut out = [0; DESCRIPTOR_SIZE];
    out[..8].copy_from_slice(MAGIC);
    out[8..16].copy_from_slice(&(kernel.len() as u64).to_le_bytes());
    out[16..48].copy_from_slice(&Sha256::digest(kernel));
    if let Some(config) = config {
        out[48] = 1;
        out[56..64].copy_from_slice(&(config.len() as u64).to_le_bytes());
        out[64..].copy_from_slice(&Sha256::digest(config));
    }
    out
}

/// What the TPM extends: the hash of the descriptor.
pub fn measurement(descriptor: &[u8; DESCRIPTOR_SIZE]) -> [u8; 32] {
    Sha256::digest(descriptor).into()
}

/// Value of [`PCR`] right after this one measurement in a fresh boot.
pub fn pcr_value(measurement: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([0u8; 32]);
    h.update(measurement);
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_input_changes_the_measurement() {
        let all = [
            describe(b"kernel", None),
            describe(b"kernel", Some(b"")),
            describe(b"kernel", Some(b"{}")),
            describe(b"kernel{}", None),
            describe(b"", Some(b"kernel")),
            describe(b"{}", Some(b"kernel")),
        ];
        for (i, a) in all.iter().enumerate() {
            assert_eq!(&a[..8], MAGIC);
            for b in &all[..i] {
                assert_ne!(measurement(a), measurement(b));
                assert_ne!(pcr_value(&measurement(a)), pcr_value(&measurement(b)));
            }
        }
        assert_eq!(all[0], describe(b"kernel", None));
    }
}
