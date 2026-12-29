//! Conservative interpretation of NVMe Identify Controller and Namespace.
//! AWUPF/NAWUPF are zero-based logical-block counts, not byte sizes.
//! Reported atomicity is necessary evidence, not hardware accreditation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtomicEvidence {
    pub lba_bytes: u64,
    pub namespace_lbas: u64,
    pub power_fail_lbas: u64,
    pub boundary_lbas: u64,
    pub boundary_offset: u64,
}
impl AtomicEvidence {
    pub fn from_identify(ctrl: &[u8;4096], ns: &[u8;4096]) -> Option<Self> {
        let u16at = |b: &[u8], n: usize| u16::from_le_bytes([b[n], b[n+1]]) as u64;
        let flbas = ns[26];
        // Reject extended LBA format indices, protection information,
        // metadata and shared namespaces in this initial writer.
        if flbas & 0x70 != 0 || ns[29] & 7 != 0 || ns[30] & 1 != 0 { return None; }
        let fmt = (flbas & 15) as usize;
        if fmt > ns[25] as usize { return None; }
        let off = 128+fmt*4;
        if u16at(ns,off) != 0 { return None; }
        let lba_bytes = 1u64.checked_shl(ns[off+2] as u32)?;
        if !matches!(lba_bytes,512|4096) { return None; }
        let namespace_lbas = u64::from_le_bytes(ns[..8].try_into().ok()?);
        if namespace_lbas == 0 { return None; }
        let awupf = u16at(ctrl,528);
        let namespace_specific = ns[24] & 2 != 0;
        let nawupf = u16at(ns,36);
        let (power_fail_lbas,boundary_lbas,boundary_offset) = if namespace_specific {
            (if nawupf == 0 { awupf+1 } else { nawupf+1 },u16at(ns,44),u16at(ns,42))
        } else {
            // Unexpected namespace boundary fields are not ignored.
            if u16at(ns,40) != 0 || u16at(ns,42) != 0 || u16at(ns,44) != 0 { return None; }
            (awupf+1,0,0)
        };
        // Offset boundary support deliberately deferred.
        if boundary_offset != 0 { return None; }
        Some(Self { lba_bytes,namespace_lbas,power_fail_lbas,boundary_lbas,boundary_offset })
    }

    /// Suficiente para `record::write_slot_ordered`: cada ranura se publica con
    /// un solo bloque lógico, que NVMe nunca parte (AWUPF cuenta desde cero).
    /// Sólo quedan por comprobar la alineación y los límites del namespace.
    pub fn permits_ordered_file(&self, first_byte: u64) -> bool {
        first_byte % 4096 == 0 && matches!(self.lba_bytes,512|4096)
            && self.power_fail_lbas >= 1
            && first_byte.checked_add(4*4096)
                .is_some_and(|end| end/self.lba_bytes <= self.namespace_lbas)
    }

    /// Geometry/evidence check for a page-aligned region whose publication
    /// points each occupy exactly one native logical sector. Unlike
    /// permits_decision_file, this does not require atomic 4 KiB writes.
    /// Necessary evidence only: the transport must also enforce exclusive
    /// access, durable ordering, and independent failure regions.
    pub fn permits_ordered_region(&self, first_byte: u64, bytes: u64) -> bool {
        matches!(self.lba_bytes, 512 | 4096)
            && self.power_fail_lbas >= 1
            && self.boundary_offset == 0
            && first_byte % 4096 == 0
            && bytes != 0 && bytes % 4096 == 0
            && first_byte.checked_add(bytes)
                .is_some_and(|end| end / self.lba_bytes <= self.namespace_lbas)
    }

