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
    /// Every entry of the image by relative path ("" is the root), so a
    /// layer can find its parent directory and detect collisions.
    paths: BTreeMap<String, (u64, bool)>,
}

pub fn build_image<D: BlockDevice>(src: &Path, dev: &mut D) -> Result<BuildStats, BuildError> {
    build_image_with_layers(src, &[], dev)
}

/// Like [`build_image`], plus extra host directories mounted at relative
/// paths of the image (`("share/fixtures", dir)`). Lets generated content
/// live outside the source tree. The parent must be a directory of the base
/// tree (or of an earlier layer) and the mount path must not exist yet.
pub fn build_image_with_layers<D: BlockDevice>(
    src: &Path,
    layers: &[(&str, &Path)],
    dev: &mut D,
) -> Result<BuildStats, BuildError> {
    let mut b = Builder {
        dev,
        next_block: 2, // tras los superbloques A/B
        next_inode: ROOT_INODE,
        items: BTreeMap::new(),
        paths: BTreeMap::new(),
    };

    let root = b.alloc_inode();
    b.paths.insert(String::new(), (root, true));
    b.add_dir_tree(src, root, "")?;
    for (mount, dir) in layers {
        b.add_layer(mount, dir)?;
    }

    let tree_root = b.write_tree()?;
    let (bitmap_start, bitmap_blocks) = b.write_bitmap()?;

    let sb = Superblock {
        magic: MAGIC,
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

    fn put_dirent(&mut self, dir: u64, name: &str, child: u64) -> Result<(), BuildError> {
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

    fn add_layer(&mut self, mount: &str, dir: &Path) -> Result<(), BuildError> {
        let bad = || BuildError::Layer(format!("{mount}: invalid mount path"));
        if mount.is_empty() || mount.starts_with('/') || mount.ends_with('/') {
            return Err(bad());
        }
        if mount.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
            return Err(bad());
        }
        if !std::fs::metadata(dir)?.is_dir() {
            return Err(BuildError::Layer(format!("{mount}: {} is not a directory", dir.display())));
        }
        let (parent, name) = mount.rsplit_once('/').unwrap_or(("", mount));
        let Some(&(parent_ino, true)) = self.paths.get(parent) else {
            return Err(BuildError::Layer(format!("{mount}: parent «{parent}» is not a directory of the image")));
        };
        if self.paths.contains_key(mount) {
            return Err(BuildError::Layer(format!("{mount}: already exists in the image")));
        }
        let child = self.alloc_inode();
        self.put_dirent(parent_ino, name, child)?;
        self.paths.insert(mount.to_string(), (child, true));
        self.add_dir_tree(dir, child, mount)
    }

    fn add_dir_tree(&mut self, dir: &Path, ino: u64, rel: &str) -> Result<(), BuildError> {
        let md = std::fs::metadata(dir)?;
        let inode = InodeItem {
            file_type: FT_DIR,
            _pad: [0; 7],
            size: 0.into(),
            mtime: Self::mtime_of(&md).into(),
        };
        self.put(Key::inode(ino), inode.as_bytes());

        let mut entradas: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
        entradas.sort_by_key(|e| e.file_name());
        for entrada in entradas {
            let nombre = entrada.file_name().into_string().map_err(|n| {
                BuildError::NameTooLong(n.to_string_lossy().into_owned())
            })?;
            let tipo = entrada.file_type()?;
            if !tipo.is_dir() && !tipo.is_file() && !tipo.is_symlink() {
                return Err(BuildError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData,"unsupported special file")));
            }
            let child = self.alloc_inode();
            self.put_dirent(ino, &nombre, child)?;
            let ruta = if rel.is_empty() { nombre.clone() } else { format!("{rel}/{nombre}") };
            self.paths.insert(ruta.clone(), (child, tipo.is_dir()));
            if tipo.is_dir() {
                self.add_dir_tree(&entrada.path(), child, &ruta)?;
            } else if tipo.is_file() {
                self.add_file(&entrada.path(), child)?;
            } else {
                let target=std::fs::read_link(entrada.path())?;
                let target=target.to_str().ok_or_else(||BuildError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData,"non-UTF8 symlink")))?;
                if target.is_empty() || target.len()>SYMLINK_MAX || target.as_bytes().contains(&0) {
                    return Err(BuildError::NameTooLong(target.into()));
                }
                let md=std::fs::symlink_metadata(entrada.path())?;
                self.add_bytes(child,FT_SYMLINK,target.as_bytes(),Self::mtime_of(&md))?;
            }
        }
        Ok(())
    }

    fn add_file(&mut self, path: &Path, ino: u64) -> Result<(), BuildError> {
        let md = std::fs::metadata(path)?;
        let mut file = std::fs::File::open(path)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;

        self.add_bytes(ino,FT_FILE,&data,Self::mtime_of(&md))
    }

    fn add_bytes(&mut self,ino:u64,kind:u8,data:&[u8],mtime:u64)->Result<(),BuildError>{
        let inode = InodeItem {
            file_type: kind,
            _pad: [0; 7],
            size: (data.len() as u64).into(),
            mtime: mtime.into(),
        };
        self.put(Key::inode(ino), inode.as_bytes());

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
    fn layer_rejects_collisions_and_bad_paths() {
        let base = tmp("base");
        std::fs::create_dir_all(base.join("share/prueba")).unwrap();
        std::fs::write(base.join("fichero"), b"x").unwrap();
        let capa = tmp("capa");
        for mount in ["share/prueba", "/share/x", "share/", "", "share/../x", "falta/x", "fichero/x"] {
            let mut dev = MemBlockDevice::new(256);
            let r = build_image_with_layers(&base, &[(mount, capa.as_path())], &mut dev);
            assert!(matches!(r, Err(BuildError::Layer(_))), "{mount}: {r:?}");
        }
        let mut dev = MemBlockDevice::new(256);
        let r = build_image_with_layers(&base, &[("share/a", capa.as_path()), ("share/a", capa.as_path())], &mut dev);
        assert!(matches!(r, Err(BuildError::Layer(_))));
        for d in [base, capa] { std::fs::remove_dir_all(d).unwrap(); }
    }
}
