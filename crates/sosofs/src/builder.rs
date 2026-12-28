//! Construcción de imágenes sosofs desde un directorio del host (mkfs).
//! Solo con feature `std`.
//!
//! Aquí sólo se recorre el directorio y sus capas; quien escribe el formato es
//! `image`, el mismo código que usa el instalador dentro de soso.

use crate::layout::*;
use crate::image::{ImageError, ImageWriter};
use block_dev::{BLOCK_SIZE, BlockDevice};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::time::UNIX_EPOCH;

#[derive(Debug)]
pub enum BuildError {
    Io(std::io::Error),
    Device,
    DiskFull,
    NameTooLong(String),
    /// A layer's mount path is invalid, its parent is not a directory of
    /// the base tree, or something already exists there.
    Layer(String),
    /// A v12 build requires an unused destination and valid permission policy.
    InvalidV12,
}

impl From<ImageError> for BuildError {
    fn from(e: ImageError) -> Self {
        match e {
            ImageError::Device => BuildError::Device,
            ImageError::DiskFull => BuildError::DiskFull,
            ImageError::NameTooLong => BuildError::NameTooLong(String::new()),
            ImageError::Invalid => BuildError::InvalidV12,
            ImageError::Source => BuildError::Io(std::io::Error::other("a file changed while it was read")),
        }
    }
}

impl From<std::io::Error> for BuildError {
    fn from(e: std::io::Error) -> Self {
        BuildError::Io(e)
    }
}

#[derive(Debug)]
pub struct BuildStats {
    pub inodes: u64,
    pub blocks_used: u64,
    pub block_count: u64,
}

struct Builder<'d, D: BlockDevice> {
    img: ImageWriter<'d, D>,
    /// Overlay layers: (mount path relative to the image root, host dir).
    layers: Vec<(String, std::path::PathBuf)>,
    /// Directories written so far, by relative path, to check that every
    /// layer ended up mounted.
    dirs: std::collections::BTreeSet<String>,
}

pub fn build_image<D: BlockDevice>(src: &Path, dev: &mut D) -> Result<BuildStats, BuildError> {
    build_image_with_layers(src, &[], dev)
}

/// Like [`build_image`], plus host directories overlaid at relative paths of
/// the image (`("share/fixtures", dir)`), so generated content can live
/// outside the source tree. A layer is merged with whatever the base tree
/// (or an earlier layer) has at that path: directories are joined and, for
/// the same name, the later layer wins. The parent of the mount path must be
/// a directory of the resulting image.
pub fn build_image_with_layers<D: BlockDevice>(
    src: &Path,
    layers: &[(&str, &Path)],
    dev: &mut D,
) -> Result<BuildStats, BuildError> {
    build_format(src, layers, dev, None)
}

/// Build a new v12 image directly, with no intermediate v11 publication.
/// The destination must be fresh. The caller must exclusively own it.
pub fn build_v12_image_with_layers<D: BlockDevice>(
    src: &Path,
    layers: &[(&str, &Path)],
    dev: &mut D,
    policy: &crate::policy::ProductionPolicy,
) -> Result<BuildStats, BuildError> {
    build_format(src, layers, dev, Some(policy))
}

fn build_format<D: BlockDevice>(
    src: &Path, layers: &[(&str, &Path)], dev: &mut D,
    policy: Option<&crate::policy::ProductionPolicy>,
) -> Result<BuildStats, BuildError> {
    let mut validated = Vec::new();
    for (mount, dir) in layers {
        let bad = || BuildError::Layer(format!("{mount}: invalid mount path"));
        if mount.is_empty() || mount.starts_with('/') || mount.ends_with('/')
            || mount.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
            return Err(bad());
        }
        if !std::fs::metadata(dir)?.is_dir() {
            return Err(BuildError::Layer(format!("{mount}: {} is not a directory", dir.display())));
        }
        validated.push((mount.to_string(), dir.to_path_buf()));
    }
    let bitmap_blocks = dev.block_count().div_ceil(BLOCK_SIZE as u64 * 8);
    if dev.block_count() < 4 || u32::try_from(bitmap_blocks).is_err() {
        return Err(BuildError::DiskFull);
    }
    if policy.is_some() {
        // Never overwrite an existing or interrupted filesystem. Publish
        // a fence before data, and no usable superblock until data is durable.
        let mut block = [0; BLOCK_SIZE];
        for slot in 0..2 {
            dev.read_block(slot, &mut block).map_err(|_| BuildError::Device)?;
            if block.iter().any(|b| *b != 0) { return Err(BuildError::InvalidV12); }
        }
        block[..8].copy_from_slice(&MAGIC_MIGRATING);
        for slot in 0..2 {
            dev.write_block(slot, &block).map_err(|_| BuildError::Device)?;
        }
        dev.flush().map_err(|_| BuildError::Device)?;
    }
    let mut b = Builder {
        img: ImageWriter::new(&mut *dev, policy)?,
        layers: validated,
        dirs: Default::default(),
    };

    let root = b.img.alloc_inode();
    b.add_dir_tree(src, root, "")?;
    for (mount, _) in &b.layers {
        if !b.dirs.contains(mount) {
            let parent = mount.rsplit_once('/').map_or("", |(p, _)| p);
            return Err(BuildError::Layer(format!("{mount}: parent «{parent}» is not a directory of the image")));
        }
    }

    let done = b.img.finish()?;
    dev.write_block(0, &done.superblock).map_err(|_| BuildError::Device)?;
    dev.write_block(1, &done.superblock).map_err(|_| BuildError::Device)?;
    dev.flush().map_err(|_| BuildError::Device)?;

    Ok(BuildStats {
        inodes: done.inodes,
        blocks_used: done.blocks_used,
        block_count: dev.block_count(),
    })
}

