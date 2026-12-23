//! Native boot admission before any UEFI FAT or mailbox mutation.
//! This verifies consistency, not signatures or the authenticity of EFI.
use crate::txn::bootrec::{BootLayout, BootRecError, BootRecord, Decision};
use crate::RecordError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardError { Record, Pending, Floor, Mailbox, Metadata, Release }

/// Stable on-disk size, available to txn-only kernel builds.
pub const META_SIZE: usize = 512;

/// Exact idle text only; the permissive legacy mailbox parser deliberately
/// ignores unknown commands, and must not serve as an admission check.
fn idle_text(raw: &[u8], magic: &str, required: Option<&str>) -> bool {
    let Ok(s) = core::str::from_utf8(raw) else { return false; };
    let trimmed = s.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.is_empty() { return true; }
    let mut lines = trimmed.lines().map(str::trim).filter(|s| !s.is_empty());
    if lines.next() != Some(magic) { return false; }
    match required {
        None => lines.next().is_none(),
        Some(line) => lines.next() == Some(line) && lines.next().is_none(),
    }
}

pub fn idle_kernel_pair(mailbox: &[u8], metadata: &[u8]) -> Result<(), GuardError> {
    if mailbox.len() != crate::UPD_MAILBOX_SIZE || !idle_text(mailbox, "SOSOUPD v1", None) {
        return Err(GuardError::Mailbox);
    }
    if metadata.len() != META_SIZE || !idle_text(metadata, "SOSOKRN v1", Some("phase=idle")) {
        return Err(GuardError::Metadata);
    }
    Ok(())
}

