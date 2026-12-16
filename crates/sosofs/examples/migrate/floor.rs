//! Compatibility gate and explicit offline floor publication for GPT images.
//! The operator must independently certify the frontier kernel and shim.
//! Only explicit publication writes the preallocated record; certification
//! is external and cannot be inferred from its version number.
use super::{gpt, Result};
use espfat_core::{FatError, Sectores, Volumen, SECTOR};
use soso_update_core::semver::meets_floor;
use soso_update_core::txn::bootrec::{BootRecord, Decision, BOOTREC_SIZE};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::fs::File;

struct Esp<'a, R> { disk: &'a mut R, base: u64, len: u64 }
impl<R: Read + Seek> Sectores for Esp<'_, R> {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> std::result::Result<(), FatError> {
        let off = lba.checked_mul(SECTOR as u64).ok_or(FatError::Io)?;
        if buf.len() % SECTOR != 0 || off.checked_add(buf.len() as u64).is_none_or(|end| end > self.len) {
            return Err(FatError::Io);
        }
        let absolute = self.base.checked_add(off).ok_or(FatError::Io)?;
        self.disk.seek(SeekFrom::Start(absolute))
            .and_then(|_| self.disk.read_exact(buf)).map_err(|_| FatError::Io)
    }
    fn escribir(&mut self, _: u64, _: &[u8]) -> std::result::Result<(), FatError> {
        Err(FatError::Io)
    }
}

fn check_record(raw: &[u8], required: &str) -> Result<()> {
    let rec = BootRecord::pick(raw).map_err(|e| format!("invalid ESP boot record: {e:?}"))?;
    if !matches!(rec.decision, Decision::Idle | Decision::Confirmado | Decision::Revertido)
        || rec.seq == u64::MAX
        || !rec.version_minima.as_deref().is_some_and(|floor| meets_floor(floor, required))
        || !rec.permite_version(rec.version_efectiva())
    {
        return Err("ESP requires a stable release and a persistent compatible floor".into());
    }
    Ok(())
}

fn read_record<R: Read + Seek>(disk: &mut R, bytes: u64) -> Result<(u64, Vec<u8>)> {
    let (base, len) = gpt::esp_bounds(disk, bytes)?;
    let mut volume = Volumen::abrir(Esp { disk, base, len }).map_err(|e| format!("ESP: {e:?}"))?;
    if u64::from(volume.params().total_sectors) > len / SECTOR as u64 {
        return Err("FAT geometry exceeds the ESP partition".into());
    }
    let slot = volume.localizar(b"SOSOTXN ", b"BIN", BOOTREC_SIZE)
        .map_err(|e| format!("ESP SOSOTXN.BIN: {e:?}"))?;
    let off = slot.data_lba.checked_mul(SECTOR as u64).ok_or("ESP slot offset overflow")?;
    if off.checked_add(BOOTREC_SIZE as u64).is_none_or(|end| end > u64::from(volume.params().total_sectors) * SECTOR as u64) {
        return Err("ESP record exceeds FAT volume".into());
    }
    let mut raw = vec![0u8; BOOTREC_SIZE];
    volume.dispositivo().leer(slot.data_lba, &mut raw)
        .map_err(|e| format!("ESP record read: {e:?}"))?;
    Ok((base.checked_add(off).ok_or("ESP record offset overflow")?, raw))
}

pub(super) fn check_esp<R: Read + Seek>(disk: &mut R, bytes: u64, required: &str) -> Result<()> {
    let (_, raw) = read_record(disk, bytes)?;
    check_record(&raw, required)
}

/// The caller owns an exclusive regular-image lock and has checked the v11
/// root release. Never initialize an empty ESP or rewrite FAT allocation.
#[cfg(unix)]
pub(super) fn publish_esp(disk: &mut File, bytes: u64, running: &str, required: &str) -> Result<()> {
    let (base, raw) = read_record(disk, bytes)?;
    let current = BootRecord::pick(&raw).map_err(|e| format!("invalid ESP boot record: {e:?}"))?;
    let next = current.preparar_suelo(running, required).map_err(|e| format!("floor publication refused: {e:?}"))?;
    if next != current {
        let payload = next.format().map_err(|e| format!("invalid next record: {e:?}"))?;
        let offset = next.ranura() * soso_update_core::record::SLOT_SIZE;
        BootRecord::validar_publicacion(&raw, offset, &payload).map_err(|e| format!("unsafe publication: {e:?}"))?;
        disk.seek(SeekFrom::Start(base.checked_add(offset as u64).ok_or("slot offset overflow")?))
            .and_then(|_| disk.write_all(&payload)).map_err(|e| format!("ESP publication: {e}"))?;
    }
    disk.sync_all().map_err(|e| format!("ESP flush: {e}"))?;
    let (_, after) = read_record(disk, bytes)?;
    if BootRecord::pick(&after).ok().as_ref() != Some(&next) {
        return Err("ESP readback did not confirm the requested floor".into());
    }
    check_record(&after, required)
}

