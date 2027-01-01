//! Deterministic A2 planner for the complete managed-file inventory.
//!
//! The caller supplies independently measured before/after images. This
//! module performs no I/O: it compares content and metadata, emits the
//! immutable journal and native metadata sidecar, and can verify their
//! serialized readback before the kernel is asked to arm the transaction.
//! Missing files are explicit inventory entries (absence is represented by
//! omitting a path from the map), never by a failed read.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};

use super::{
    journal::{Accion, Contenido, Entrada, Journal, Progreso},
    metadata::{FileMetadata, NativeMetadata},
    TxnId, TxnState,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileImage {
    pub content: Contenido,
    pub metadata: FileMetadata,
}

/// Preserve active zero-byte managed files omitted by the release pack format.
/// They have no manifest payload (empty files are not representable there),
/// so absence from the target manifest must not turn them into deletions.
pub fn preserve_empty_files(
    before:&BTreeMap<String,FileImage>,
    after:&mut BTreeMap<String,FileImage>,
) {
    for (path,image) in before {
        if image.content.size==0 && !after.contains_key(path) {
            after.insert(path.clone(),image.clone());
        }
    }
}

/// A release carries the mtime its files had on the build machine, which says
/// nothing: a file that only differs in that is not rewritten.
pub fn preserve_mtime_only(
    before:&BTreeMap<String,FileImage>,
    after:&mut BTreeMap<String,FileImage>,
) {
    for (path,image) in after.iter_mut() {
        let Some(old)=before.get(path) else {continue;};
        if old.content==image.content
            && old.metadata==(FileMetadata{mtime:old.metadata.mtime,..image.metadata}) {
            *image=old.clone();
        }
    }
}

/// Keep the currently running updater when a publisher deliberately omits it
/// from the release pack. The process must remain available for the next OTA;
/// if the release includes the path, its target image takes precedence.
pub fn preserve_active_updater(
    before:&BTreeMap<String,FileImage>,
    after:&mut BTreeMap<String,FileImage>,
) {
    const PATH:&str="bin/soso-update";
    if !after.contains_key(PATH) {
        if let Some(image)=before.get(PATH) {
            after.insert(PATH.into(),image.clone());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Removed,
    Content,
    Metadata,
    ContentAndMetadata,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanError {
    Version,
    Kernel,
    Path(String),
    Metadata(String),
    Limit,
    NoChanges,
    MissingReleaseIdentity,
    Journal,
    Sidecar,
}

/// A fully deterministic, content-and-metadata-aware plan. The two maps in
/// NativeMetadata are exactly the changed subset, not an approximation of the
/// complete release inventory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub journal: Journal,
    pub metadata: NativeMetadata,
    pub changes: Vec<Change>,
}

impl Plan {
    pub fn journal_bytes(&self) -> Vec<u8> {
        self.journal.format()
    }

    pub fn metadata_bytes(&self) -> Result<Vec<u8>, PlanError> {
        self.metadata.format(&self.journal).map_err(|_| PlanError::Sidecar)
    }

    /// Verify the exact bytes that were durably written to both journal
    /// slots/sidecar. A CRC-valid but different inventory is not accepted.
    pub fn verify_readback(&self, journal: &[u8], metadata: &[u8]) -> Result<(), PlanError> {
        let parsed_journal = Journal::parse(journal).map_err(|_| PlanError::Journal)?;
        if parsed_journal != self.journal {
            return Err(PlanError::Journal);
        }
        let parsed_metadata =
            NativeMetadata::parse(metadata, &parsed_journal).map_err(|_| PlanError::Sidecar)?;
        if parsed_metadata != self.metadata {
            return Err(PlanError::Sidecar);
        }
        Ok(())
    }

    pub fn added(&self) -> usize {
        self.changes.iter().filter(|c| c.kind == ChangeKind::Added).count()
    }

    pub fn removed(&self) -> usize {
        self.changes.iter().filter(|c| c.kind == ChangeKind::Removed).count()
    }

    pub fn content_changed(&self) -> usize {
        self.changes.iter().filter(|c| matches!(
            c.kind, ChangeKind::Content | ChangeKind::ContentAndMetadata
        )).count()
    }

    pub fn metadata_changed(&self) -> usize {
        self.changes.iter().filter(|c| matches!(
            c.kind, ChangeKind::Metadata | ChangeKind::ContentAndMetadata
        )).count()
    }
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_image(path: &str, image: &FileImage) -> Result<(), PlanError> {
    if !super::journal::ruta_nativa(path)
        || !(crate::es_administrada(path) || path == "etc/soso-release")
    {
        return Err(PlanError::Path(path.into()));
    }
    let m = image.metadata;
    if m.uid == u32::MAX || m.gid == u32::MAX || m.mode & !0o777 != 0 {
        return Err(PlanError::Metadata(path.into()));
    }
    if !valid_hash(&image.content.hash) {
        return Err(PlanError::Metadata(path.into()));
    }
    Ok(())
}

fn valid_kernel(kernel: &Contenido) -> bool {
    kernel.size > 0 && valid_hash(&kernel.hash)
}

/// Compare two complete inventories without requiring kernel evidence.
/// This is also used by the read-only soso-update preflight; it never
/// authorizes staging or publication by itself.
pub fn compare(
    before: &BTreeMap<String, FileImage>,
    after: &BTreeMap<String, FileImage>,
) -> Result<Vec<Change>, PlanError> {
    if before.len() > super::history::MAX_ENTRADAS || after.len() > super::history::MAX_ENTRADAS {
        return Err(PlanError::Limit);
    }
    if !before.contains_key("etc/soso-release") || !after.contains_key("etc/soso-release") {
        return Err(PlanError::MissingReleaseIdentity);
    }
    for (path, image) in before.iter().chain(after.iter()) {
        valid_image(path, image)?;
    }
    let mut paths = BTreeSet::new();
    paths.extend(before.keys().map(String::as_str));
    paths.extend(after.keys().map(String::as_str));
    let mut changes = Vec::new();
    for path in paths {
        let old = before.get(path);
        let new = after.get(path);
        if old == new {
            continue;
        }
        let kind = match (old, new) {
            (None, Some(_)) => ChangeKind::Added,
            (Some(_), None) => ChangeKind::Removed,
            (Some(a), Some(b)) => {
                let content = a.content != b.content;
                let metadata = a.metadata != b.metadata;
                match (content, metadata) {
                    (true, true) => ChangeKind::ContentAndMetadata,
                    (true, false) => ChangeKind::Content,
                    (false, true) => ChangeKind::Metadata,
                    (false, false) => continue,
                }
            }
            (None, None) => continue,
        };
        if path == "etc/soso-release" && !matches!((old, new), (Some(_), Some(_))) {
            return Err(PlanError::MissingReleaseIdentity);
        }
        changes.push(Change { path: path.into(), kind });
    }
    Ok(changes)
}

/// Build the complete change plan from two measured inventories.
///
/// Both maps must contain every managed regular file in their respective
/// roots, plus etc/soso-release. Callers must reject symlinks, hard-link
/// aliases, special files, inaccessible parents and incomplete directory
/// enumeration before constructing either map. An absent path is represented
/// only by its absence from the map.
pub fn build(
    id: TxnId,
    version_new: &str,
    version_old: &str,
    kernel_new: Contenido,
    kernel_old: Contenido,
    before: &BTreeMap<String, FileImage>,
    after: &BTreeMap<String, FileImage>,
) -> Result<Plan, PlanError> {
    if crate::semver::parse_floor(version_new).is_none()
        || crate::semver::parse_floor(version_old).is_none()
    {
        return Err(PlanError::Version);
    }
    if !valid_kernel(&kernel_new) || !valid_kernel(&kernel_old) {
        return Err(PlanError::Kernel);
    }
    let changes = compare(before, after)?;
    if changes.is_empty() {
        return Err(PlanError::NoChanges);
    }

    let mut journal = Journal::nuevo(id, version_new, version_old);
    journal.estado = TxnState::Descargando;
    journal.kernel_nuevo = Some(kernel_new);
    journal.kernel_anterior = Some(kernel_old);

    let mut old_metadata = BTreeMap::new();
    let mut new_metadata = BTreeMap::new();
    for change in &changes {
        let path = change.path.as_str();
        let old = before.get(path);
        let new = after.get(path);
        let action = match change.kind {
            ChangeKind::Added => Accion::Crear,
            ChangeKind::Removed => Accion::Borrar,
            ChangeKind::Content | ChangeKind::Metadata | ChangeKind::ContentAndMetadata =>
                Accion::Reemplazar,
        };
        if let Some(image) = old {
            old_metadata.insert(path.into(), image.metadata);
        }
        if let Some(image) = new {
            new_metadata.insert(path.into(), image.metadata);
        }
        journal.entradas.push(Entrada {
            accion: action,
            progreso: Progreso::Pendiente,
            path: path.into(),
            nuevo: new.map(|i| i.content.clone()),
            respaldo: old.map(|i| i.content.clone()),
        });
    }
    if changes.len() > super::history::MAX_ENTRADAS {
        return Err(PlanError::Limit);
    }
    journal.validate_native().map_err(|_| PlanError::Journal)?;
    let metadata = NativeMetadata::new(&journal, old_metadata, new_metadata)
        .map_err(|_| PlanError::Sidecar)?;
    let plan = Plan { journal, metadata, changes };

    // Round-trip before exposing a plan to the I/O layer.
    let journal_raw = plan.journal_bytes();
    let metadata_raw = plan.metadata_bytes()?;
    plan.verify_readback(&journal_raw, &metadata_raw)?;
    Ok(plan)
}

/// Plan of one numbered attempt: derives the identity and records the number
/// together, so that they cannot disagree.
pub fn build_attempt(
    manifest: &[u8],
    attempt: u64,
    version_new: &str,
    version_old: &str,
    kernel_new: Contenido,
    kernel_old: Contenido,
    before: &BTreeMap<String, FileImage>,
    after: &BTreeMap<String, FileImage>,
) -> Result<Plan, PlanError> {
    let id = TxnId::for_attempt(manifest, attempt);
    let mut plan = build(id, version_new, version_old, kernel_new, kernel_old, before, after)?;
    plan.metadata = plan.metadata.with_attempt(attempt);
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hex_sha256;

    fn image(bytes: &[u8], uid: u32, mode: u16, mtime: u64) -> FileImage {
        FileImage {
            content: Contenido {
                size: bytes.len() as u64,
                hash: hex_sha256(bytes),
            },
            metadata: FileMetadata { uid, gid: 0, mode, mtime },
        }
    }

    fn kernel() -> Contenido {
        Contenido { size: 4096, hash: hex_sha256(b"kernel image") }
    }

    #[test]
    fn compares_add_remove_content_and_metadata_only_changes() {
        let id = TxnId([7; 32]);
        let mut before = BTreeMap::new();
        before.insert("bin/keep".into(), image(b"same", 0, 0o755, 10));
        before.insert("bin/meta".into(), image(b"same metadata bytes", 0, 0o644, 10));
        before.insert("bin/replace".into(), image(b"old content", 0, 0o755, 10));
        before.insert("bin/remove".into(), image(b"remove me", 0, 0o644, 10));
        before.insert("etc/soso-release".into(), image(b"version=1.0.0\n", 0, 0o644, 10));

        let mut after = BTreeMap::new();
        after.insert("bin/keep".into(), image(b"same", 0, 0o755, 10));
        after.insert("bin/meta".into(), image(b"same metadata bytes", 0, 0o600, 11));
        after.insert("bin/replace".into(), image(b"new content", 0, 0o755, 10));
        after.insert("bin/add".into(), image(b"new file", 0, 0o755, 11));
        after.insert("etc/soso-release".into(), image(b"version=1.1.0\n", 0, 0o644, 11));

        let plan = build(id, "1.1.0", "1.0.0", kernel(), kernel(), &before, &after).unwrap();
        assert_eq!(plan.added(), 1);
        assert_eq!(plan.removed(), 1);
        assert_eq!(plan.content_changed(), 2);
        assert_eq!(plan.metadata_changed(), 2);
        assert_eq!(plan.journal.entradas.len(), 5);
        assert!(plan.journal.entradas.iter().any(|e|
            e.path == "bin/meta" && e.accion == Accion::Reemplazar
                && e.nuevo == e.respaldo));
        assert!(plan.journal.entradas.iter().any(|e|
            e.path == "bin/add" && e.accion == Accion::Crear && e.respaldo.is_none()));
        assert!(plan.journal.entradas.iter().any(|e|
            e.path == "bin/remove" && e.accion == Accion::Borrar && e.nuevo.is_none()));
        let raw_journal = plan.journal_bytes();
        let raw_metadata = plan.metadata_bytes().unwrap();
        plan.verify_readback(&raw_journal, &raw_metadata).unwrap();
    }

    #[test]
    fn empty_active_files_omitted_from_release_pack_are_preserved_not_deleted() {
        let before=BTreeMap::from([
            ("etc/soso-release".into(),image(b"version=1.0.0\n",0,0o644,1)),
            ("etc/empty-local-state".into(),image(b"",0,0o600,7)),
            ("bin/old".into(),image(b"old",0,0o755,1)),
        ]);
        let mut after=BTreeMap::from([
            ("etc/soso-release".into(),image(b"version=1.1.0\n",0,0o644,2)),
        ]);
        preserve_empty_files(&before,&mut after);
        assert_eq!(after.get("etc/empty-local-state"),before.get("etc/empty-local-state"));
        assert!(!after.contains_key("bin/old"));
        let changes=compare(&before,&after).unwrap();
        assert!(!changes.iter().any(|c|c.path=="etc/empty-local-state"));
        assert!(changes.iter().any(|c|c.path=="bin/old"&&c.kind==ChangeKind::Removed));
    }

    #[test]
    fn a_different_mtime_alone_is_not_a_change() {
        let before=BTreeMap::from([
            ("etc/soso-release".into(),image(b"version=1.0.0\n",0,0o644,1)),
            ("bin/same".into(),image(b"same",0,0o755,1)),
            ("bin/mode".into(),image(b"mode",0,0o644,1)),
            ("bin/owner".into(),image(b"owner",7,0o755,1)),
            ("bin/content".into(),image(b"old",0,0o755,1)),
        ]);
        let mut after=BTreeMap::from([
            ("etc/soso-release".into(),image(b"version=1.1.0\n",0,0o644,9)),
            ("bin/same".into(),image(b"same",0,0o755,9)),
            ("bin/mode".into(),image(b"mode",0,0o755,9)),
            ("bin/owner".into(),image(b"owner",0,0o755,9)),
            ("bin/content".into(),image(b"new",0,0o755,9)),
            ("bin/added".into(),image(b"added",0,0o755,9)),
        ]);
        preserve_mtime_only(&before,&mut after);
        let changes=compare(&before,&after).unwrap();
        let paths:Vec<&str>=changes.iter().map(|c|c.path.as_str()).collect();
        assert_eq!(paths,["bin/added","bin/content","bin/mode","bin/owner","etc/soso-release"]);
        // What does change takes the release metadata whole, mtime included.
        assert_eq!(after["bin/mode"].metadata.mtime,9);
    }

    #[test]
    fn active_updater_omitted_from_release_pack_is_preserved() {
        let before=BTreeMap::from([
            ("etc/soso-release".into(),image(b"version=1.0.0\n",0,0o644,1)),
            ("bin/soso-update".into(),image(b"running updater",0,0o755,4)),
        ]);
        let mut after=BTreeMap::from([
            ("etc/soso-release".into(),image(b"version=1.1.0\n",0,0o644,2)),
        ]);
        preserve_active_updater(&before,&mut after);
        assert_eq!(after.get("bin/soso-update"),before.get("bin/soso-update"));

        after.insert("bin/soso-update".into(),image(b"new updater",0,0o755,5));
        preserve_active_updater(&before,&mut after);
        assert_eq!(after["bin/soso-update"].content.hash,hex_sha256(b"new updater"));
    }

    #[test]
    fn read_only_comparison_reports_all_change_classes_without_kernel_evidence() {
        let before=BTreeMap::from([
            ("etc/soso-release".into(),image(b"version=1.0.0\n",0,0o644,1)),
            ("bin/remove".into(),image(b"remove",0,0o644,1)),
            ("bin/content".into(),image(b"old",0,0o644,1)),
            ("bin/metadata".into(),image(b"same",0,0o644,1)),
            ("bin/both".into(),image(b"old both",0,0o644,1)),
        ]);
        let after=BTreeMap::from([
            ("etc/soso-release".into(),image(b"version=1.0.0\n",0,0o644,1)),
            ("bin/add".into(),image(b"added",0,0o755,2)),
            ("bin/content".into(),image(b"new",0,0o644,1)),
            ("bin/metadata".into(),image(b"same",0,0o600,2)),
            ("bin/both".into(),image(b"new both",0,0o755,2)),
        ]);
        let changes=compare(&before,&after).unwrap();
        assert_eq!(changes.len(),5);
        assert!(changes.iter().any(|c|c.path=="bin/add"&&c.kind==ChangeKind::Added));
        assert!(changes.iter().any(|c|c.path=="bin/remove"&&c.kind==ChangeKind::Removed));
        assert!(changes.iter().any(|c|c.path=="bin/content"&&c.kind==ChangeKind::Content));
        assert!(changes.iter().any(|c|c.path=="bin/metadata"&&c.kind==ChangeKind::Metadata));
        assert!(changes.iter().any(|c|c.path=="bin/both"&&c.kind==ChangeKind::ContentAndMetadata));
    }

    #[test]
    fn rejects_incomplete_or_unrepresentable_inventories() {
        let id = TxnId([8; 32]);
        let before = BTreeMap::from([
            ("etc/soso-release".into(), image(b"version=1.0.0\n", 0, 0o644, 1)),
            ("bin/app".into(), image(b"app", 0, 0o755, 1)),
        ]);
        let mut after = before.clone();
        after.insert("../escape".into(), image(b"bad", 0, 0o644, 1));
        assert_eq!(
            build(id, "1.1.0", "1.0.0", kernel(), kernel(), &before, &after).unwrap_err(),
            PlanError::Path("../escape".into())
        );

        let mut missing_release = before.clone();
        missing_release.remove("etc/soso-release");
        assert_eq!(
            build(id, "1.1.0", "1.0.0", kernel(), kernel(), &before, &missing_release).unwrap_err(),
            PlanError::MissingReleaseIdentity
        );
    }

    #[test]
    fn readback_rejects_a_different_valid_journal_or_metadata() {
        let id = TxnId([9; 32]);
        let before = BTreeMap::from([
            ("etc/soso-release".into(), image(b"version=1.0.0\n", 0, 0o644, 1)),
        ]);
        let after = BTreeMap::from([
            ("etc/soso-release".into(), image(b"version=1.1.0\n", 0, 0o644, 2)),
        ]);
        let plan = build(id, "1.1.0", "1.0.0", kernel(), kernel(), &before, &after).unwrap();
        let mut wrong = plan.journal_bytes();
        let corrupt_at = wrong.len() - 2;
        wrong[corrupt_at] ^= 1;
        assert!(plan.verify_readback(&wrong, &plan.metadata_bytes().unwrap()).is_err());
    }
}
