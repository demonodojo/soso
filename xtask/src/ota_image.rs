//! Offline test-image preparation only. Never opens a device for writes,
//! never replaces the source image, never certifies old boot binaries.
use block_dev::{Block, BlockDevice, BlockError, BLOCK_SIZE};
use espfat_core::{FatError, Sectores, Volumen};
use soso_update_core::txn::bootrec::{BootRecord, BootLayout, expand_legacy_offline};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Part { first: u64, sectors: u64, guid: gptdisk::Guid }

fn at(file: &mut File, offset: u64, data: &mut [u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset)).and_then(|_| file.read_exact(data))
        .map_err(|e| e.to_string())
}

fn table(file: &mut File, sectors: u64, lba: u64) -> Result<(gptdisk::Header, Vec<u8>), String> {
    let mut raw = [0; 512];
    at(file, lba.checked_mul(512).ok_or("GPT offset overflow")?, &mut raw)?;
    let hdr = gptdisk::validate_header(&raw, sectors, lba).map_err(|e| e.to_string())?;
    if hdr.num_entries > 512 || hdr.entry_size > 4096 { return Err("GPT too large".into()); }
    let mut entries = vec![0; hdr.entries_bytes()];
    at(file, hdr.entries_lba.checked_mul(512).ok_or("GPT entries overflow")?, &mut entries)?;
    gptdisk::validate_entries(&raw, &hdr, &entries).map_err(|e| e.to_string())?;
    Ok((hdr, entries))
}

fn geometry(file: &mut File) -> Result<(Part, Part), String> {
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    if len % 512 != 0 || len < 68*512 { return Err("invalid disk length".into()); }
    let sectors = len/512;
    let (a, entries) = table(file, sectors, 1)?;
    let (b, backup) = table(file, sectors, sectors-1)?;
    gptdisk::validate_mirror(&a, &entries, &b, &backup).map_err(|e| e.to_string())?;
    let part = |index, kind: &str| -> Result<Part, String> {
        let e = gptdisk::entry(&entries, &a, index).ok_or("missing partition")?;
        if !gptdisk::entry_used(e) || Some(gptdisk::entry_type(e)) != gptdisk::Guid::parse(kind) {
            return Err("unexpected partition type".into());
        }
        let first = gptdisk::entry_first_lba(e);
        let sectors = gptdisk::entry_last_lba(e).checked_sub(first)
            .and_then(|n| n.checked_add(1)).ok_or("partition length overflow")?;
        Ok(Part { first, sectors, guid: gptdisk::entry_unique(e) })
    };
    Ok((part(0, "C12A7328-F81F-11D2-BA4B-00A0C93EC93B")?,
        part(1, "0FC63DAF-8483-4772-8E79-3D69D8477DE4")?))
}

struct Esp<'a> { file: &'a mut File, part: Part }
impl Esp<'_> {
    fn offset(&self, lba: u64, len: usize) -> Result<u64, FatError> {
        if len != 512 { return Err(FatError::Io); }
        gptdisk::checked_partition_lba(self.part.first, self.part.sectors, lba, 1)
            .and_then(|n| n.checked_mul(512)).ok_or(FatError::Io)
    }
}
impl Sectores for Esp<'_> {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
        let offset = self.offset(lba, buf.len())?;
        at(self.file, offset, buf).map_err(|_| FatError::Io)
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), FatError> {
        let offset = self.offset(lba, buf.len())?;
        self.file.seek(SeekFrom::Start(offset)).and_then(|_| self.file.write_all(buf))
            .map_err(|_| FatError::Io)
    }
}

struct Root<'a> { file: &'a mut File, part: Part }
impl BlockDevice for Root<'_> {
    fn block_count(&self) -> u64 { self.part.sectors / 8 }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> {
        let offset = b.checked_mul(8)
            .and_then(|lba| gptdisk::checked_partition_lba(self.part.first, self.part.sectors, lba, 8))
            .and_then(|lba| lba.checked_mul(512)).ok_or(BlockError::OutOfRange)?;
        at(self.file, offset, out).map_err(|_| BlockError::Io)
    }
    fn write_block(&mut self, _: u64, _: &Block) -> Result<(), BlockError> { Err(BlockError::Io) }
    fn flush(&mut self) -> Result<(), BlockError> { Err(BlockError::Io) }
}

