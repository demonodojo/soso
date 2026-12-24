//! Importación atómica de modelos en un volumen sosomfs montado (no_std).

use crate::catalog::Catalog;
use crate::fs::{write_image, write_super_raw, FsError};
use crate::layout::*;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use block_dev::{BlockDevice, BlockError, BLOCK_SIZE};
use crc::{CRC_32_ISCSI, Crc};
use sosomodel::index::TensorIndex;
use sosomodel::layout::{INDEX_FILE, MANIFEST_FILE, SHARDS_DIR};
use sosomodel::manifest::Manifest;

const CRC32C: Crc<u32> = Crc::<u32>::new(&CRC_32_ISCSI);

/// Bloques reservados para el catálogo (LBA 2..=65).
pub const CATALOG_RESERVED_BLOCKS: u64 = 64;

fn crc32c(data: &[u8]) -> u32 {
    CRC32C.checksum(data)
}

fn align_bytes(len: usize, align: u8) -> usize {
    let a = match align {
        ALIGN_HUGE_2M => 2 * 1024 * 1024,
        ALIGN_GPU_DMA_64K => 64 * 1024,
        ALIGN_PAGE_4K => 4096,
        _ => 64,
    };
    (len + a - 1) & !(a - 1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportError {
    Io,
    Exists,
    InProgress,
    NoSession,
    NoSpace,
    CatalogTooLarge,
    InvalidName,
    InvalidPath,
    MissingManifest,
    MissingIndex,
    InvalidManifest,
    NotFound,
}

impl From<BlockError> for ImportError {
    fn from(e: BlockError) -> Self {
        if e == BlockError::NoSpace { Self::NoSpace } else { Self::Io }
    }
}

impl ImportError {
    pub fn to_errno(self) -> i64 {
        match self {
            ImportError::Io => -5, // EIO
            ImportError::Exists => -17, // EEXIST
            ImportError::NotFound => -2, // ENOENT
            ImportError::InProgress => -16, // EBUSY
            ImportError::NoSession => -22, // EINVAL
            ImportError::NoSpace => -28, // ENOSPC
            ImportError::CatalogTooLarge => -27, // EFBIG
            ImportError::InvalidName | ImportError::InvalidPath | ImportError::MissingManifest
            | ImportError::MissingIndex | ImportError::InvalidManifest => -22,
        }
    }
}

/// Primer LBA libre tras los datos ya asignados.
pub fn next_free_lba(sb: &Superblock, catalog: &Catalog) -> u64 {
    let mut free = sb.data_start;
    for m in &catalog.models {
        for s in &m.shards {
            for e in &s.extents {
                let end = e.start_lba.saturating_add(e.block_count);
                if end > free {
                    free = end;
                }
            }
        }
    }
    // `publish_catalog` puede dejar el catálogo entre los datos.
    free.max(sb.catalog_bucket_root.saturating_add(sb.catalog_blocks))
}

/// Mayor hueco `[inicio, fin)` que no usan los modelos de `catalogs` ni el
/// catálogo vivo. Tras borrar un modelo puede no estar al final.
fn largest_gap(sb: &Superblock, catalogs: &[&Catalog]) -> (u64, u64) {
    let mut used: Vec<(u64, u64)> = catalogs
        .iter()
        .flat_map(|c| &c.models)
        .flat_map(|m| &m.shards)
        .flat_map(|s| &s.extents)
        .map(|e| (e.start_lba, e.start_lba.saturating_add(e.block_count)))
        .collect();
    used.push((sb.catalog_bucket_root, sb.catalog_bucket_root.saturating_add(sb.catalog_blocks)));
    used.push((sb.total_blocks, sb.total_blocks));
    used.sort_unstable();
    let mut best = (sb.total_blocks, sb.total_blocks);
    let mut free = sb.data_start;
    for (start, end) in used {
        if start > free && start - free > best.1 - best.0 {
            best = (free, start);
        }
        free = free.max(end);
    }
    best
}

/// Dónde escribir un catálogo de `blocks` bloques sin pisar el vivo ni los
/// datos de ningún modelo, tampoco los del que se está borrando.
fn catalog_place(sb: &Superblock, old: &Catalog, new: &Catalog, blocks: u64) -> Option<u64> {
    let live = (sb.catalog_bucket_root, sb.catalog_bucket_root.checked_add(sb.catalog_blocks)?);
    for start in [SUPERBLOCK_SLOTS, live.1] {
        let end = start.checked_add(blocks)?;
        if end <= sb.data_start && (end <= live.0 || start >= live.1) {
            return Some(start);
        }
    }
    let (start, end) = largest_gap(sb, &[old, new]);
    (end - start >= blocks).then(|| end - blocks)
}

/// Publica `new` en lugar de `old` sin tocar nada de lo que hace falta para
/// seguir leyendo `old`: catálogo en otro sitio, `flush`, y sólo entonces el
/// superbloque alterno. Un corte en cualquier punto deja uno de los dos.
///
/// Con `ImportError::Io` no se sabe cuál quedó: no se debe volver a escribir
/// hasta montar de nuevo.
pub(crate) fn publish_catalog<D: BlockDevice>(
    dev: &mut D,
    sb: &Superblock,
    old: &Catalog,
    new: &Catalog,
) -> Result<Superblock, ImportError> {
    let bytes = new.serialize();
    let blocks = (bytes.len() as u64).div_ceil(BLOCK_SIZE as u64).max(1);
    let mut next = *sb;
    next.generation = sb.generation.checked_add(1).ok_or(ImportError::CatalogTooLarge)?;
    next.catalog_bucket_root = catalog_place(sb, old, new, blocks).ok_or(ImportError::NoSpace)?;
    next.catalog_blocks = blocks;
    // Lo que el montaje estricto rechazaría dejaría la máquina sin modelos.
    crate::fs::validate_single(&next, new, dev.block_count())
        .map_err(|_| ImportError::InvalidManifest)?;
    let io = ImportError::from;
    crate::catalog::write_catalog_blocks(dev, next.catalog_bucket_root, &bytes).map_err(io)?;
    dev.flush().map_err(io)?;
    write_super_raw(dev, next.generation % SUPERBLOCK_SLOTS, &next).map_err(io)?;
    dev.flush().map_err(io)?;
    Ok(next)
}

/// Borra un modelo del catálogo; su espacio queda para el siguiente import.
pub fn remove_model<D: BlockDevice>(
    dev: &mut D,
    sb: &Superblock,
    catalog: &Catalog,
    name: &str,
) -> Result<(Superblock, Catalog), ImportError> {
    let mut new = catalog.clone();
    new.models.retain(|m| m.name != name);
    if new.models.len() == catalog.models.len() {
        return Err(ImportError::NotFound);
    }
    let next = publish_catalog(dev, sb, catalog, &new)?;
    Ok((next, new))
}

/// Reduce `total_blocks` si no hay datos más allá del nuevo tope.
pub fn shrink_superblock(
    sb: &mut Superblock,
    catalog: &Catalog,
    new_blocks: u64,
) -> Result<(), ImportError> {
    if new_blocks >= sb.total_blocks {
        return Ok(());
    }
    let used = next_free_lba(sb, catalog);
    if used > new_blocks {
        return Err(ImportError::NoSpace);
    }
    sb.total_blocks = new_blocks;
    if sb.volume_count > 0 {
        sb.volumes[0].block_count = new_blocks;
    }
    Ok(())
}

/// Amplía `total_blocks` si la partición es mayor (sin subir generación).
pub fn grow_superblock(sb: &mut Superblock, partition_blocks: u64) {
    if partition_blocks > sb.total_blocks {
        sb.total_blocks = partition_blocks;
        if sb.volume_count > 0 {
            sb.volumes[0].block_count = partition_blocks;
        }
    }
}

/// Persiste el superbloque ampliado en el **slot alterno**, con la generación
/// siguiente. El que está vivo no se toca.
///
/// AVERÍA: esto escribía los DOS slots con la misma generación, y encima
/// empezando por el que estaba vivo. Los superbloques A/B existen justo para
/// que una escritura a medias no deje el volumen sin ninguna copia buena, y así
/// la primera escritura ya destruía la única válida: cualquier corte, sector
/// malo o fallo del USB en ese momento deja el volumen **sin superbloque** y el
/// montaje siguiente da `Corrupt`. Y no es un caso raro: el kernel llama a
/// `grow` en el primer arranque de cada pendrive live recién flasheado, porque
/// la partición 3 siempre queda un poco más grande que la imagen.
///
/// Con el commit alterno, un fallo en cualquier punto deja intacto el
/// superbloque anterior y `mount_with_cache` —que se queda con la generación
/// más alta de las válidas— vuelve a él. Es la misma disciplina que sosofs.
pub fn commit_grow<D: BlockDevice>(dev: &mut D, sb: &Superblock) -> Result<(), BlockError> {
    let mut nuevo = *sb;
    nuevo.generation = sb.generation.wrapping_add(1);
    let slot = nuevo.generation % SUPERBLOCK_SLOTS;
    write_super_raw(dev, slot, &nuevo)?;
    dev.flush()
}

fn cache_policy_for(rel: &str) -> u8 {
    if rel == MANIFEST_FILE || rel == INDEX_FILE {
        CACHE_PIN
    } else if rel.starts_with(SHARDS_DIR) && rel.ends_with(".tensor") {
        CACHE_STREAM
    } else {
        CACHE_NORMAL
    }
}

fn align_for(len: usize, cache_policy: u8) -> u8 {
    if len >= 2 * 1024 * 1024 {
        ALIGN_HUGE_2M
    } else if cache_policy == CACHE_STREAM {
        ALIGN_GPU_DMA_64K
    } else {
        ALIGN_PAGE_4K
    }
}

fn flags_for_shard(index: &TensorIndex, rel: &str) -> u16 {
    let shard_name = rel.strip_prefix(&format!("{SHARDS_DIR}/")).unwrap_or(rel);
    let mut flags = 0u16;
    if let Some(ent) = index.entries.iter().find(|e| e.shard == shard_name) {
        if ent.quant == sosomodel::layout::QUANT_Q4_K {
            flags |= FLAG_TILE_Q4;
        } else if ent.quant == sosomodel::layout::QUANT_Q8_0 {
            flags |= FLAG_TILE_Q8;
        }
    }
    flags
}

fn write_payload<D: BlockDevice>(dev: &mut D, start: u64, data: &[u8]) -> Result<(), BlockError> {
    for (i, chunk) in data.chunks(BLOCK_SIZE).enumerate() {
        let mut buf = [0u8; BLOCK_SIZE];
        buf[..chunk.len()].copy_from_slice(chunk);
        dev.write_block(start + i as u64, &buf)?;
    }
    Ok(())
}

fn write_shard_file<D: BlockDevice>(
    dev: &mut D,
    rel_path: &str,
    data: &[u8],
    cache_policy: u8,
    align_requirement: u8,
    flags: u16,
    prefetch_bytes: u32,
    start_lba: u64,
) -> Result<ShardEntry, BlockError> {
    let padded_len = align_bytes(data.len(), align_requirement);
    let mut seg_buf = vec![0u8; SEGMENT_SIZE];
    let mut shard_crc = sosomodel::Crc32cDigest::new();
    let mut extents = Vec::new();
    let mut off = 0usize;
    while off < padded_len {
        let seg_len = SEGMENT_SIZE.min(padded_len - off);
        let buf = &mut seg_buf[..seg_len];
        buf.fill(0);
        let avail = data.len().saturating_sub(off).min(seg_len);
        if avail > 0 {
            buf[..avail].copy_from_slice(&data[off..off + avail]);
        }
        let seg_crc = crc32c(buf);
        shard_crc.update(buf);
        write_payload(dev, start_lba + (off / BLOCK_SIZE) as u64, buf)?;
        extents.push(Extent {
            volume_id: 0,
            start_lba: start_lba + (off / BLOCK_SIZE) as u64,
            block_count: ((seg_len + BLOCK_SIZE - 1) / BLOCK_SIZE) as u64,
            segment_crc32c: seg_crc,
            stripe_width: 0,
            stripe_index: 0,
        });
        off += seg_len;
    }
    Ok(ShardEntry {
        rel_path: String::from(rel_path),
        byte_len: padded_len as u64,
        extents,
        prefetch_next_lba: 0,
        prefetch_bytes,
        cache_policy,
        align_requirement,
        flags,
        shard_crc32c: shard_crc.finalize(),
    })
}

/// Reserva bloques al final del volumen (crece hacia abajo).
#[derive(Clone, Copy, Debug)]
pub struct ScratchRegion {
    pub start_lba: u64,
    pub blocks: u64,
}

pub fn scratch_alloc(
    scratch_floor: &mut u64,
    size_bytes: u64,
) -> Result<ScratchRegion, ImportError> {
    if size_bytes == 0 {
        return Err(ImportError::InvalidPath);
    }
    let blocks = size_bytes.div_ceil(BLOCK_SIZE as u64);
    if blocks > *scratch_floor {
        return Err(ImportError::NoSpace);
    }
    *scratch_floor -= blocks;
    Ok(ScratchRegion {
        start_lba: *scratch_floor,
        blocks,
    })
}

pub fn scratch_write<D: BlockDevice>(
    dev: &mut D,
    region: ScratchRegion,
    offset: u64,
    data: &[u8],
) -> Result<(), ImportError> {
    if offset + data.len() as u64 > region.blocks * BLOCK_SIZE as u64 {
        return Err(ImportError::InvalidPath);
    }
    let start = region.start_lba + offset / BLOCK_SIZE as u64;
    let skip = (offset % BLOCK_SIZE as u64) as usize;
    if skip != 0 {
        return Err(ImportError::InvalidPath);
    }
    write_payload(dev, start, data).map_err(ImportError::from)
}

pub fn scratch_read<D: BlockDevice>(
    dev: &mut D,
    region: ScratchRegion,
    offset: u64,
    out: &mut [u8],
) -> Result<(), ImportError> {
    if offset + out.len() as u64 > region.blocks * BLOCK_SIZE as u64 {
        return Err(ImportError::InvalidPath);
    }
    if offset % BLOCK_SIZE as u64 != 0 || out.len() % BLOCK_SIZE != 0 {
        return Err(ImportError::InvalidPath);
    }
    let mut lba = region.start_lba + offset / BLOCK_SIZE as u64;
    for chunk in out.chunks_mut(BLOCK_SIZE) {
        let mut block = [0u8; BLOCK_SIZE];
        dev.read_block(lba, &mut block).map_err(|_| ImportError::Io)?;
        chunk.copy_from_slice(&block);
        lba += 1;
    }
    Ok(())
}

/// Sesión de import: escribe shards y commitea catálogo + generación.
pub struct ImportSession {
    model_name: String,
    sb: Superblock,
    catalog: Catalog,
    next_lba: u64,
    scratch_floor: u64,
    shards: Vec<ShardEntry>,
    lba_by_path: BTreeMap<String, u64>,
    manifest_bytes: Option<Vec<u8>>,
    index_bytes: Option<Vec<u8>>,
    scratch: Option<ScratchRegion>,
    stream_failed: bool,
}

impl ImportSession {
    pub fn begin(
        sb: Superblock,
        catalog: Catalog,
        name: &str,
    ) -> Result<Self, ImportError> {
        if name.is_empty() || name.len() > NAME_MAX {
            return Err(ImportError::InvalidName);
        }
        if name.contains('/') {
            return Err(ImportError::InvalidName);
        }
        if catalog.find_model(name).is_some() {
            return Err(ImportError::Exists);
        }
        let (next_lba, scratch_floor) = largest_gap(&sb, &[&catalog]);
        Ok(Self {
            model_name: String::from(name),
            sb,
            catalog,
            next_lba,
            scratch_floor,
            shards: Vec::new(),
            lba_by_path: BTreeMap::new(),
            manifest_bytes: None,
            index_bytes: None,
            scratch: None,
            stream_failed: false,
        })
    }

    pub fn scratch_floor(&self) -> u64 {
        self.scratch_floor
    }

    pub fn scratch_alloc(&mut self, size_bytes: u64) -> Result<ScratchRegion, ImportError> {
        if self.scratch.is_some() {
            return Err(ImportError::InProgress);
        }
        let region = scratch_alloc(&mut self.scratch_floor, size_bytes)?;
        if self.next_lba > self.scratch_floor {
            return Err(ImportError::NoSpace);
        }
        self.scratch = Some(region);
        Ok(region)
    }

    pub fn scratch_free(&mut self) {
        if let Some(r) = self.scratch.take() {
            self.scratch_floor = r.start_lba + r.blocks;
        }
    }

    pub fn scratch_region(&self) -> Option<ScratchRegion> {
        self.scratch
    }

    pub fn put_file<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        rel_path: &str,
        data: &[u8],
    ) -> Result<(), ImportError> {
        if self.stream_failed { return Err(ImportError::Io); }
        if rel_path.is_empty() || rel_path.contains("..") {
            return Err(ImportError::InvalidPath);
        }
        let cache_policy = cache_policy_for(rel_path);
        let align_requirement = align_for(data.len(), cache_policy);
        let padded_len = align_bytes(data.len(), align_requirement);
        let blocks = (padded_len + BLOCK_SIZE - 1) / BLOCK_SIZE;
        if self.next_lba + blocks as u64 > self.scratch_floor {
            return Err(ImportError::NoSpace);
        }
        let start_lba = self.next_lba;
        let flags = if let Some(ref idx) = self.index_bytes {
            if let Ok(index) = TensorIndex::parse(idx) {
                flags_for_shard(&index, rel_path)
            } else {
                0
            }
        } else {
            0
        };
        let prefetch_bytes = 0u32;
        let shard = write_shard_file(
            dev,
            rel_path,
            data,
            cache_policy,
            align_requirement,
            flags,
            prefetch_bytes,
            start_lba,
        )
        .map_err(ImportError::from)?;
        self.lba_by_path.insert(String::from(rel_path), start_lba);
        if rel_path == MANIFEST_FILE {
            self.manifest_bytes = Some(data.to_vec());
        } else if rel_path == INDEX_FILE {
            self.index_bytes = Some(data.to_vec());
        }
        self.next_lba += blocks as u64;
        self.shards.push(shard);
        Ok(())
    }

    /// Stream a payload file (not manifest/index) from an exact-read
    /// callback. Only one 4 KiB data buffer and the extent metadata are
    /// retained here. The callback must fill every requested byte or
    /// return an error; no callback is invoked for alignment padding.
    /// The caller still supplies manifest/index through put_file.
    ///
    /// Does not flush or publish a catalog. On any failure this import
    /// session is fenced; abort the enclosing device transaction too.
    /// Atomic publication requires a device with the appropriate flush
    /// transaction contract (e.g. the experimental pool streaming view).
    pub fn put_file_stream<D, F>(
        &mut self,
        dev: &mut D,
        rel_path: &str,
        len: usize,
        mut read_exact: F,
    ) -> Result<(), ImportError>
    where
        D: BlockDevice,
        F: FnMut(&mut [u8]) -> Result<(), ImportError>,
    {
        if self.stream_failed { return Err(ImportError::Io); }
        let result = self.put_file_stream_inner(dev, rel_path, len, &mut read_exact);
        if result.is_err() { self.stream_failed = true; }
        result
    }

    fn put_file_stream_inner<D, F>(
        &mut self, dev: &mut D, rel_path: &str, len: usize, read_exact: &mut F,
    ) -> Result<(), ImportError>
    where
        D: BlockDevice,
        F: FnMut(&mut [u8]) -> Result<(), ImportError>,
    {
        if len == 0 || rel_path.len() > PATH_MAX || rel_path.contains("..")
            || rel_path.contains(['\\', '\0'])
            || !rel_path.split('/').all(|c| !c.is_empty() && c != ".")
            || rel_path == MANIFEST_FILE || rel_path == INDEX_FILE
            || self.lba_by_path.contains_key(rel_path)
        {
            return Err(ImportError::InvalidPath);
        }
        let cache_policy = cache_policy_for(rel_path);
        let align_requirement = align_for(len, cache_policy);
        let alignment = match align_requirement {
            ALIGN_HUGE_2M => 2 * 1024 * 1024,
            ALIGN_GPU_DMA_64K => 64 * 1024,
            _ => BLOCK_SIZE,
        };
        let padded_len = len.checked_add(alignment - 1)
            .ok_or(ImportError::NoSpace)? & !(alignment - 1);
        let blocks = u64::try_from(padded_len / BLOCK_SIZE)
            .map_err(|_| ImportError::NoSpace)?;
        let end = self.next_lba.checked_add(blocks).ok_or(ImportError::NoSpace)?;
        if end > self.scratch_floor || end > dev.block_count() {
            return Err(ImportError::NoSpace);
        }
        let segments = padded_len.div_ceil(SEGMENT_SIZE);
        // The serialized catalog has a u16 extent count and a fixed
        // reserved area. Reject an impossible single shard before I/O.
        if segments > u16::MAX as usize
            || segments > CATALOG_RESERVED_BLOCKS as usize * BLOCK_SIZE / 28
        {
            return Err(ImportError::CatalogTooLarge);
        }
        let mut extents = Vec::new();
        extents.try_reserve_exact(segments).map_err(|_| ImportError::NoSpace)?;
        let flags = self.index_bytes.as_ref()
            .and_then(|bytes| TensorIndex::parse(bytes).ok())
            .map_or(0, |index| flags_for_shard(&index, rel_path));
        let start = self.next_lba;
        let mut shard_crc = sosomodel::Crc32cDigest::new();
        let mut offset = 0usize;
        let mut block = [0; BLOCK_SIZE];
        while offset < padded_len {
            let segment_start = offset;
            let segment_end = offset + SEGMENT_SIZE.min(padded_len - offset);
            let mut segment_crc = CRC32C.digest();
            while offset < segment_end {
                block.fill(0);
                let n = len.saturating_sub(offset).min(BLOCK_SIZE);
                if n != 0 { read_exact(&mut block[..n])?; }
                segment_crc.update(&block);
                shard_crc.update(&block);
                dev.write_block(start + (offset / BLOCK_SIZE) as u64, &block)
                    .map_err(ImportError::from)?;
                offset += BLOCK_SIZE;
            }
            extents.push(Extent {
                volume_id: 0,
                start_lba: start + (segment_start / BLOCK_SIZE) as u64,
                block_count: ((segment_end - segment_start) / BLOCK_SIZE) as u64,
                segment_crc32c: segment_crc.finalize(),
                stripe_width: 0,
                stripe_index: 0,
            });
        }
        self.shards.push(ShardEntry {
            rel_path: String::from(rel_path),
            byte_len: padded_len as u64,
            extents,
            prefetch_next_lba: 0,
            prefetch_bytes: 0,
            cache_policy,
            align_requirement,
            flags,
            shard_crc32c: shard_crc.finalize(),
        });
        self.lba_by_path.insert(String::from(rel_path), start);
        self.next_lba = end;
        Ok(())
    }

    fn apply_prefetch(&mut self, manifest: &Manifest) {
        let tam = |rel: &str| -> u32 {
            self.shards
                .iter()
                .find(|s| s.rel_path == rel)
                .map(|s| s.byte_len.min(u32::MAX as u64) as u32)
                .unwrap_or(0)
        };
        let mut prefetch_map: BTreeMap<String, (String, u32)> = BTreeMap::new();
        for pf in &manifest.prefetch {
            let chain: Vec<String> = pf
                .shards
                .iter()
                .map(|s| format!("{SHARDS_DIR}/{s}"))
                .collect();
            for i in 0..chain.len().saturating_sub(1) {
                let bytes = tam(&chain[i + 1]);
                if bytes == 0 {
                    continue;
                }
                prefetch_map.insert(chain[i].clone(), (chain[i + 1].clone(), bytes));
            }
        }
        for shard in &mut self.shards {
            if let Some((next_path, bytes)) = prefetch_map.get(&shard.rel_path) {
                shard.prefetch_next_lba = self.lba_by_path.get(next_path).copied().unwrap_or(0);
                shard.prefetch_bytes = *bytes;
            }
        }
    }

    fn refresh_flags_from_index(&mut self) {
        let Some(ref idx) = self.index_bytes else {
            return;
        };
        let Ok(index) = TensorIndex::parse(idx) else {
            return;
        };
        for shard in &mut self.shards {
            shard.flags = flags_for_shard(&index, &shard.rel_path);
        }
    }

    /// Nombre del modelo y rutas de sus ficheros, en el orden del catálogo.
    pub fn pending(&self) -> (&str, impl Iterator<Item = &str>) {
        (&self.model_name, self.shards.iter().map(|s| s.rel_path.as_str()))
    }

    /// Comprueba que el modelo está completo y devuelve su entrada.
    fn finish(&mut self) -> Result<ModelEntry, ImportError> {
        if self.stream_failed { return Err(ImportError::Io); }
        let manifest_bytes = self
            .manifest_bytes
            .as_ref()
            .ok_or(ImportError::MissingManifest)?;
        let manifest = Manifest::parse(manifest_bytes).map_err(|_| ImportError::InvalidManifest)?;
        if manifest.name != self.model_name {
            return Err(ImportError::InvalidManifest);
        }
        if self.index_bytes.is_none() {
            return Err(ImportError::MissingIndex);
        }
        self.refresh_flags_from_index();
        self.apply_prefetch(&manifest);

        let manifest_lba = self
            .lba_by_path
            .get(MANIFEST_FILE)
            .copied()
            .unwrap_or(0);
        let index_lba = self.lba_by_path.get(INDEX_FILE).copied().unwrap_or(0);
        let manifest_blocks = self
            .shards
            .iter()
            .find(|s| s.rel_path == MANIFEST_FILE)
            .map(|s| s.extents.iter().map(|e| e.block_count).sum())
            .unwrap_or(0);
        let index_blocks = self
            .shards
            .iter()
            .find(|s| s.rel_path == INDEX_FILE)
            .map(|s| s.extents.iter().map(|e| e.block_count).sum())
            .unwrap_or(0);

        Ok(ModelEntry {
            name: self.model_name.clone(),
            manifest_lba,
            manifest_blocks,
            index_lba,
            index_blocks,
            shards: core::mem::take(&mut self.shards),
        })
    }

    /// Como `commit`, pero un corte no puede dejar el volumen sin catálogo, y
    /// el catálogo no está limitado a la zona reservada (ver `publish_catalog`).
    pub fn commit_atomic<D: BlockDevice>(mut self, dev: &mut D) -> Result<(Superblock, Catalog), ImportError> {
        let entry = self.finish()?;
        let mut new = self.catalog.clone();
        new.models.push(entry);
        let sb = publish_catalog(dev, &self.sb, &self.catalog, &new)?;
        Ok((sb, new))
    }

    pub fn commit<D: BlockDevice>(mut self, dev: &mut D) -> Result<(Superblock, Catalog), ImportError> {
        let entry = self.finish()?;
        self.catalog.models.push(entry);

        let cat_bytes = self.catalog.serialize();
        let cat_blocks = (cat_bytes.len() + BLOCK_SIZE - 1) / BLOCK_SIZE;
        if cat_blocks as u64 > CATALOG_RESERVED_BLOCKS {
            return Err(ImportError::CatalogTooLarge);
        }

        self.sb.generation = self.sb.generation.saturating_add(1);
        write_image(dev, &self.catalog, &self.sb).map_err(|_| ImportError::Io)?;
        Ok((self.sb, self.catalog))
    }

    pub fn abort(self) {}
}

/// Recarga superbloque y catálogo desde disco (tras commit o grow).
pub fn reload_mounted<V: crate::volume_set::VolumeSet>(
    vol: &mut V,
    sb_out: &mut Superblock,
    catalog_out: &mut Catalog,
    catalog_blocks_out: &mut u64,
) -> Result<(), FsError> {
    let mut best: Option<Superblock> = None;
    for slot in 0..SUPERBLOCK_SLOTS {
        if let Ok(sb) = crate::fs::read_super_raw(vol, slot) {
            if best.as_ref().is_none_or(|b| sb.generation > b.generation) {
                best = Some(sb);
            }
        }
    }
    let sb = best.ok_or(FsError::Corrupt)?;
    let mut catalog_bytes = Vec::with_capacity((sb.catalog_blocks as usize) * BLOCK_SIZE);
    for i in 0..sb.catalog_blocks {
        let mut buf = [0u8; BLOCK_SIZE];
        vol.read_lba(sb.catalog_bucket_root + i, &mut buf)
            .map_err(|_| FsError::Io)?;
        catalog_bytes.extend_from_slice(&buf);
    }
    *catalog_out = Catalog::parse(&catalog_bytes).map_err(|_| FsError::Corrupt)?;
    *sb_out = sb;
    *catalog_blocks_out = sb.catalog_blocks;
    Ok(())
}


#[cfg(test)]
mod publish_tests {
    use super::*;
    use crate::fs::{FsError, Sosomfs};
    use crate::volume_set::SingleDev;
    use block_dev::{Block, MemBlockDevice};

    /// Falla a partir de la escritura número `writes`, como un corte.
    struct Cut<'a> { disk: &'a mut MemBlockDevice, writes: usize }
    impl BlockDevice for Cut<'_> {
        fn block_count(&self) -> u64 { self.disk.block_count() }
        fn read_block(&mut self, b: u64, out: &mut Block) -> Result<(), BlockError> { self.disk.read_block(b, out) }
        fn write_block(&mut self, b: u64, data: &Block) -> Result<(), BlockError> {
            self.writes = self.writes.checked_sub(1).ok_or(BlockError::Io)?;
            self.disk.write_block(b, data)
        }
        fn flush(&mut self) -> Result<(), BlockError> { self.disk.flush() }
    }

    fn entry(name: &str, start: u64, blocks: u64) -> ModelEntry {
        ModelEntry { name: name.into(), manifest_lba: 0, manifest_blocks: 0, index_lba: 0, index_blocks: 0,
            shards: vec![ShardEntry { rel_path: "shards/x".into(), byte_len: blocks * BLOCK_SIZE as u64,
                extents: vec![Extent { volume_id: 0, start_lba: start, block_count: blocks,
                    segment_crc32c: crc32c(&vec![name.as_bytes()[0]; blocks as usize * BLOCK_SIZE]),
                    stripe_width: 0, stripe_index: 0 }],
                prefetch_next_lba: 0, prefetch_bytes: 0, cache_policy: CACHE_NORMAL,
                align_requirement: ALIGN_PAGE_4K, flags: 0, shard_crc32c: 0 }] }
    }

    /// `reserved` bloques para catálogo; modelos a, b y c seguidos.
    fn volume(reserved: u64) -> (MemBlockDevice, Superblock, Catalog) {
        let (blocks, data) = (256, 2 + reserved);
        let mut disk = MemBlockDevice::new(blocks);
        let catalog = Catalog { models: vec![entry("a", data, 4), entry("b", data + 4, 200), entry("c", data + 204, 4)] };
        for m in &catalog.models {
            let e = m.shards[0].extents[0];
            for b in 0..e.block_count {
                disk.write_block(e.start_lba + b, &[m.name.as_bytes()[0]; BLOCK_SIZE]).unwrap();
            }
        }
        let sb = Superblock { generation: 1, block_size: BLOCK_SIZE as u32, total_blocks: blocks,
            catalog_bucket_count: 1, catalog_bucket_root: 2, data_start: data, volume_count: 1,
            catalog_blocks: 1, volumes: [VolumeDesc { volume_id: 0, device_slot: 0, start_lba: 0, block_count: blocks }; 16] };
        write_image(&mut disk, &catalog, &sb).unwrap();
        (disk, sb, catalog)
    }

    fn copy(disk: &mut MemBlockDevice) -> MemBlockDevice {
        let mut out = MemBlockDevice::new(disk.block_count());
        let mut b = [0; BLOCK_SIZE];
        for i in 0..disk.block_count() { disk.read_block(i, &mut b).unwrap(); out.write_block(i, &b).unwrap(); }
        out
    }

    /// Monta como el kernel y lee entero cada modelo; devuelve sus nombres.
    fn names(disk: &mut MemBlockDevice) -> String {
        let mut fs = Sosomfs::mount_checked_single(SingleDev::new(copy(disk)), 16).unwrap();
        let catalog = fs.catalog_ref().clone();
        for m in &catalog.models {
            for s in &m.shards {
                let mut data = vec![0; s.byte_len as usize];
                fs.read_range_checked(s, 0, &mut data).unwrap();
            }
        }
        catalog.models.iter().map(|m| m.name.as_str()).collect()
    }

    #[test]
    fn a_cut_leaves_the_old_catalog_or_the_new_one() {
        // Con sitio en la zona reservada, y sin él: entre los datos.
        for reserved in [8, 1] {
            let (mut disk, sb, catalog) = volume(reserved);
            for writes in 0.. {
                let mut trial = copy(&mut disk);
                let done = remove_model(&mut Cut { disk: &mut trial, writes }, &sb, &catalog, "b").is_ok();
                assert_eq!(names(&mut trial), if done { "ac" } else { "abc" }, "{writes} escrituras");
                if done { assert!(writes >= 2); break; }
            }
        }
    }

    #[test]
    fn removed_space_is_reused_and_nothing_else_is_touched() {
        for reserved in [8, 1] {
            let (mut disk, mut sb, mut catalog) = volume(reserved);
            for round in 0..5u8 {
                (sb, catalog) = remove_model(&mut disk, &sb, &catalog, "b").unwrap();
                assert_eq!(names(&mut disk), "ac");
                let session = ImportSession::begin(sb, catalog.clone(), "b").unwrap();
                assert!(session.scratch_floor - session.next_lba >= 198, "vuelta {round}");
                let start = session.next_lba;
                for b in 0..198 { disk.write_block(start + b, &[b'b'; BLOCK_SIZE]).unwrap(); }
                let mut new = catalog.clone();
                new.models.push(entry("b", start, 198));
                sb = publish_catalog(&mut disk, &sb, &catalog, &new).unwrap();
                catalog = new;
                assert_eq!(names(&mut disk), "acb");
            }
        }
    }

    #[test]
    fn live_ranges_drop_a_removed_model_once_settled() {
        use crate::reclaim::{live_ranges, settle};
        for reserved in [8, 1] {
            let (mut disk, sb, catalog) = volume(reserved);
            let data = sb.data_start;
            assert_eq!(live_ranges(&mut disk).unwrap().last(), Some(&(data, 208)).filter(|_| reserved == 8)
                .or(Some(&(0, data + 208))));
            let (sb, catalog) = remove_model(&mut disk, &sb, &catalog, "b").unwrap();
            let holds = |disk: &mut MemBlockDevice, b: u64| live_ranges(disk).unwrap().iter()
                .any(|&(s, n)| (s..s + n).contains(&b));
            // The older superblock can still lead to it.
            assert!(holds(&mut disk, data + 100));
            settle(&mut disk, &sb, &catalog).unwrap();
            assert!(!holds(&mut disk, data + 100));
            // What is not listed can be lost without anyone noticing.
            let live = live_ranges(&mut disk).unwrap();
            for b in (0..disk.block_count()).filter(|b| !live.iter().any(|&(s, n)| (s..s + n).contains(b))) {
                disk.write_block(b, &[0; BLOCK_SIZE]).unwrap();
            }
            assert_eq!(names(&mut disk), "ac");
            // Nor by whoever has to start from the older superblock.
            let newest = (sb.generation + 1) % SUPERBLOCK_SLOTS;
            disk.write_block(newest, &[0; BLOCK_SIZE]).unwrap();
            assert_eq!(names(&mut disk), "ac");
        }
    }

    #[test]
    fn live_ranges_need_a_sound_current_catalog() {
        use crate::reclaim::live_ranges;
        assert_eq!(live_ranges(&mut MemBlockDevice::new(16)), Err(FsError::SinSuperbloque));
        let (mut disk, sb, catalog) = volume(8);
        let (sb, _) = remove_model(&mut disk, &sb, &catalog, "b").unwrap();
        // A lost older catalog does not matter; the current one does.
        disk.write_block(2, &[0xff; BLOCK_SIZE]).unwrap();
        assert!(live_ranges(&mut disk).is_ok());
        disk.write_block(sb.catalog_bucket_root, &[0xff; BLOCK_SIZE]).unwrap();
        assert_eq!(live_ranges(&mut disk), Err(FsError::Corrupt));
    }

    #[test]
    fn rejects_unknown_models_and_what_would_not_mount() {
        let (mut disk, sb, catalog) = volume(8);
        assert!(matches!(remove_model(&mut disk, &sb, &catalog, "z"), Err(ImportError::NotFound)));
        for bad in [entry("a", 230, 4), entry("..", 230, 4), entry("d", 60, 4), entry("d", 254, 4)] {
            let mut new = catalog.clone();
            new.models.push(bad);
            assert!(matches!(publish_catalog(&mut disk, &sb, &catalog, &new), Err(ImportError::InvalidManifest)));
        }
        assert_eq!(names(&mut disk), "abc");
        // Se puede borrar hasta el último.
        let (mut sb, mut catalog) = (sb, catalog);
        for name in ["a", "b", "c"] { (sb, catalog) = remove_model(&mut disk, &sb, &catalog, name).unwrap(); }
        assert_eq!(names(&mut disk), "");
        assert_eq!(largest_gap(&sb, &[&catalog]), (sb.data_start, sb.total_blocks));
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use block_dev::MemBlockDevice;

    fn empty_import(blocks: u64) -> ImportSession {
        let sb = Superblock {
            generation: 1, block_size: BLOCK_SIZE as u32, total_blocks: blocks,
            catalog_bucket_count: 1, catalog_bucket_root: 2, data_start: 66,
            volume_count: 1, catalog_blocks: 1,
            volumes: [VolumeDesc { volume_id: 0, device_slot: 0,
                start_lba: 0, block_count: blocks }; 16],
        };
        ImportSession::begin(sb, Catalog { models: Vec::new() }, "fixture").unwrap()
    }

    #[test]
    fn stream_matches_slice_writer_across_segment_and_alignment_padding() {
        let len = SEGMENT_SIZE + 17;
        let blocks = 3000;
        let mut disk = MemBlockDevice::new(blocks);
        let mut session = empty_import(blocks);
        let input: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let mut offset = 0;
        session.put_file_stream(&mut disk, "shards/data.tensor", len, |out| {
            assert!(out.len() <= BLOCK_SIZE);
            out.copy_from_slice(&input[offset..offset + out.len()]);
            offset += out.len();
            Ok(())
        }).unwrap();
        assert_eq!(offset, len);
        let actual = &session.shards[0];
        let mut reference_disk = MemBlockDevice::new(blocks);
        let expected = write_shard_file(
            &mut reference_disk, "shards/data.tensor", &input,
            CACHE_STREAM, ALIGN_HUGE_2M, 0, 0, 66,
        ).unwrap();
        assert_eq!(actual, &expected);
        assert_eq!(actual.extents.len(), 2);
        let mut a = [0; BLOCK_SIZE];
        let mut b = [0; BLOCK_SIZE];
        for lba in 66..session.next_lba {
            disk.read_block(lba, &mut a).unwrap();
            reference_disk.read_block(lba, &mut b).unwrap();
            assert_eq!(a, b);
        }
        let tail = 66 + SEGMENT_BLOCKS;
        disk.read_block(tail, &mut a).unwrap();
        assert!(a[17..].iter().all(|&b| b == 0));
    }

    #[test]
    fn stream_short_source_fences_catalog_commit() {
        let mut disk = MemBlockDevice::new(128);
        let mut session = empty_import(128);
        let mut calls = 0;
        assert_eq!(session.put_file_stream(&mut disk, "shards/data.bin", BLOCK_SIZE + 1, |out| {
            calls += 1;
            if calls == 2 { return Err(ImportError::Io); }
            out.fill(0x71);
            Ok(())
        }), Err(ImportError::Io));
        assert_eq!(calls, 2);
        assert!(session.shards.is_empty());
        assert_eq!(session.next_lba, 66);
        assert_eq!(session.put_file(&mut disk, MANIFEST_FILE, b"ignored"), Err(ImportError::Io));
        assert!(matches!(session.commit(&mut disk), Err(ImportError::Io)));
        let mut block = [0xff; BLOCK_SIZE];
        disk.read_block(0, &mut block).unwrap();
        assert_eq!(block, [0; BLOCK_SIZE]);
    }

    #[test]
    fn stream_rejects_bad_geometry_and_paths_before_source_read() {
        let mut disk = MemBlockDevice::new(128);
        for (path, len, error) in [
            ("../bad", 1, ImportError::InvalidPath),
            ("manifest.som", 1, ImportError::InvalidPath),
            ("shards/empty", 0, ImportError::InvalidPath),
            ("shards/huge", usize::MAX, ImportError::NoSpace),
            ("shards/full", 100 * BLOCK_SIZE, ImportError::NoSpace),
        ] {
            let mut session = empty_import(128);
            assert_eq!(session.put_file_stream(&mut disk, path, len, |_| {
                panic!("source read before admission");
            }), Err(error));
            assert_eq!(session.next_lba, 66);
        }
    }
}
