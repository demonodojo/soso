//! Production permission policy for the offline v11 → v12 migration.
//!
//! v11 stores no owner or mode, so the policy is derived from where each
//! inode lives and, for regular files, from its first bytes: an ELF or a
//! `#!` script is executable. Everything belongs to root except the homes
//! named explicitly by the operator. Decisions are deterministic and
//! fail closed: an inode that no path reaches is rejected, and a hard link
//! shared between a home and the system (or between two homes) stays root's.
use crate::layout::*;
use crate::migration::ReadOnly;
use crate::{FsError, Sosofs};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use block_dev::BlockDevice;

/// Files whose contents are secrets: root-only even if a home would own them.
pub const PRIVATE_PATHS: &[&str] = &[
    "/etc/ssh_host_key",
    "/etc/ssh_host_mldsa",
    "/etc/ssh_id",
    "/etc/wifi.conf",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeOwner {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
}

impl HomeOwner {
    /// Parse `name:uid:gid`. Names are single path components; uid 0 is
    /// rejected because a home must not grant anything root already has.
    pub fn parse(spec: &str) -> Option<Self> {
        let mut it = spec.split(':');
        let (name, uid, gid) = (it.next()?, it.next()?, it.next()?);
        if it.next().is_some() || name.is_empty() || name.len() > NAME_MAX
            || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
            return None;
        }
        let uid: u32 = uid.parse().ok()?;
        let gid: u32 = gid.parse().ok()?;
        if uid == 0 { return None; }
        Some(Self { name: name.to_string(), uid, gid })
    }
}

/// What the walk learned about one inode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InodeFacts {
    /// Every absolute path that names the inode, in walk order.
    pub paths: Vec<String>,
    /// Regular file starting with `\x7fELF` or `#!`.
    pub executable: bool,
}

/// Whether a regular file starting with these bytes gets mode 0755.
pub fn is_executable(head: &[u8]) -> bool {
    head.starts_with(b"\x7fELF") || head.starts_with(b"#!")
}

/// Walk the legacy tree read-only and record paths and executability for
/// every reachable inode. Bounded by `limit` inodes; a directory reached
/// twice is corruption (v11 has no directory hard links).
pub fn classify<D: BlockDevice>(dev: &mut D, limit: usize) -> Result<BTreeMap<u64, InodeFacts>, FsError> {
    let mut fs = Sosofs::mount(ReadOnly(dev))?;
    let mut facts: BTreeMap<u64, InodeFacts> = BTreeMap::new();
    facts.insert(ROOT_INODE, InodeFacts { paths: alloc::vec![String::from("/")], executable: false });
    let mut queue = VecDeque::from([(ROOT_INODE, String::new())]);
    while let Some((dir, prefix)) = queue.pop_front() {
        for (name, child) in fs.read_dir(dir)? {
            if name == "." || name == ".." { continue; }
            let path = alloc::format!("{prefix}/{name}");
            if let Some(known) = facts.get_mut(&child) {
                if fs.stat_inode(child)?.file_type == FT_DIR { return Err(FsError::Corrupt); }
                known.paths.push(path);
                continue;
            }
            if facts.len() >= limit { return Err(FsError::NoSpace); }
            let st = fs.stat_inode(child)?;
            let executable = st.file_type == FT_FILE && {
                let size = st.size.get() as usize;
                let mut head = [0u8; 4];
                let n = size.min(4);
                fs.read_file_range(child, 0, n, &mut head)?;
                is_executable(&head[..n])
            };
            if st.file_type == FT_DIR { queue.push_back((child, path.clone())); }
            facts.insert(child, InodeFacts { paths: alloc::vec![path], executable });
        }
    }
    Ok(facts)
}

#[derive(Debug, Clone, Default)]
pub struct ProductionPolicy {
    pub homes: Vec<HomeOwner>,
}

impl ProductionPolicy {
    /// Owner of one path: the home owner for `/home/<name>` and below,
    /// otherwise root.
    fn owner_of(&self, path: &str) -> Option<&HomeOwner> {
        let rest = path.strip_prefix("/home/")?;
        let name = rest.split('/').next()?;
        self.homes.iter().find(|h| h.name == name)
    }

    /// Permissions for one inode, given the facts gathered by [`classify`].
    pub fn permissions(&self, facts: &BTreeMap<u64, InodeFacts>, ino: u64, inode: &InodeItem)
        -> Result<InodePermissions, FsError> {
        let f = facts.get(&ino).ok_or(FsError::Corrupt)?;
        self.permissions_for_facts(f, inode)
    }