fn root_release(file: &mut File, part: Part) -> Result<String, String> {
    use sosofs::permissions::{AuthorizationError, Identity};
    if part.first % 8 != 0 || part.sectors % 8 != 0 || BLOCK_SIZE != 4096 {
        return Err("root is not 4 KiB aligned".into());
    }
    let mut fs = sosofs::migration::OfflineV12::open(Root { file, part },
        sosofs::migration::OFFLINE_LIMIT).map_err(|e| format!("v12 root: {e:?}"))?;
    let report = fs.verify_integrity(sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e| format!("v12 integrity: {e:?}"))?;
    if report.unreferenced_blocks != 0 { return Err("root has unreferenced blocks".into()); }
    let mut view = fs.authorized(Identity { uid: 0, gid: 0, groups: &[] }, 0o077);
    // Initial migration scope: no retained/pending operation directories.
    // Do not infer quiescence from a closed EFI record alone.
    match view.list("/var/lib/soso-update") {
        Ok(entries) if entries.is_empty() => {},
        Err(AuthorizationError::Filesystem(sosofs::FsError::NotFound)) => {},
        _ => return Err("OTA journal or retained point present; migration not supported".into()),
    }
    let bytes = view.read("/etc/soso-release").map_err(|e| format!("release: {e:?}"))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "invalid release text")?;
    let mut versions = text.lines().filter_map(|line| line.strip_prefix("version="));
    let version = versions.next().filter(|s| !s.is_empty()).ok_or("missing release")?;
    if versions.next().is_some() { return Err("ambiguous release".into()); }
    Ok(version.to_owned())
}

fn read_slot(vol: &mut Volumen<Esp<'_>>, part: Part, name: &[u8;8], ext: &[u8;3],
             size: usize) -> Result<Vec<u8>, String> {
    let slot = vol.certificar_exclusivo(name, ext, size, part.sectors)
        .map_err(|e| format!("ESP certificate: {e:?}"))?;
    let mut bytes = vec![0; size];
    for (i, sector) in bytes.chunks_mut(512).enumerate() {
        vol.dispositivo().leer(slot.data_lba + i as u64, sector)
            .map_err(|e| format!("ESP read: {e:?}"))?;
    }
    Ok(bytes)
}

fn idle_text(raw: &[u8], magic: &str, required: Option<&str>) -> bool {
    let Ok(s) = std::str::from_utf8(raw) else { return false; };
    let trimmed = s.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.is_empty() { return true; }
    let mut lines = trimmed.lines().map(str::trim).filter(|s| !s.is_empty());
    if lines.next() != Some(magic) { return false; }
    match required {
        None => lines.next().is_none(),
        Some(line) => lines.next() == Some(line) && lines.next().is_none(),
    }
}

fn prepare(file: &mut File) -> Result<Part, String> {
    use soso_update_core::{BootMode, Identidad};
    let (esp, root) = geometry(file)?;
    let release = root_release(file, root)?;
    let mut vol = Volumen::abrir(Esp { file, part: esp }).map_err(|e| format!("{e:?}"))?;
    let mode = read_slot(&mut vol, esp, b"SOSOMODE", b"TXT", soso_update_core::UPD_MODE_SIZE)?;
    if !matches!(soso_update_core::resolver_identidad(Some(&mode), &esp.guid.to_string()),
        Identidad::Explicita(r) if r.modo == BootMode::Installed) {
        return Err("missing installed ESP identity".into());
    }
    let resize = read_slot(&mut vol, esp, b"SOSORES ", b"TXT", 4096)?;
    let resize_head: &[u8;512] = resize[..512].try_into().map_err(|_| "resize size")?;
    if soso_resize_core::Journal::decode(resize_head).ok() != Some(soso_resize_core::Journal::idle()) {
        return Err("resize journal not idle".into());
    }
    let mailbox = read_slot(&mut vol, esp, b"SOSOUPD ", b"TXT", soso_update_core::UPD_MAILBOX_SIZE)?;
    let meta = read_slot(&mut vol, esp, b"SOSOKRN ", b"MET", soso_update_core::UPD_KERNEL_META_SIZE)?;
    if !idle_text(&mailbox, "SOSOUPD v1", None)
        || !idle_text(&meta, "SOSOKRN v1", Some("phase=idle")) {
        return Err("kernel mailbox or metadata not strictly idle".into());
    }
    let before = read_slot(&mut vol, esp, b"SOSOTXN ", b"BIN", BootLayout::Legacy.size())?;
    let expanded = expand_legacy_offline(&before, &release).map_err(|e| format!("record expansion: {e:?}"))?;
    vol.replace_aligned_offline(b"SOSOTXN ", b"BIN", before.len(), &expanded,
        esp.first, esp.sectors, 8).map_err(|e| format!("aligned replacement: {e:?}"))?;
    drop(vol);
    file.sync_all().map_err(|e| e.to_string())?;
    let mut vol = Volumen::abrir(Esp { file, part: esp }).map_err(|e| format!("{e:?}"))?;
    let after = read_slot(&mut vol, esp, b"SOSOTXN ", b"BIN", BootLayout::Native.size())?;
    if after != expanded || BootRecord::pick(&before) != BootRecord::pick_layout(BootLayout::Native, &after) {
        return Err("expanded decision verification failed".into());
    }
    drop(vol);
    if geometry(file)? != (esp, root) { return Err("GPT changed".into()); }
    Ok(esp)
}

