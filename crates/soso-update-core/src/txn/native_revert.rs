//! Going back by hand on an installed v12 root.
//!
//! A confirmed operation keeps verified copies of everything it replaced, and
//! the ESP keeps the kernel it replaced. Going back is therefore one more
//! ordinary A2 update whose target is that previous generation: it is armed,
//! tried, confirmed or undone exactly like any other, and in turn keeps the
//! generation it leaves. The kernel and the loader need to know nothing new.
//!
//! This module performs no I/O. It describes the previous generation in the
//! publisher formats; the caller has already verified the copies it names.

use alloc::{collections::BTreeMap, format, string::{String, ToString}, vec::Vec};

use super::{
    history,
    journal::{Contenido, Journal},
    metadata::{release::ReleaseMetadata, FileMetadata, NativeMetadata},
    native_plan::FileImage,
    TxnState,
};
use crate::manifest::{FileEntry, Manifest, MANIFEST_MAGIC};

const IDENTITY: &str = "etc/soso-release";
const UPDATER: &str = "bin/soso-update";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevertError {
    /// Only a confirmed operation leaves a previous generation to go back to.
    NotConfirmed,
    Evidence,
    /// The release formats cannot carry an empty file, so one that has to
    /// come back empty cannot be described.
    EmptyFile(String),
    Limit,
    Release,
}

/// Fields of the previous `etc/soso-release` that the journal does not keep.
#[derive(Clone, Copy, Debug)]
pub struct Identity<'a> {
    pub build: &'a str,
    pub fecha: &'a str,
}

/// The previous generation, described as a release.
#[derive(Debug)]
pub struct PreviousRelease {
    pub manifest: Manifest,
    pub manifest_text: String,
    pub metadata: ReleaseMetadata,
    pub metadata_raw: Vec<u8>,
    /// Files changed by someone else after the update that will nevertheless
    /// go back to their previous contents.
    pub overwritten: Vec<String>,
}

/// `active` is the complete managed inventory of the running system.
pub fn describe(
    active: &BTreeMap<String, FileImage>,
    journal: &Journal,
    metadata: &NativeMetadata,
    identity: Identity<'_>,
) -> Result<PreviousRelease, RevertError> {
    if journal.estado != TxnState::Confirmado {
        return Err(RevertError::NotConfirmed);
    }
    metadata.validate(journal).map_err(|_| RevertError::Evidence)?;
    let kernel = journal.kernel_anterior.as_ref().ok_or(RevertError::Evidence)?;
    let (target, overwritten) = previous_files(active, journal, metadata)?;

    let mut files = Vec::new();
    let mut modes: BTreeMap<String, FileMetadata> = BTreeMap::new();
    let mut offset = 0u64;
    for (path, image) in &target {
        if path == IDENTITY || !crate::es_administrada(path) {
            continue;
        }
        if image.content.size == 0 {
            // The planner carries over an empty file only as it is now.
            if active.get(path) != Some(image) {
                return Err(RevertError::EmptyFile(path.clone()));
            }
            continue;
        }
        files.push(FileEntry {
            path: path.clone(),
            offset,
            size: image.content.size,
            hash_hex: image.content.hash.clone(),
        });
        offset = offset.checked_add(image.content.size).ok_or(RevertError::Limit)?;
        modes.insert(path.clone(), image.metadata);
    }
    // The publisher format fixes owner and mode of the identity.
    let mtime = metadata.before(IDENTITY).or(active.get(IDENTITY).map(|i| &i.metadata))
        .ok_or(RevertError::Evidence)?.mtime;
    modes.insert(IDENTITY.into(), FileMetadata { uid: 0, gid: 0, mode: 0o644, mtime });

    let text = text(journal, kernel, identity, &files, offset);
    if text.len() > history::MAX_RECORD {
        return Err(RevertError::Limit);
    }
    let manifest = Manifest::parse(&text).map_err(|_| RevertError::Release)?;
    // Names the line format cannot carry exactly must not be silently altered.
    if manifest.files.len() != files.len()
        || manifest.files.iter().zip(&files).any(|(a, b)| a.path != b.path)
        || manifest.version_raw != journal.version_anterior
        || manifest.build != identity.build || manifest.fecha != identity.fecha {
        return Err(RevertError::Release);
    }
    let metadata = ReleaseMetadata::new(text.as_bytes(), modes).map_err(|_| RevertError::Release)?;
    let metadata_raw = metadata.format(text.as_bytes()).map_err(|_| RevertError::Release)?;
    Ok(PreviousRelease { manifest, manifest_text: text, metadata, metadata_raw, overwritten })
}