    /// The fresh-image builder uses the same policy as migration, on the
    /// final virtual path rather than the host file's ownership and mode.
    pub(crate) fn permissions_for_facts(&self, f: &InodeFacts, inode: &InodeItem)
        -> Result<InodePermissions, FsError> {
        let first = f.paths.first().ok_or(FsError::Corrupt)?;
        let private = f.paths.iter().any(|p| {
            if PRIVATE_PATHS.contains(&p.as_str()) { return true; }
            let Some(name)=p.strip_prefix("/var/log/") else { return false; };
            let base=name.strip_suffix(".1").or_else(||name.strip_suffix(".2"))
                .or_else(||name.strip_suffix(".3")).unwrap_or(name);
            matches!(base,"kernel.log"|"aplicaciones.log"|"actualizaciones.log")
        });
        // One owner only if every name agrees; any disagreement keeps root.
        let owner = self.owner_of(first)
            .filter(|o| f.paths.iter().all(|p| self.owner_of(p).is_some_and(|q| q == *o)));
        let (uid, gid) = match owner {
            Some(o) if !private => (o.uid, o.gid),
            _ => (0, 0),
        };
        let is_home_root = owner.is_some() && f.paths.len() == 1
            && first.strip_prefix("/home/").is_some_and(|r| !r.contains('/'));
        let mode = match inode.file_type {
            FT_DIR if is_home_root => 0o700,
            FT_DIR => 0o755,
            FT_SYMLINK => 0o777,
            FT_FILE if private => 0o600,
            FT_FILE if f.executable => 0o755,
            FT_FILE => 0o644,
            _ => return Err(FsError::Corrupt),
        };
        Ok(InodePermissions { uid, gid, mode })
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::builder::build_image;
    use crate::migration::{prepare, publish_copy, verify_copy, OfflineV12};
    use block_dev::MemBlockDevice;

    fn image() -> MemBlockDevice {
        static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sosofs-policy-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut dev = MemBlockDevice::new(512);
        build_image(&dir, &mut dev).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let mut fs = Sosofs::mount(dev).unwrap();
        let bin = fs.mkdir(ROOT_INODE, "bin", 1).unwrap();
        fs.create_file(bin, "elf", b"\x7fELF\x02\x01rest", 1).unwrap();
        fs.create_file(bin, "script", b"#!/bin/sosh\necho", 1).unwrap();
        fs.create_file(bin, "tiny", b"#", 1).unwrap();
        fs.create_file(bin, "empty", b"", 1).unwrap();
        let etc = fs.mkdir(ROOT_INODE, "etc", 1).unwrap();
        fs.create_file(etc, "motd", b"hola", 1).unwrap();
        fs.create_file(etc, "ssh_host_key", b"secret", 1).unwrap();
        let home = fs.mkdir(ROOT_INODE, "home", 1).unwrap();
        let ana = fs.mkdir(home, "ana", 1).unwrap();
        let notes = fs.create_file(ana, "notas.txt", b"mias", 1).unwrap();
        let tool = fs.create_file(ana, "tool", b"\x7fELFx", 1).unwrap();
        fs.symlink(ana, "enlace", "notas.txt", 1).unwrap();
        let otro = fs.mkdir(home, "otro", 1).unwrap();
        fs.create_file(otro, "x", b"y", 1).unwrap();
        // Same inode in a home and in the system: must stay root's.
        fs.link(tool, bin, "compartido").unwrap();
        // Hard link inside the same home keeps the owner.
        fs.link(notes, ana, "notas2.txt").unwrap();
        fs.commit().unwrap();
        fs.into_device()
    }

    fn policy() -> ProductionPolicy {
        ProductionPolicy { homes: vec![HomeOwner::parse("ana:1000:100").unwrap()] }
    }

    #[test]
    fn parse_rejects_bad_specs() {
        assert!(HomeOwner::parse("ana:1000:100").is_some());
        for bad in ["ana:0:0", "ana:1000", "a/b:1:1", "..:1:1", ":1:1", "ana:x:1", "ana:1:1:1"] {
            assert!(HomeOwner::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn migration_applies_production_policy() {
        let mut dev = image();
        let before = dev.data().to_vec();
        let facts = classify(&mut dev, 16_384).unwrap();
        assert_eq!(dev.data(), before.as_slice(), "classify must not write");
        let p = policy();
        prepare(&mut dev, 16_384, |ino, item| p.permissions(&facts, ino, item)).unwrap();

        let mut dst = MemBlockDevice::new(dev.block_count());
        publish_copy(&mut dev, &mut dst, 16_384, |ino, item| p.permissions(&facts, ino, item)).unwrap();
        verify_copy(&mut dev, &mut dst, 16_384).unwrap();
        let mut v12 = OfflineV12::open(dst, 16_384).unwrap();
        let mut check = |path: &str, uid: u32, gid: u32, mode: u16| {
            let fs = v12.fs();
            let ino = fs.resolve(path).unwrap();
            assert_eq!(fs.inode_permissions(ino).unwrap(), InodePermissions { uid, gid, mode }, "{path}");
        };
        check("/", 0, 0, 0o755);
        check("/bin", 0, 0, 0o755);
        check("/bin/elf", 0, 0, 0o755);
        check("/bin/script", 0, 0, 0o755);
        check("/bin/tiny", 0, 0, 0o644);
        check("/bin/empty", 0, 0, 0o644);
        check("/etc/motd", 0, 0, 0o644);
        check("/etc/ssh_host_key", 0, 0, 0o600);
        check("/home", 0, 0, 0o755);
        check("/home/ana", 1000, 100, 0o700);
        check("/home/ana/notas.txt", 1000, 100, 0o644);
        check("/home/ana/notas2.txt", 1000, 100, 0o644);
        check("/home/ana/tool", 0, 0, 0o755);
        check("/home/otro", 0, 0, 0o755);
        check("/home/otro/x", 0, 0, 0o644);
        let fs = v12.fs();
        let ana = fs.resolve("/home/ana").unwrap();
        let link = fs.lookup(ana, "enlace").unwrap();
        assert_eq!(fs.inode_permissions(link).unwrap(), InodePermissions { uid: 1000, gid: 100, mode: 0o777 });
    }

    #[test]
    fn classify_respects_limit() {
        let mut dev = image();
        assert!(matches!(classify(&mut dev, 3), Err(FsError::NoSpace)));
    }
}