#[cfg(test)]
mod tests {
    use super::*;
    use soso_update_core::txn::TxnId;
    fn record(decision: Decision, floor: Option<&str>) -> Vec<u8> {
        let mut rec = BootRecord::nuevo(decision, TxnId::from_manifest(b"test"), "0.6.0", "0.5.0", 1);
        if let Some(floor) = floor { rec.elevar_suelo(floor).unwrap(); }
        let mut raw = vec![0; BOOTREC_SIZE];
        let bytes = rec.format().unwrap();
        let offset = rec.ranura() * bytes.len();
        raw[offset..offset+bytes.len()].copy_from_slice(&bytes);
        raw
    }
    fn fat_fixture() -> (Vec<u8>, usize, usize) {
        let (mut disk, base) = gpt::fixture_with_esp();
        // Small synthetic FAT16 volume: reserved=1, FAT=4, root=1,
        // one sector per cluster. Clusters 2..9 store SOSOTXN.BIN.
        let bpb = &mut disk[base..base+SECTOR];
        bpb[11..13].copy_from_slice(&512u16.to_le_bytes());
        bpb[13] = 1;
        bpb[14..16].copy_from_slice(&1u16.to_le_bytes());
        bpb[16] = 1;
        bpb[17..19].copy_from_slice(&16u16.to_le_bytes());
        bpb[19..21].copy_from_slice(&960u16.to_le_bytes());
        bpb[22..24].copy_from_slice(&4u16.to_le_bytes());
        bpb[510..512].copy_from_slice(&[0x55, 0xaa]);
        for cluster in 2u16..=9 {
            let at = base + SECTOR + usize::from(cluster) * 2;
            let next = if cluster == 9 { 0xffff } else { cluster + 1 };
            disk[at..at+2].copy_from_slice(&next.to_le_bytes());
        }
        let root = base + 5*SECTOR;
        disk[root..root+11].copy_from_slice(b"SOSOTXN BIN");
        disk[root+11] = 0x20;
        disk[root+26..root+28].copy_from_slice(&2u16.to_le_bytes());
        disk[root+28..root+32].copy_from_slice(&(BOOTREC_SIZE as u32).to_le_bytes());
        let start = base + 6*SECTOR;
        (disk, base, start)
    }

    #[test]
    fn esp_gate_reads_contiguous_record_without_mutation() {
        use std::io::Cursor;
        let (mut disk, base, start) = fat_fixture();
        let len = disk.len() as u64;
        assert!(check_esp(&mut Cursor::new(&disk), len, "0.5.0").is_err());
        disk[start..start+BOOTREC_SIZE].copy_from_slice(&record(Decision::Confirmado, Some("0.5.0")));
        let before = disk.clone();
        let mut reader = Cursor::new(disk);
        assert!(check_esp(&mut reader, len, "0.5.0").is_ok());
        assert!(check_esp(&mut reader, len, "0.6.0").is_err());
        assert_eq!(reader.into_inner(), before);
        let mut bad = before;
        bad[base+19..base+21].copy_from_slice(&961u16.to_le_bytes());
        assert!(check_esp(&mut Cursor::new(bad), len, "0.5.0").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn offline_publication_is_monotonic_and_changes_only_one_slot() {
        use std::fs::OpenOptions;
        let (mut disk, _, start) = fat_fixture();
        let len = disk.len() as u64;
        disk[start..start+BOOTREC_SIZE].copy_from_slice(&record(Decision::Confirmado, None));
        let path = std::env::temp_dir().join(format!("sosofs-floor-publish-{}.img", std::process::id()));
        let mut f = OpenOptions::new().read(true).write(true).create_new(true).open(&path).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); } }
        let _cleanup = Cleanup(path.clone());
        f.write_all(&disk).unwrap();
        f.sync_all().unwrap();
        f.try_lock().unwrap();
        assert!(publish_esp(&mut f, len, "0.5.0", "0.5.0").is_err());
        assert!(publish_esp(&mut f, len, "0.6.0", "0.7.0").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), disk);
        publish_esp(&mut f, len, "0.6.0", "0.5.0").unwrap();
        let after = std::fs::read(&path).unwrap();
        let slot = start + 2*soso_update_core::record::SLOT_SIZE;
        assert_eq!(&after[..slot], &disk[..slot]);
        assert_eq!(&after[slot+soso_update_core::record::SLOT_SIZE..],
            &disk[slot+soso_update_core::record::SLOT_SIZE..]);
        assert!(check_esp(&mut f, len, "0.5.0").is_ok());
        publish_esp(&mut f, len, "0.6.0", "0.5.0").unwrap();
        assert!(publish_esp(&mut f, len, "0.6.0", "0.4.0").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), after);
    }

    #[test]
    fn rejects_missing_low_or_pending_floor() {
        assert!(check_record(&record(Decision::Confirmado, None), "0.5.0").is_err());
        assert!(check_record(&record(Decision::Confirmado, Some("0.4.0")), "0.5.0").is_err());
        assert!(check_record(&record(Decision::Armado, Some("0.5.0")), "0.5.0").is_err());
        assert!(check_record(&record(Decision::Confirmado, Some("0.5.0")), "0.5.0").is_ok());
        assert!(check_record(&record(Decision::Confirmado, Some("0.5.0")), "0.5.0-rc").is_err());
    }
}