impl<'d, D: BlockDevice> Builder<'d, D> {
    fn mtime_of(md: &std::fs::Metadata) -> u64 {
        md.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs())
    }

    /// Host directories that contribute to image directory `rel`, in
    /// precedence order (base first, then each layer).
    fn sources(&self, base: &Path, rel: &str) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let join = |root: &Path, sub: &str| if sub.is_empty() { root.to_path_buf() } else { root.join(sub) };
        let b = join(base, rel);
        if std::fs::metadata(&b).is_ok_and(|m| m.is_dir()) { out.push(b); }
        for (mount, dir) in &self.layers {
            let sub = if rel == mount { Some("") } else {
                rel.strip_prefix(mount.as_str()).and_then(|r| r.strip_prefix('/'))
            };
            if let Some(sub) = sub {
                let d = join(dir, sub);
                if std::fs::metadata(&d).is_ok_and(|m| m.is_dir()) { out.push(d); }
            }
        }
        out
    }

    /// Write directory `rel` (inode `ino`) as the union of its sources.
    /// `base` is the root of the base tree.
    fn add_dir_tree(&mut self, base: &Path, ino: u64, rel: &str) -> Result<(), BuildError> {
        let sources = self.sources(base, rel);
        let first = sources.first().ok_or_else(|| BuildError::Layer(format!("{rel}: no source directory")))?;
        let md = std::fs::metadata(first)?;
        self.img.put_dir(ino, rel, Self::mtime_of(&md))?;
        self.dirs.insert(rel.to_string());

        // Name -> (host path, file type); later sources override earlier ones.
        let mut entradas: BTreeMap<String, (std::path::PathBuf, std::fs::FileType)> = BTreeMap::new();
        for src in &sources {
            for entrada in std::fs::read_dir(src)? {
                let entrada = entrada?;
                let nombre = entrada.file_name().into_string().map_err(|n| {
                    BuildError::NameTooLong(n.to_string_lossy().into_owned())
                })?;
                entradas.insert(nombre, (entrada.path(), entrada.file_type()?));
            }
        }
        // A layer mounted right below this directory is an entry too.
        let below: Vec<String> = self.layers.iter()
            .filter(|(m, _)| m.rsplit_once('/').map_or("", |(p, _)| p) == rel)
            .map(|(m, _)| m.rsplit('/').next().unwrap_or(m).to_string())
            .collect();
        for nombre in below {
            let mount = if rel.is_empty() { nombre.clone() } else { format!("{rel}/{nombre}") };
            let dir = self.layers.iter().rev().find(|(m, _)| *m == mount).map(|(_, d)| d.clone());
            if let Some(dir) = dir {
                let ft = std::fs::metadata(&dir)?.file_type();
                if entradas.get(&nombre).is_none_or(|(_, t)| !t.is_dir()) {
                    entradas.insert(nombre, (dir, ft));
                }
            }
        }
        for (nombre, (path, tipo)) in entradas {
            if !tipo.is_dir() && !tipo.is_file() && !tipo.is_symlink() {
                return Err(BuildError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData,"unsupported special file")));
            }
            let child = self.img.alloc_inode();
            self.img.put_dirent(ino, &nombre, child).map_err(|e| match e {
                ImageError::NameTooLong => BuildError::NameTooLong(nombre.clone()),
                e => e.into(),
            })?;
            let ruta = if rel.is_empty() { nombre.clone() } else { format!("{rel}/{nombre}") };
            if tipo.is_dir() {
                self.add_dir_tree(base, child, &ruta)?;
            } else if tipo.is_file() {
                self.add_file(&path, child, &ruta)?;
            } else {
                let target=std::fs::read_link(&path)?;
                let target=target.to_str().ok_or_else(||BuildError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData,"non-UTF8 symlink")))?;
                if target.is_empty() || target.len()>SYMLINK_MAX || target.as_bytes().contains(&0) {
                    return Err(BuildError::NameTooLong(target.into()));
                }
                let md=std::fs::symlink_metadata(&path)?;
                self.img.put_bytes(child,FT_SYMLINK,&ruta,Self::mtime_of(&md),target.as_bytes())?;
            }
        }
        Ok(())
    }

    fn add_file(&mut self, path: &Path, ino: u64, rel: &str) -> Result<(), BuildError> {
        let md = std::fs::metadata(path)?;
        let mut file = std::fs::File::open(path)?;
        let mut failed = None;
        let written = self.img.put_file(ino, FT_FILE, rel, Self::mtime_of(&md), md.len(), &mut |out| {
            file.read_exact(out).map_err(|e| { failed = Some(e); ImageError::Source })
        });
        match failed {
            Some(e) => Err(e.into()),
            None => Ok(written?),
        }
    }
}