    /// Check every page in the four-slot file, not just its start. Refuse
    /// any page crossing a power-fail boundary or namespace end.
    pub fn permits_decision_file(&self, first_byte: u64) -> bool {
        if first_byte % 4096 != 0 || !matches!(self.lba_bytes,512|4096)
            || self.boundary_offset != 0 { return false; }
        let count = 4096/self.lba_bytes;
        if self.power_fail_lbas < count { return false; }
        let first = first_byte/self.lba_bytes;
        for i in 0..4 {
            let Some(start) = first.checked_add(i*count) else { return false; };
            let Some(end) = start.checked_add(count) else { return false; };
            if end > self.namespace_lbas { return false; }
            if self.boundary_lbas != 0 && start/self.boundary_lbas != (end-1)/self.boundary_lbas {
                return false;
            }
        }
        true
    }
}
/// Stable Identify fingerprint for independently provisioned offline
/// storage. Capacity and LBA format are checked by AtomicEvidence and
/// the mount profile separately; they are not substitute identifiers.
/// Identify is not attestation: the caller must establish trust in the
/// physical controller/namespace and pin the expected digest out of band.
/// Refuse devices without an unambiguous reported NGUID or EUI-64.
/// No serial-only fallback and no inference from a filesystem header.
pub fn namespace_fingerprint(ctrl:&[u8;4096],ns:&[u8;4096],nsid:u32)->Option<[u8;32]>{
    use sha2::{Digest,Sha256};
    let serial=&ctrl[4..24];
    let model=&ctrl[24..64];
    let nguid=&ns[104..120];
    let eui=&ns[120..128];
    let absent=|id:&[u8]|id.iter().all(|&b|b==0) || id.iter().all(|&b|b==0xff);
    if nsid==0 || nsid==u32::MAX ||
        serial.iter().all(|&b|b==0 || b==b' ') ||
        model.iter().all(|&b|b==0 || b==b' ') ||
        (absent(nguid) && absent(eui)){
        return None;
    }
    let mut h=Sha256::new();
    h.update(b"soso provisioned NVMe namespace identify v1\0");
    h.update(&ctrl[..4]);h.update(serial);h.update(model);
    h.update(&ctrl[73..76]);h.update(nsid.to_le_bytes());
    // Include both fields exactly; adding/removing/changing an ID
    // requires explicit re-provisioning, even if the other stays valid.
    h.update(nguid);h.update(eui);
    Some(h.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture()->([u8;4096],[u8;4096]) {
        let mut c=[0;4096];let mut n=[0;4096];
        c[528..530].copy_from_slice(&7u16.to_le_bytes());
        n[..8].copy_from_slice(&1024u64.to_le_bytes());
        n[130]=9;
        (c,n)
    }
    #[test]
    fn namespace_identity_requires_stable_identifier_and_binds_controller(){
        let (mut c,mut n)=fixture();
        c[4..24].fill(b'S');c[24..64].fill(b'M');
        assert!(namespace_fingerprint(&c,&n,1).is_none());
        n[104..120].fill(0xff);
        assert!(namespace_fingerprint(&c,&n,1).is_none());
        n[104..120].fill(5);
        let id=namespace_fingerprint(&c,&n,1).unwrap();
        assert_ne!(id,namespace_fingerprint(&c,&n,2).unwrap());
        assert!(namespace_fingerprint(&c,&n,0).is_none());
        c[4]^=1;assert_ne!(id,namespace_fingerprint(&c,&n,1).unwrap());c[4]^=1;
        n[104]^=1;assert_ne!(id,namespace_fingerprint(&c,&n,1).unwrap());n[104]^=1;
        n[120]=7;assert_ne!(id,namespace_fingerprint(&c,&n,1).unwrap());n[120]=0;
        // Capacity is deliberately independent of the physical identity.
        n[..8].copy_from_slice(&2048u64.to_le_bytes());
        assert_eq!(id,namespace_fingerprint(&c,&n,1).unwrap());
        n[104..120].fill(0);n[120]=7;
        assert!(namespace_fingerprint(&c,&n,1).is_some());
        c[4..24].fill(b' ');
        assert!(namespace_fingerprint(&c,&n,1).is_none());
    }
    #[test]
    fn checks_atomic_count_and_every_boundary() {
        let (mut c,mut n)=fixture();
        assert!(AtomicEvidence::from_identify(&c,&n).unwrap().permits_decision_file(4096));
        c[528]=0;
        assert!(!AtomicEvidence::from_identify(&c,&n).unwrap().permits_decision_file(4096));
        n[24]=2;n[36]=7;n[44]=12;
        assert!(!AtomicEvidence::from_identify(&c,&n).unwrap().permits_decision_file(4096));
        n[44]=8;
        assert!(AtomicEvidence::from_identify(&c,&n).unwrap().permits_decision_file(4096));
        assert!(!AtomicEvidence::from_identify(&c,&n).unwrap().permits_decision_file(1020*512));
        n[42]=1;
        assert!(AtomicEvidence::from_identify(&c,&n).is_none());
    }
    #[test]
    fn ordered_file_needs_one_block_alignment_and_room() {
        let (mut c,n)=fixture();
        c[528]=0;
        let e=AtomicEvidence::from_identify(&c,&n).unwrap();
        assert!(!e.permits_decision_file(4096));
        assert!(e.permits_ordered_file(4096));
        assert!(!e.permits_ordered_file(512));
        assert!(e.permits_ordered_file(1024*512-4*4096));
        assert!(!e.permits_ordered_file(1024*512-3*4096));
    }
    #[test]
    fn native_4kn_checks_all_four_slots_and_reserved_formats() {
        let (mut c,mut n)=fixture();
        c[528]=0; // one logical block
        n[130]=12;
        n[..8].copy_from_slice(&8u64.to_le_bytes());
        let evidence=AtomicEvidence::from_identify(&c,&n).unwrap();
        assert_eq!(evidence.lba_bytes,4096);
        assert!(evidence.permits_decision_file(4*4096));
        assert!(!evidence.permits_decision_file(5*4096));
        assert!(!evidence.permits_decision_file(512));
        n[26]=0x20;
        assert!(AtomicEvidence::from_identify(&c,&n).is_none());
        n[26]=0;n[29]=1;
        assert!(AtomicEvidence::from_identify(&c,&n).is_none());
    }
    #[test]
    fn ordered_region_checks_alignment_capacity_and_native_atomicity() {
        let (mut c, mut n) = fixture();
        c[528] = 0;
        n[..8].copy_from_slice(&8192u64.to_le_bytes());
        let mut e = AtomicEvidence::from_identify(&c, &n).unwrap();
        assert_eq!(e.power_fail_lbas, 1);
        assert!(e.permits_ordered_region(4096, 515 * 4096));
        assert!(!e.permits_decision_file(4096));
        assert!(!e.permits_ordered_region(512, 515 * 4096));
        assert!(!e.permits_ordered_region(4096, 515 * 4096 + 512));
        assert!(!e.permits_ordered_region(4096, 0));
        assert!(!e.permits_ordered_region(u64::MAX - 4095, 4096));
        assert!(!e.permits_ordered_region(4096, 8192 * 512));
        e.power_fail_lbas = 0;
        assert!(!e.permits_ordered_region(4096, 515 * 4096));
        n[130] = 12;
        let e = AtomicEvidence::from_identify(&c, &n).unwrap();
        assert!(e.permits_ordered_region(4096, 515 * 4096));
    }

    #[test]
    fn rejects_metadata_and_shared_namespaces() {
        let (c,mut n)=fixture();
        n[30]=1;
        assert!(AtomicEvidence::from_identify(&c,&n).is_none());
        n[30]=0;n[128]=8;
        assert!(AtomicEvidence::from_identify(&c,&n).is_none());
    }
}
