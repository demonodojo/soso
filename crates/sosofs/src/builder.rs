//! Construcción de imágenes sosofs desde un directorio del host (mkfs).
//! Solo con feature `std`.
//!
//! Estrategia: asignación lineal de bloques (bump), items ordenados en un
//! BTreeMap y árbol construido de abajo arriba con hojas al ~85 % para
//! dejar hueco a la fase de escritura.

use crate::layout::*;
use block_dev::{BLOCK_SIZE, Block, BlockDevice};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::time::UNIX_EPOCH;
use zerocopy::IntoBytes;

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
    dev: &'d mut D,
    next_block: u64,
    next_inode: u64,
    items: BTreeMap<Key, [u8; ITEM_PAYLOAD]>,
    /// Overlay layers: (mount path relative to the image root, host dir).
    layers: Vec<(String, std::path::PathBuf)>,
    /// Directories written so far, by relative path, to check that every
    /// layer ended up mounted.
    dirs: std::collections::BTreeSet<String>,
    policy: Option<&'d crate::policy::ProductionPolicy>,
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
    let magic = if policy.is_some() { MAGIC_V12 } else { MAGIC };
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
        dev,
        next_block: 2, // tras los superbloques A/B
        next_inode: ROOT_INODE,
        items: BTreeMap::new(),
        layers: validated,
        dirs: Default::default(),
        policy,
    };

    let root = b.alloc_inode();
    b.add_dir_tree(src, root, "")?;
    for (mount, _) in &b.layers {
        if !b.dirs.contains(mount) {
            let parent = mount.rsplit_once('/').map_or("", |(p, _)| p);
            return Err(BuildError::Layer(format!("{mount}: parent «{parent}» is not a directory of the image")));
        }
    }

    let tree_root = b.write_tree()?;
    let (bitmap_start, bitmap_blocks) = b.write_bitmap()?;

    if policy.is_some() { b.dev.flush().map_err(|_| BuildError::Device)?; }
    let sb = Superblock {
        magic,
        crc: 0.into(),
        generation: 1.into(),
        block_count: b.dev.block_count().into(),
        tree_root: tree_root.into(),
        bitmap_start: bitmap_start.into(),
        bitmap_blocks: (bitmap_blocks as u32).into(),
        next_inode: b.next_inode.into(),
    };
    let mut block: Block = [0; BLOCK_SIZE];
    sb.write_to_block(&mut block);
    b.dev.write_block(0, &block).map_err(|_| BuildError::Device)?;
    b.dev.write_block(1, &block).map_err(|_| BuildError::Device)?;
    b.dev.flush().map_err(|_| BuildError::Device)?;

    Ok(BuildStats {
        inodes: b.next_inode - 1,
        blocks_used: b.next_block,
        block_count: b.dev.block_count(),
    })
}

impl<'d, D: BlockDevice> Builder<'d, D> {
    fn alloc_inode(&mut self) -> u64 {
        let ino = self.next_inode;
        self.next_inode += 1;
        ino
    }

    fn alloc_blocks(&mut self, n: u64) -> Result<u64, BuildError> {
        if self.next_block + n > self.dev.block_count() {
            return Err(BuildError::DiskFull);
        }
        let start = self.next_block;
        self.next_block += n;
        Ok(start)
    }

    fn put(&mut self, key: Key, payload: &[u8]) {
        let mut buf = [0u8; ITEM_PAYLOAD];
        buf[..payload.len()].copy_from_slice(payload);
        self.items.insert(key, buf);
    }

    fn put_inode(&mut self, ino: u64, inode: &InodeItem, rel: &str, executable: bool)
        -> Result<(), BuildError> {
        let mut payload = [0; ITEM_PAYLOAD];
        payload[..inode.as_bytes().len()].copy_from_slice(inode.as_bytes());
        if let Some(policy) = self.policy {
            let facts = crate::policy::InodeFacts {
                paths: vec![format!("/{rel}")], executable,
            };
            let perms = policy.permissions_for_facts(&facts, inode)
                .map_err(|_| BuildError::InvalidV12)?;
            if !perms.encode(&mut payload) { return Err(BuildError::InvalidV12); }
        }
        self.put(Key::inode(ino), &payload);
        Ok(())
    }