/// What the managed roots must hold after going back, and which later changes
/// that discards. Files the update did not touch stay as they are now.
fn previous_files(
    active: &BTreeMap<String, FileImage>,
    journal: &Journal,
    metadata: &NativeMetadata,
) -> Result<(BTreeMap<String, FileImage>, Vec<String>), RevertError> {
    let mut target = active.clone();
    let mut overwritten = Vec::new();
    for entry in &journal.entradas {
        let path = &entry.path;
        if path == IDENTITY {
            continue;
        }
        let changed_later = active.get(path).map(|i| &i.content) != entry.nuevo.as_ref();
        // The updater arrives by its own way, the package catalogue. One
        // newer than the update is the one that is running this.
        if path == UPDATER && changed_later {
            continue;
        }
        match (&entry.respaldo, metadata.before(path)) {
            (Some(content), Some(old)) => {
                let old = FileImage { content: content.clone(), metadata: *old };
                if changed_later && active.get(path).map(|i| &i.content) != Some(content) {
                    overwritten.push(path.clone());
                }
                target.insert(path.clone(), old);
            }
            (None, None) => {
                if target.remove(path).is_some() && changed_later {
                    overwritten.push(path.clone());
                }
            }
            _ => return Err(RevertError::Evidence),
        }
    }
    Ok((target, overwritten))
}