/// Stream a sparse clone into an exclusively created regular file and
/// verify all bytes outside the ESP against the still-open source.
/// On failure remove only the output created by this invocation.
pub(crate) fn prepare_copy(source: &Path, target: &Path) -> Result<(), String> {
    let mut src = File::open(source).map_err(|e| e.to_string())?;
    let meta = src.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() { return Err("source must be an offline regular image".into()); }
    let mut dst = OpenOptions::new().read(true).write(true).create_new(true)
        .open(target).map_err(|e| e.to_string())?;
    let result = (|| {
        let mut buf = vec![0; 1024*1024];
        let mut other = vec![0; buf.len()];
        let len = meta.len();
        let mut off = 0u64;
        while off < len {
            let n = (len-off).min(buf.len() as u64) as usize;
            src.read_exact(&mut buf[..n]).map_err(|e| e.to_string())?;
            if buf[..n].iter().any(|b| *b != 0) {
                dst.seek(SeekFrom::Start(off)).and_then(|_| dst.write_all(&buf[..n]))
                    .map_err(|e| e.to_string())?;
            }
            off += n as u64;
        }
        dst.set_len(len).map_err(|e| e.to_string())?;
        let esp = prepare(&mut dst)?;
        let first = esp.first.checked_mul(512).ok_or("ESP offset overflow")?;
        let end = esp.first.checked_add(esp.sectors).and_then(|n| n.checked_mul(512)).ok_or("ESP end overflow")?;
        for (start, stop) in [(0, first), (end, len)] {
            let mut off = start;
            while off < stop {
                let n = (stop-off).min(buf.len() as u64) as usize;
                at(&mut src, off, &mut buf[..n])?;
                at(&mut dst, off, &mut other[..n])?;
                if buf[..n] != other[..n] { return Err("data outside ESP changed".into()); }
                off += n as u64;
            }
        }
        if src.metadata().map_err(|e| e.to_string())?.len() != len { return Err("source size changed".into()); }
        Ok(())
    })();
    drop(dst);
    if result.is_err() { let _ = std::fs::remove_file(target); }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_paths() -> (std::path::PathBuf, std::path::PathBuf) {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let prefix = format!("soso-ota-image-{}-{n}", std::process::id());
        let dir = std::env::temp_dir();
        (dir.join(format!("{prefix}-source.img")), dir.join(format!("{prefix}-target.img")))
    }

    #[test]
    fn idle_text_does_not_accept_unknown_or_pending_commands() {
        assert!(idle_text(&[0;512], "SOSOUPD v1", None));
        assert!(idle_text(b"SOSOUPD v1\n\n", "SOSOUPD v1", None));
        assert!(!idle_text(b"SOSOUPD v1\nUNKNOWN\n", "SOSOUPD v1", None));
        assert!(!idle_text(b"SOSOUPD v1\nREVERTIR\n", "SOSOUPD v1", None));
        assert!(idle_text(b"SOSOKRN v1\nphase=idle\n", "SOSOKRN v1", Some("phase=idle")));
        assert!(!idle_text(b"SOSOKRN v1\nphase=idle\nphase=probando\n", "SOSOKRN v1", Some("phase=idle")));
        assert!(!idle_text(b"SOSOKRN v1\nphase=applying\n", "SOSOKRN v1", Some("phase=idle")));
    }

    #[test]
    fn failed_preparation_never_overwrites_or_leaves_output() {
        let (src, dst) = temp_paths();
        let data = vec![0x42; 512*128];
        std::fs::write(&src, &data).unwrap();
        std::fs::write(&dst, b"existing output").unwrap();
        assert!(prepare_copy(&src, &dst).is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), b"existing output");
        assert!(prepare_copy(&src, &src).is_err());
        std::fs::remove_file(&dst).unwrap();
        assert!(prepare_copy(&src, &dst).is_err());
        assert!(!dst.exists());
        assert_eq!(std::fs::read(&src).unwrap(), data);
        std::fs::remove_file(&src).unwrap();
    }
}
