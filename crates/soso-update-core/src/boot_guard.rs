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