/// A classic installation that has taken updates keeps their outcome: `OK` or
/// `REVERTIDO` in the mailbox, and in the metadata whose kernel the retained
/// copy is. A converted root inherits that ESP, so finished is as good as idle
/// there. Anything in progress, or not written exactly as we write it, is not.
pub fn settled_legacy_pair(mailbox: &[u8], metadata: &[u8]) -> Result<(), GuardError> {
    use crate::{KernelMeta, KernelPhase, Mailbox, MailboxCmd};
    if mailbox.len() != crate::UPD_MAILBOX_SIZE { return Err(GuardError::Mailbox); }
    if !idle_text(mailbox, "SOSOUPD v1", None) {
        let text = core::str::from_utf8(mailbox).map_err(|_| GuardError::Mailbox)?;
        let expected = match Mailbox::parse(text).cmd {
            MailboxCmd::Ok { version } => Mailbox::format_ok(&version),
            MailboxCmd::Revertido { version } => Mailbox::format_revertido(&version),
            _ => return Err(GuardError::Mailbox),
        };
        if expected != mailbox { return Err(GuardError::Mailbox); }
    }
    if metadata.len() != META_SIZE { return Err(GuardError::Metadata); }
    if !idle_text(metadata, "SOSOKRN v1", Some("phase=idle")) {
        let text = core::str::from_utf8(metadata).map_err(|_| GuardError::Metadata)?;
        let meta = KernelMeta::parse(text).map_err(|_| GuardError::Metadata)?;
        if meta.phase != KernelPhase::Idle || meta.format() != metadata {
            return Err(GuardError::Metadata);
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupError { Size, Digest, Read, Mismatch }

/// Read the exact retained kernel prefix from the fixed-size EFI slot.
/// Legacy confirmation clears metadata, so the trusted expectation must
/// instead come from the point bound to the current decision and journal.
/// Read whole logical sectors but hash only the declared payload, not pad.
/// No write or recovery authority is granted by a matching digest.
pub fn verify_retained_kernel(
    expected: &crate::txn::journal::Contenido,
    mut read: impl FnMut(u64, &mut [u8]) -> Result<(), ()>,
) -> Result<(), BackupError> {
    let size = expected.size;
    if size == 0 || size > crate::UPD_KERNEL_SLOT_SIZE as u64 {
        return Err(BackupError::Size);
    }
    let digest = crate::hash::decode_hex_sha256(&expected.hash).ok_or(BackupError::Digest)?;
    let mut hasher = crate::Hasher::new();
    let mut buf = [0u8; 4096];
    let mut off = 0u64;
    while off < size {
        let n = (size-off).min(buf.len() as u64) as usize;
        let rounded = n.div_ceil(512) * 512;
        read(off/512, &mut buf[..rounded]).map_err(|_| BackupError::Read)?;
        hasher.update(&buf[..n]);
        off += n as u64;
    }
    if hasher.finish() != digest { return Err(BackupError::Mismatch); }
    Ok(())
}

/// A native root must match the effective release even before a floor has
/// been raised. This deliberately does not change legacy boot semantics.
pub fn native_root_release(record: Option<&BootRecord>, bytes: &[u8]) -> Result<(), GuardError> {
    let text = core::str::from_utf8(bytes).map_err(|_| GuardError::Release)?;
    let mut versions = text.lines().filter_map(|line| line.strip_prefix("version="));
    let version = versions.next().filter(|v| !v.is_empty()).ok_or(GuardError::Release)?;
    if versions.next().is_some() || crate::semver::parse_floor(version).is_none() {
        return Err(GuardError::Release);
    }
    if let Some(r) = record {
        if version != r.version_efectiva() || !r.permite_arranque_sin_recuperacion(Some(version)) {
            return Err(GuardError::Release);
        }
    }
    Ok(())
}

/// The shim cannot inspect sosofs; the kernel must independently reconcile
/// the actual release and journal. No pending state is authorized here.
pub fn native_readonly(record: &[u8], mailbox: &[u8], metadata: &[u8]) -> Result<(), GuardError> {
    match BootRecord::pick_layout(BootLayout::Native, record) {
        Ok(r) => {
            if r.seq == u64::MAX || !matches!(r.decision, Decision::Idle | Decision::Confirmado | Decision::Revertido) {
                return Err(GuardError::Pending);
            }
            if !r.permite_version(r.version_efectiva()) { return Err(GuardError::Floor); }
        }
        Err(BootRecError::Registro(RecordError::Vacia)) => {},
        Err(_) => return Err(GuardError::Record),
    }
    idle_kernel_pair(mailbox, metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::TxnId;
    #[test]
    fn a_finished_classic_update_is_settled_and_a_live_one_is_not() {
        use crate::{KernelMeta, Mailbox};
        let closed = {
            let mut meta = KernelMeta::staged("0.5.1", 9, &"a".repeat(64));
            meta.backup_size = 7;
            meta.backup_hash = "b".repeat(64);
            meta
        };
        let idle = KernelMeta::idle().format();
        for mailbox in [Mailbox::format_idle(), Mailbox::format_ok("0.5.1"), Mailbox::format_revertido("0.5.0")] {
            assert_eq!(settled_legacy_pair(&mailbox, &idle), Ok(()));
            assert_eq!(settled_legacy_pair(&mailbox, &closed.cerrada().format()), Ok(()));
            assert_eq!(settled_legacy_pair(&mailbox, &closed.format()), Err(GuardError::Metadata));
        }
        assert_eq!(idle_kernel_pair(&Mailbox::format_ok("0.5.1"), &idle), Err(GuardError::Mailbox));
        for mailbox in [Mailbox::format_probando("1"), Mailbox::format_revertir(), Mailbox::format_kernel(1, "x", "1")] {
            assert_eq!(settled_legacy_pair(&mailbox, &idle), Err(GuardError::Mailbox));
        }
        let mut padded = Mailbox::format_ok("0.5.1");
        *padded.last_mut().unwrap() = b'x';
        assert_eq!(settled_legacy_pair(&padded, &idle), Err(GuardError::Mailbox));
    }
    #[test]
    fn retained_kernel_hashes_exact_payload_and_bounds_reads() {
        use crate::txn::journal::Contenido;
        let mut bytes = alloc::vec![0x42; 8192];
        let size = 4097;
        let expected = Contenido { size: size as u64, hash: crate::hex_sha256(&bytes[..size]) };
        let check = |bytes: &[u8]| verify_retained_kernel(&expected, |lba, out| {
            assert_eq!(out.len() % 512, 0);
            let start = lba as usize * 512;
            out.copy_from_slice(bytes.get(start..start+out.len()).ok_or(())?);
            Ok(())
        });
        assert_eq!(check(&bytes), Ok(()));
        bytes[size] ^= 1; // padding is not part of the backup
        assert_eq!(check(&bytes), Ok(()));
        bytes[size-1] ^= 1;
        assert_eq!(check(&bytes), Err(BackupError::Mismatch));
        assert_eq!(verify_retained_kernel(&expected, |_,_| Err(())), Err(BackupError::Read));
        let mut bad = expected.clone();
        bad.size = crate::UPD_KERNEL_SLOT_SIZE as u64 + 1;
        assert_eq!(verify_retained_kernel(&bad, |_,_| panic!("no read")), Err(BackupError::Size));
        bad.size = 1;
        bad.hash.clear();
        assert_eq!(verify_retained_kernel(&bad, |_,_| panic!("no read")), Err(BackupError::Digest));
    }

    #[test]
    fn native_release_is_checked_even_without_floor() {
        let r = BootRecord::nuevo(Decision::Confirmado, TxnId::from_manifest(b"release"), "1.1.0", "1.0.0", 1);
        assert_eq!(native_root_release(Some(&r), b"version=1.1.0\n"), Ok(()));
        assert_eq!(native_root_release(Some(&r), b"version=1.0.0\n"), Err(GuardError::Release));
        assert!(native_root_release(None, b"version=1.1.0\nversion=1.1.0\n").is_err());
        assert!(native_root_release(None, b"version=\n").is_err());
        assert!(native_root_release(None, b"version=unknown\n").is_err());
    }
    #[test]
    fn native_gate_rejects_pending_and_unknown_or_short_mailbox() {
        let layout = BootLayout::Native;
        let mut raw = alloc::vec![0; layout.size()];
        let mailbox = alloc::vec![0; crate::UPD_MAILBOX_SIZE];
        let meta = alloc::vec![0; META_SIZE];
        assert_eq!(native_readonly(&raw, &mailbox, &meta), Ok(()));
        assert_eq!(native_readonly(&raw, &mailbox[..512], &meta), Err(GuardError::Mailbox));
        let mut bad = mailbox.clone();
        bad[..7].copy_from_slice(b"UNKNOWN");
        assert_eq!(native_readonly(&raw, &bad, &meta), Err(GuardError::Mailbox));
        let mut rec = BootRecord::nuevo(Decision::Armado, TxnId::from_manifest(b"gate"), "1.1.0", "1.0.0", 1);
        let at = rec.ranura()*layout.slot_size();
        raw[at..at+layout.slot_size()].copy_from_slice(&rec.format_layout(layout).unwrap());
        assert_eq!(native_readonly(&raw, &mailbox, &meta), Err(GuardError::Pending));
        rec.decision = Decision::Confirmado;
        raw[at..at+layout.slot_size()].copy_from_slice(&rec.format_layout(layout).unwrap());
        assert_eq!(native_readonly(&raw, &mailbox, &meta), Ok(()));
        rec.elevar_suelo("1.2.0").unwrap();
        raw[at..at+layout.slot_size()].copy_from_slice(&rec.format_layout(layout).unwrap());
        assert_eq!(native_readonly(&raw, &mailbox, &meta), Err(GuardError::Floor));
    }
}