    fn put_dirent(&mut self, dir: u64, name: &str, child: u64) -> Result<(), BuildError> {
        if self.policy.is_some() && name == crate::permissions::V12_WHITEOUT_DIR {
            return Err(BuildError::InvalidV12);
        }
        if name.len() > NAME_MAX {
            return Err(BuildError::NameTooLong(name.into()));
        }
        let mut de = DirentItem {
            child: child.into(),
            name_len: name.len() as u8,
            _pad: [0; 7],
            name: [0; NAME_MAX],
        };
        de.name[..name.len()].copy_from_slice(name.as_bytes());
        // Sondeo lineal por si dos nombres colisionan en el hash.
        let mut off = name_hash(name.as_bytes());
        while self.items.contains_key(&Key { inode: dir, kind: KIND_DIRENT, offset: off }) {
            off = off.wrapping_add(1);
        }
        self.put(Key { inode: dir, kind: KIND_DIRENT, offset: off }, de.as_bytes());
        Ok(())
    }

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
        let inode = InodeItem {
            file_type: FT_DIR,
            _pad: [0; 7],
            size: 0.into(),
            mtime: Self::mtime_of(&md).into(),
        };
        self.put_inode(ino, &inode, rel, false)?;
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
            let child = self.alloc_inode();
            self.put_dirent(ino, &nombre, child)?;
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
                self.add_bytes(child,FT_SYMLINK,target.as_bytes(),Self::mtime_of(&md),&ruta)?;
            }
        }
        Ok(())
    }

    fn add_file(&mut self, path: &Path, ino: u64, rel: &str) -> Result<(), BuildError> {
        let md = std::fs::metadata(path)?;
        let mut file = std::fs::File::open(path)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;

        self.add_bytes(ino,FT_FILE,&data,Self::mtime_of(&md),rel)
    }

    fn add_bytes(&mut self,ino:u64,kind:u8,data:&[u8],mtime:u64,rel:&str)->Result<(),BuildError>{
        let inode = InodeItem {
            file_type: kind,
            _pad: [0; 7],
            size: (data.len() as u64).into(),
            mtime: mtime.into(),
        };
        let executable=kind==FT_FILE && (data.starts_with(b"\x7fELF") || data.starts_with(b"#!"));
        self.put_inode(ino,&inode,rel,executable)?;

        let max = EXTENT_MAX_BLOCKS as usize * BLOCK_SIZE;
        for (i, trozo) in data.chunks(max).enumerate() {
            let nblocks = trozo.len().div_ceil(BLOCK_SIZE) as u64;
            let start = self.alloc_blocks(nblocks)?;
            let mut padded = vec![0u8; nblocks as usize * BLOCK_SIZE];
            padded[..trozo.len()].copy_from_slice(trozo);
            for (j, bloque) in padded.chunks(BLOCK_SIZE).enumerate() {
                self.dev
                    .write_block(start + j as u64, bloque.try_into().unwrap())
                    .map_err(|_| BuildError::Device)?;
            }
            let ext = ExtentItem {
                start_block: start.into(),
                block_count: (nblocks as u32).into(),
                crc: crate::crc32c(&padded).into(),
            };
            self.put(
                Key { inode: ino, kind: KIND_EXTENT, offset: (i * max) as u64 },
                ext.as_bytes(),
            );
        }
        Ok(())
    }

    // ---- construcción del árbol, de hojas a raíz ----

    fn write_node(
        &mut self,
        level: u8,
        entries: &[(Key, Vec<u8>)],
        entry_size: usize,
    ) -> Result<u64, BuildError> {
        let block = self.alloc_blocks(1)?;
        let mut buf: Block = [0; BLOCK_SIZE];
        let hdr = NodeHeader {
            crc: 0.into(),
            generation: 1.into(),
            expected_block: block.into(),
            level,
            _pad: 0,
            nkeys: (entries.len() as u16).into(),
            _pad2: [0; 8],
        };
        buf[..NODE_HEADER_SIZE].copy_from_slice(hdr.as_bytes());
        for (i, (key, payload)) in entries.iter().enumerate() {
            let off = NODE_HEADER_SIZE + i * entry_size;
            buf[off..off + DiskKey::SIZE].copy_from_slice(DiskKey::from_key(*key).as_bytes());
            buf[off + DiskKey::SIZE..off + DiskKey::SIZE + payload.len()]
                .copy_from_slice(payload);
        }
        let crc = crate::crc32c(&buf[4..]);
        buf[0..4].copy_from_slice(&crc.to_le_bytes());
        self.dev.write_block(block, &buf).map_err(|_| BuildError::Device)?;
        Ok(block)
    }

    fn write_tree(&mut self) -> Result<u64, BuildError> {
        // Hojas al ~85 % de capacidad: hueco para inserciones futuras.
        let leaf_fill = LEAF_CAP * 85 / 100;
        let int_fill = INT_CAP * 85 / 100;

        let items: Vec<(Key, Vec<u8>)> = self
            .items
            .iter()
            .map(|(k, v)| (*k, v.to_vec()))
            .collect();

        // Nivel 0.
        let mut nivel: Vec<(Key, u64)> = Vec::new(); // (clave mínima, bloque)
        for grupo in items.chunks(leaf_fill.max(1)) {
            let min_key = grupo[0].0;
            let block = self.write_node(0, grupo, LEAF_ENTRY)?;
            nivel.push((min_key, block));
        }
        if nivel.is_empty() {
            let block = self.write_node(0, &[], LEAF_ENTRY)?;
            return Ok(block);
        }

        // Niveles internos hasta quedar una sola raíz.
        let mut level = 1u8;
        while nivel.len() > 1 {
            let mut siguiente = Vec::new();
            let entradas: Vec<(Key, Vec<u8>)> = nivel
                .iter()
                .map(|(k, b)| (*k, b.to_le_bytes().to_vec()))
                .collect();
            for grupo in entradas.chunks(int_fill.max(2)) {
                let min_key = grupo[0].0;
                let block = self.write_node(level, grupo, INT_ENTRY)?;
                siguiente.push((min_key, block));
            }
            nivel = siguiente;
            level += 1;
        }
        Ok(nivel[0].1)
    }

    fn write_bitmap(&mut self) -> Result<(u64, u64), BuildError> {
        let block_count = self.dev.block_count();
        let bitmap_blocks = block_count.div_ceil(BLOCK_SIZE as u64 * 8);
        let start = self.alloc_blocks(bitmap_blocks)?;
        // Todo lo asignado hasta ahora (incluido el propio bitmap) está usado.
        let usados = self.next_block;
        for b in 0..bitmap_blocks {
            let mut buf: Block = [0; BLOCK_SIZE];
            for bit in 0..(BLOCK_SIZE * 8) {
                let bloque = b * BLOCK_SIZE as u64 * 8 + bit as u64;
                if bloque < usados {
                    buf[bit / 8] |= 1 << (bit % 8);
                }
            }
            self.dev.write_block(start + b, &buf).map_err(|_| BuildError::Device)?;
        }
        Ok((start, bitmap_blocks))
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