/// `vuelta` names the operation being left. Readers ignore the line, but it is
/// part of the digest that identifies this operation, so going back and forth
/// never repeats an identifier.
fn text(journal: &Journal, kernel: &Contenido, identity: Identity<'_>, files: &[FileEntry],
    size: u64) -> String {
    let mut list = String::new();
    for f in files {
        list.push_str(&format!("f {} {} {} {}\n", f.hash_hex, f.offset, f.size, f.path));
    }
    // There is no pack: the contents are already on the disk.
    let pack = crate::hex_sha256(list.as_bytes());
    let mut out = MANIFEST_MAGIC.to_string();
    out.push_str(&format!("\nversion={}\nbuild={}\nfecha={}\nvuelta={}\nkernel {} {}\npack {pack} {size}\n",
        journal.version_anterior, identity.build, identity.fecha, journal.id.to_hex(),
        kernel.hash, kernel.size));
    out.push_str(&list);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{native_plan, TxnId};

    fn image(data: &[u8], mode: u16, mtime: u64) -> FileImage {
        FileImage { content: Contenido::de(data), metadata: FileMetadata { uid: 0, gid: 0, mode, mtime } }
    }

    fn release(version: &str, kernel: &[u8]) -> Vec<u8> {
        format!("version={version}\nbuild=b-{version}\nfecha=f-{version}\nkernel={}\n",
            crate::hex_sha256(kernel)).into_bytes()
    }

    type Files = BTreeMap<String, FileImage>;

    fn files(version: &str, kernel: &[u8], rest: &[(&str, FileImage)]) -> Files {
        let mut m: Files = rest.iter().map(|(p, i)| (p.to_string(), i.clone())).collect();
        m.insert(IDENTITY.into(), image(&release(version, kernel), 0o644, 5));
        m
    }

    fn before() -> Files {
        files("1.0.0", b"kernel a", &[
            ("bin/kept", image(b"kept", 0o755, 1)),
            ("bin/replaced", image(b"old", 0o700, 2)),
            ("bin/removed", image(b"removed", 0o755, 3)),
            ("bin/soso-update", image(b"updater", 0o755, 4)),
            ("etc/empty", image(b"", 0o600, 6)),
        ])
    }

    fn after() -> Files {
        files("1.1.0", b"kernel b", &[
            ("bin/kept", image(b"kept", 0o755, 1)),
            ("bin/replaced", image(b"new", 0o755, 9)),
            ("bin/added", image(b"added", 0o755, 9)),
            ("bin/soso-update", image(b"updater", 0o755, 4)),
            ("etc/empty", image(b"", 0o600, 6)),
        ])
    }

    fn update(before: &Files, after: &Files) -> (Journal, NativeMetadata) {
        let plan = native_plan::build(TxnId::from_manifest(b"update"), "1.1.0", "1.0.0",
            Contenido::de(b"kernel b"), Contenido::de(b"kernel a"), before, after).unwrap();
        (confirmed(plan.journal), plan.metadata)
    }

    fn confirmed(mut journal: Journal) -> Journal {
        journal.estado = TxnState::Confirmado;
        for e in &mut journal.entradas {
            e.progreso = super::super::journal::Progreso::Aplicado;
        }
        journal
    }

    const OLD: Identity<'static> = Identity { build: "b-1.0.0", fecha: "f-1.0.0" };

    /// What the client derives from a release to plan the operation.
    fn target(active: &Files, back: &PreviousRelease) -> Files {
        let m = &back.manifest;
        let mut out: Files = m.files.iter().map(|f| (f.path.clone(), FileImage {
            content: Contenido { size: f.size, hash: f.hash_hex.clone() },
            metadata: *back.metadata.metadata(&f.path).unwrap(),
        })).collect();
        let identity = format!("version={}\nbuild={}\nfecha={}\nkernel={}\n",
            m.version_raw, m.build, m.fecha, m.kernel_hash);
        out.insert(IDENTITY.into(), FileImage { content: Contenido::de(identity.as_bytes()),
            metadata: *back.metadata.metadata(IDENTITY).unwrap() });
        native_plan::preserve_empty_files(active, &mut out);
        native_plan::preserve_active_updater(active, &mut out);
        native_plan::preserve_mtime_only(active, &mut out);
        out
    }

    fn plan(active: &Files, back: &PreviousRelease) -> native_plan::Plan {
        native_plan::build(TxnId::from_manifest(back.manifest_text.as_bytes()), "1.0.0", "1.1.0",
            Contenido { size: back.manifest.kernel_size, hash: back.manifest.kernel_hash.clone() },
            Contenido::de(b"kernel b"), active, &target(active, back)).unwrap()
    }

    #[test]
    fn the_previous_generation_comes_back_exactly_and_passes_release_admission() {
        let (journal, metadata) = update(&before(), &after());
        let back = describe(&after(), &journal, &metadata, OLD).unwrap();
        assert_eq!(target(&after(), &back), before());
        assert!(back.overwritten.is_empty());
        assert_eq!(back.manifest.kernel_hash, crate::hex_sha256(b"kernel a"));
        let raw = back.manifest_text.as_bytes();
        let admitted = ReleaseMetadata::admit(&back.metadata_raw, raw, crate::sha256(raw),
            crate::sha256(&back.metadata_raw)).unwrap();
        let plan = plan(&after(), &back);
        admitted.validate_transaction(raw, &plan.journal, &plan.metadata).unwrap();
        let changed: Vec<&str> = plan.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(changed, ["bin/added", "bin/removed", "bin/replaced", IDENTITY]);
    }

    #[test]
    fn going_back_twice_returns_to_the_newer_one_with_another_identifier() {
        let (journal, metadata) = update(&before(), &after());
        let back = describe(&after(), &journal, &metadata, OLD).unwrap();
        let mut undone = plan(&after(), &back);
        undone.journal = confirmed(undone.journal);
        let again = describe(&before(), &undone.journal, &undone.metadata,
            Identity { build: "b-1.1.0", fecha: "f-1.1.0" }).unwrap();
        assert_eq!(target(&before(), &again), after());
        // Same generation as the first time, reached from another operation.
        let mut third = journal.clone();
        third.id = TxnId::from_manifest(again.manifest_text.as_bytes());
        let third_metadata = {
            let old = before();
            let new = after();
            native_plan::build(third.id, "1.1.0", "1.0.0", Contenido::de(b"kernel b"),
                Contenido::de(b"kernel a"), &old, &new).unwrap().metadata
        };
        let once_more = describe(&after(), &third, &third_metadata, OLD).unwrap();
        assert_ne!(once_more.manifest_text, back.manifest_text);
    }

    #[test]
    fn later_changes_survive_unless_the_update_owns_the_file() {
        let (journal, metadata) = update(&before(), &after());
        let mut active = after();
        active.insert("bin/package".into(), image(b"installed later", 0o755, 20));
        active.insert("bin/kept".into(), image(b"kept, edited", 0o755, 20));
        active.insert("bin/replaced".into(), image(b"new, edited", 0o755, 20));
        active.insert("bin/added".into(), image(b"added, edited", 0o755, 20));
        let back = describe(&active, &journal, &metadata, OLD).unwrap();
        assert_eq!(back.overwritten, ["bin/added", "bin/replaced"]);
        let result = target(&active, &back);
        assert_eq!(result["bin/package"], active["bin/package"]);
        assert_eq!(result["bin/kept"], active["bin/kept"]);
        assert_eq!(result["bin/replaced"], before()["bin/replaced"]);
        assert!(!result.contains_key("bin/added"));
    }

    #[test]
    fn an_updater_newer_than_the_update_is_kept() {
        let mut new = after();
        new.insert(UPDATER.into(), image(b"updater of b", 0o755, 9));
        let (journal, metadata) = update(&before(), &new);
        let back = describe(&new, &journal, &metadata, OLD).unwrap();
        assert_eq!(target(&new, &back)[UPDATER], before()[UPDATER]);
        let mut active = new.clone();
        active.insert(UPDATER.into(), image(b"from the catalogue", 0o755, 30));
        let back = describe(&active, &journal, &metadata, OLD).unwrap();
        assert_eq!(target(&active, &back)[UPDATER], active[UPDATER]);
        assert!(back.overwritten.is_empty());
    }

    #[test]
    fn refuses_what_it_cannot_describe_or_trust() {
        let (journal, metadata) = update(&before(), &after());
        for estado in [TxnState::Armado, TxnState::Probando, TxnState::Revertido] {
            let mut j = journal.clone();
            j.estado = estado;
            assert_eq!(describe(&after(), &j, &metadata, OLD).unwrap_err(), RevertError::NotConfirmed);
        }
        let mut other = journal.clone();
        other.kernel_anterior = Some(Contenido::de(b"another kernel"));
        assert_eq!(describe(&after(), &other, &metadata, OLD).unwrap_err(), RevertError::Evidence);
        let broken = Identity { build: "b\nversion=9.9.9", fecha: "f" };
        assert_eq!(describe(&after(), &journal, &metadata, broken).unwrap_err(), RevertError::Release);

        let mut old = before();
        old.insert("etc/was-empty".into(), image(b"", 0o644, 1));
        let mut new = after();
        new.insert("etc/was-empty".into(), image(b"no longer", 0o644, 9));
        let (journal, metadata) = update(&old, &new);
        assert_eq!(describe(&new, &journal, &metadata, OLD).unwrap_err(),
            RevertError::EmptyFile("etc/was-empty".into()));
    }
}