#[cfg(test)]
mod layer_tests {
    use super::*;
    use crate::Sosofs;
    use block_dev::MemBlockDevice;

    fn tmp(tag: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("sosofs-layer-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn fresh_v12_matches_production_policy_and_refuses_existing_image() {
        use crate::migration::{OfflineV12,check_v12,publish_copy};
        use crate::policy::{ProductionPolicy,HomeOwner,classify};
        let base=tmp("fresh-v12");
        let layer=tmp("fresh-v12-layer");
        for d in ["etc","bin","home/ana","share"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        std::fs::write(base.join("etc/ssh_host_key"),b"secret").unwrap();
        std::fs::write(base.join("bin/init"),b"\x7fELFtest").unwrap();
        std::fs::write(base.join("home/ana/notes"),b"private notes").unwrap();
        std::fs::write(layer.join("tool"),b"#!/bin/sosh\n").unwrap();
        let layers=[("share/tools",layer.as_path())];
        let policy=ProductionPolicy{homes:vec![HomeOwner::parse("ana:1000:100").unwrap()]};
        let mut direct=MemBlockDevice::new(256);
        build_v12_image_with_layers(&base,&layers,&mut direct,&policy).unwrap();
        assert!(Sosofs::mount(direct.clone()).is_err());
        assert_eq!(check_v12(direct.clone(),1024).unwrap().unreferenced_blocks,0);
        let before=direct.data().to_vec();
        assert!(matches!(build_v12_image_with_layers(&base,&layers,&mut direct,&policy),
            Err(BuildError::InvalidV12)));
        assert_eq!(direct.data(),before.as_slice());
        let mut legacy=MemBlockDevice::new(256);
        build_image_with_layers(&base,&layers,&mut legacy).unwrap();
        let facts=classify(&mut legacy,1024).unwrap();
        let mut migrated=MemBlockDevice::new(256);
        publish_copy(&mut legacy,&mut migrated,1024,|ino,st|policy.permissions(&facts,ino,st)).unwrap();
        let mut fresh=OfflineV12::open(direct,1024).unwrap();
        let mut old=OfflineV12::open(migrated,1024).unwrap();
        for path in ["/","/etc/ssh_host_key","/bin/init","/home/ana","/home/ana/notes","/share/tools/tool"] {
            let a=fresh.fs().resolve(path).unwrap();
            let b=old.fs().resolve(path).unwrap();
            assert_eq!(fresh.fs().inode_permissions(a).unwrap(),old.fs().inode_permissions(b).unwrap(),"{path}");
            if fresh.fs().stat_inode(a).unwrap().file_type==FT_FILE {
                assert_eq!(fresh.fs().read_file(a).unwrap(),old.fs().read_file(b).unwrap(),"{path}");
            }
        }
        for d in [base,layer] {std::fs::remove_dir_all(d).unwrap();}
    }

    #[test]
    fn fresh_v12_failed_build_is_fenced() {
        let base=tmp("fresh-v12-full");
        std::fs::write(base.join("big"),vec![1u8;8*BLOCK_SIZE]).unwrap();
        let mut disk=MemBlockDevice::new(4);
        assert!(build_v12_image_with_layers(&base,&[],&mut disk,
            &crate::policy::ProductionPolicy::default()).is_err());
        assert_eq!(&disk.data()[..8],&MAGIC_MIGRATING);
        assert_eq!(&disk.data()[BLOCK_SIZE..BLOCK_SIZE+8],&MAGIC_MIGRATING);
        assert!(Sosofs::mount(disk.clone()).is_err());
        assert!(crate::migration::check_v12(disk,1024).is_err());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn layer_is_mounted_without_touching_the_base_tree() {
        let base = tmp("base");
        std::fs::create_dir_all(base.join("share/otro")).unwrap();
        std::fs::write(base.join("share/otro/a"), b"base").unwrap();
        let capa = tmp("capa");
        std::fs::create_dir_all(capa.join("v1/bin")).unwrap();
        std::fs::write(capa.join("v1/bin/demo"), b"capa").unwrap();
        let mut dev = MemBlockDevice::new(256);
        build_image_with_layers(&base, &[("share/prueba", capa.as_path())], &mut dev).unwrap();
        assert!(!base.join("share/prueba").exists(), "the base tree must stay untouched");
        let mut fs = Sosofs::mount(dev).unwrap();
        let ino = fs.resolve("/share/prueba/v1/bin/demo").unwrap();
        assert_eq!(fs.read_file(ino).unwrap(), b"capa");
        let ino = fs.resolve("/share/otro/a").unwrap();
        assert_eq!(fs.read_file(ino).unwrap(), b"base");
        let share = fs.resolve("/share").unwrap();
        let names: Vec<_> = fs.read_dir(share).unwrap().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["otro", "prueba"]);
        for d in [base, capa] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn layer_merges_with_the_base_and_wins_on_conflicts() {
        let base = tmp("base");
        std::fs::create_dir_all(base.join("share/cat/pkg/1.0.0")).unwrap();
        std::fs::write(base.join("share/cat/pkg/1.0.0/paquete.txt"), b"publicado").unwrap();
        std::fs::write(base.join("share/cat/indice.txt"), b"viejo").unwrap();
        std::fs::write(base.join("share/cat/conflicto"), b"fichero").unwrap();
        let capa = tmp("capa");
        std::fs::create_dir_all(capa.join("pkg/1.0.1")).unwrap();
        std::fs::write(capa.join("pkg/1.0.1/paquete.txt"), b"nuevo").unwrap();
        std::fs::write(capa.join("indice.txt"), b"regenerado").unwrap();
        std::fs::create_dir_all(capa.join("conflicto")).unwrap();
        let before = std::fs::read(base.join("share/cat/indice.txt")).unwrap();
        let mut dev = MemBlockDevice::new(256);
        build_image_with_layers(&base, &[("share/cat", capa.as_path())], &mut dev).unwrap();
        assert_eq!(std::fs::read(base.join("share/cat/indice.txt")).unwrap(), before);
        let mut fs = Sosofs::mount(dev).unwrap();
        let leer = |fs: &mut Sosofs<MemBlockDevice>, p: &str| {
            let ino = fs.resolve(p).unwrap();
            fs.read_file(ino).unwrap()
        };
        assert_eq!(leer(&mut fs, "/share/cat/pkg/1.0.0/paquete.txt"), b"publicado");
        assert_eq!(leer(&mut fs, "/share/cat/pkg/1.0.1/paquete.txt"), b"nuevo");
        assert_eq!(leer(&mut fs, "/share/cat/indice.txt"), b"regenerado");
        let conflicto = fs.resolve("/share/cat/conflicto").unwrap();
        assert_eq!(fs.stat_inode(conflicto).unwrap().file_type, FT_DIR);
        let pkg = fs.resolve("/share/cat/pkg").unwrap();
        let names: Vec<_> = fs.read_dir(pkg).unwrap().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["1.0.0", "1.0.1"]);
        for d in [base, capa] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn layer_rejects_bad_paths_and_missing_parents() {
        let base = tmp("base");
        std::fs::create_dir_all(base.join("share")).unwrap();
        std::fs::write(base.join("fichero"), b"x").unwrap();
        let capa = tmp("capa");
        for mount in ["/share/x", "share/", "", "share/../x", "a//b", "falta/x", "fichero/x"] {
            let mut dev = MemBlockDevice::new(256);
            let r = build_image_with_layers(&base, &[(mount, capa.as_path())], &mut dev);
            assert!(matches!(r, Err(BuildError::Layer(_))), "{mount}: {r:?}");
        }
        let mut dev = MemBlockDevice::new(256);
        let no_dir = base.join("fichero");
        let r = build_image_with_layers(&base, &[("share/x", no_dir.as_path())], &mut dev);
        assert!(matches!(r, Err(BuildError::Layer(_))));
        for d in [base, capa] { std::fs::remove_dir_all(d).unwrap(); }
    }
}
