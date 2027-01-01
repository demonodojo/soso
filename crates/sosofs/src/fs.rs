//! Montaje y camino de lectura de sosofs. Nada se devuelve sin verificar
//! su checksum.

use crate::layout::*;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use block_dev::{BLOCK_SIZE, Block, BlockDevice};
use zerocopy::FromBytes;

/// Cuántos búferes de nodo se guardan para reutilizar.
///
/// La profundidad del árbol acota cuántos hacen falta a la vez, así que más
/// que esto sería retener memoria por si acaso.
const NODOS_POOL: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    Io,
    NoValidSuperblock,
    /// Checksum inválido en un nodo del árbol o un extent de datos.
    BadChecksum { block: u64 },
    /// Un nodo no está en el bloque en el que dice vivir.
    MisplacedNode { block: u64 },
    NotFound,
    NotADir,
    NotAFile,
    NameTooLong,
    NoSpace,
    Exists,
    DirNotEmpty,
    Corrupt,
    SymlinkLoop,
    /// A live immutable-image reservation protects the inode or name.
    ReadOnly,
}

pub struct Sosofs<D: BlockDevice> {
    pub(crate) dev: D,
    /// Último superbloque comprometido.
    pub(crate) sb: Superblock,
    /// Raíz de trabajo: puede ir por delante de `sb` dentro de una transacción.
    pub(crate) tree_root: u64,
    /// Cuántos nodos del árbol se han leído desde que se montó.
    ///
    /// Diagnóstico, no contabilidad: es el equivalente un nivel por encima de
    /// lo que `SYS_IOSTAT` cuenta en el dispositivo, y existe porque
    /// [N-012](../../../docs/self-improvement/native/N-012.md) necesitaba
    /// saber **cuántas** lecturas hace un `stat` antes de decidir si el coste
    /// está en cada lectura o en el número de ellas. Adivinarlo desde fuera ya
    /// costó tres pasos.
    nodos_leidos: u64,
    /// Búferes de nodo reutilizables.
    ///
    /// `read_node` pedía un `Box<Block>` nuevo —4 KiB— en cada lectura, y en
    /// soso eso no es barato: el asignador del kernel audita cada reserva
    /// recorriendo su tabla de bloques vivos, así que **cada `alloc` cuesta
    /// O(reservas vivas)**. Medido en el guest: quitar esa auditoría hacía un
    /// `stat` 4× más rápido, y este pool ataca el mismo coste desde el lado
    /// que sí es nuestro — pidiendo menos.
    ///
    /// Devolver un búfer al pool es **opcional**: quien no lo haga simplemente
    /// lo libera como antes. Por eso no hay forma de corromper nada
    /// olvidándose, sólo de no ganar.
    nodos_libres: Vec<Box<Block>>,
    pub(crate) next_inode: u64,
    /// Derived child -> parents index, see `parents.rs`.
    pub(crate) parents: crate::parents::ParentIndex,
    /// Asignación de la generación en construcción (se muta al asignar/liberar).
    pub(crate) bitmap: alloc::vec::Vec<u8>,
    /// Asignación de la generación comprometida: nada marcado aquí puede
    /// reutilizarse hasta después del próximo commit (regla de oro CoW).
    pub(crate) frozen: alloc::vec::Vec<u8>,
    /// A converted root that is not accredited yet. Every published
    /// superblock carries it, so that any later boot can still return to v11.
    pub(crate) conversion: Option<crate::convert::Record>,
    /// Blocks of the v11 generation (same layout as `bitmap`, or empty). They
    /// are never allocated while the conversion can still be undone, even
    /// though v12 may consider them free.
    pub(crate) pinned: Vec<u8>,
    pub(crate) dirty: bool,
    /// A v12 I/O failure may have published a generation. Never retry
    /// using the old frozen bitmap; require a fresh mount.
    pub(crate) write_fenced: bool,
    pub(crate) alloc_hint: u64,
    // Mount-local immutable image guards. Sorted, deduplicated inode
    // identities, not path prefixes. Never persisted to the volume.
    pub(crate) frozen_image_inodes: Vec<u64>,
    pub(crate) pinned_image_ancestors: Vec<u64>,
    pub(crate) physical_limits: Vec<crate::permissions::OverlayMountTable>,
    // Authenticated external policy, independent of namespace leases.
    // Installed before a policy-aware mount exposes any writable view.
    pub(crate) shared_policy: Option<crate::shared_policy::SharedVolumePolicy>,
    // Optional volume-wide cumulative allocation budget per transaction.
    // Includes data, tree rewrites and replacement bitmap blocks.
    pub(crate) transaction_block_limit: Option<u64>,
    pub(crate) transaction_allocated: u64,
    // Experimental mount-local protected headroom, enforced by the allocator
    // for all writers (including metadata and publication bitmap). Not a
    // durable per-owner reservation or a logical quota.
    pub(crate) global_capacity_reserve: Option<u64>,
}

impl<D: BlockDevice> Sosofs<D> {
    pub(crate) fn guard_image_write(&self, ino:u64) -> Result<(),FsError> {
        if self.frozen_image_inodes.binary_search(&ino).is_ok() {return Err(FsError::ReadOnly);}
        Ok(())
    }

    pub(crate) fn guard_image_remove(&self, ino:u64) -> Result<(),FsError> {
        self.guard_image_write(ino)?;
        if self.pinned_image_ancestors.binary_search(&ino).is_ok() {return Err(FsError::ReadOnly);}
        Ok(())
    }

    pub fn mount(dev: D) -> Result<Self, FsError> {
        Self::mount_format(dev, MAGIC)
    }

    // Only the explicit offline administration path may call this for v12.
    pub(crate) fn mount_format(mut dev: D, magic: [u8; 8]) -> Result<Self, FsError> {
        let mut best: Option<Superblock> = None;
        let mut conversion = None;
        for slot in 0..2 {
            let mut buf: Box<Block> = Box::new([0; BLOCK_SIZE]);
            if dev.read_block(slot, &mut buf).is_err() {
                // An unreadable slot might contain a migration fence. A
                // writable mount cannot safely assume it is a legacy slot.
                return Err(FsError::Io);
            }
            if magic == MAGIC_V12 {
                if buf[..8] != MAGIC_V12 { return Err(FsError::NoValidSuperblock); }
                buf[..8].copy_from_slice(&MAGIC);
            } else if incompatible_superblock_marker(&buf[..]) {
                return Err(FsError::NoValidSuperblock);
            }
            if let Some(mut sb) = Superblock::parse(&buf)
                && best.is_none_or(|b| sb.generation.get() > b.generation.get())
            {
                sb.magic = magic;
                best = Some(sb);
                conversion = if magic == MAGIC_V12 { crate::convert::Record::parse(&buf) } else { None };
            }
        }
        let sb = best.ok_or(FsError::NoValidSuperblock)?;
        let blocks = sb.block_count.get();
        let start = sb.bitmap_start.get();
        let n = u64::from(sb.bitmap_blocks.get());
        if blocks < 4 || blocks > dev.block_count() || start < 2 || n == 0
            || start.checked_add(n).is_none_or(|end| end > blocks)
            || n != blocks.div_ceil(BLOCK_SIZE as u64 * 8)
            || n > (usize::MAX / BLOCK_SIZE) as u64
            || sb.tree_root.get() < 2 || sb.tree_root.get() >= blocks
            || sb.next_inode.get() <= ROOT_INODE { return Err(FsError::Corrupt); }

        // Cargar el bitmap de la generación comprometida.
        let bitmap_len = (sb.bitmap_blocks.get() as usize) * BLOCK_SIZE;
        let mut bitmap = Vec::new();
        bitmap.try_reserve_exact(bitmap_len).map_err(|_| FsError::NoSpace)?;
        bitmap.resize(bitmap_len, 0);
        for i in 0..sb.bitmap_blocks.get() as u64 {
            let buf: &mut Block = (&mut bitmap
                [i as usize * BLOCK_SIZE..(i as usize + 1) * BLOCK_SIZE])
                .try_into()
                .unwrap();
            dev.read_block(sb.bitmap_start.get() + i, buf).map_err(|_| FsError::Io)?;
        }

        let mut frozen = Vec::new();
        frozen.try_reserve_exact(bitmap_len).map_err(|_| FsError::NoSpace)?;
        frozen.extend_from_slice(&bitmap);
        let pinned = match &conversion {
            Some(record) => record.pinned_blocks(&mut dev)?,
            None => Vec::new(),
        };
        Ok(Self {
            conversion,
            pinned,
            tree_root: sb.tree_root.get(),
            nodos_leidos: 0,
            nodos_libres: Vec::new(),
            parents: Default::default(),
            next_inode: sb.next_inode.get(),
            frozen,
            bitmap,
            dirty: false,
            write_fenced: false,
            alloc_hint: 2,
            frozen_image_inodes: Vec::new(),
            pinned_image_ancestors: Vec::new(),
            physical_limits: Vec::new(),
            shared_policy: None,
            transaction_block_limit: None,
            transaction_allocated: 0,
            global_capacity_reserve: None,
            dev,
            sb,
        })
    }

    pub fn generation(&self) -> u64 {
        self.sb.generation.get()
    }

    /// Desmonta y devuelve el dispositivo (tests).
    pub fn into_device(self) -> D {
        self.dev
    }

    /// Primer bloque del bitmap publicado (diagnóstico y pruebas).
    pub fn bitmap_start(&self) -> u64 {
        self.sb.bitmap_start.get()
    }

    /// ¿Está marcado como en uso en la generación en construcción? (diagnóstico y pruebas).
    pub fn bloque_en_uso(&self, b: u64) -> bool {
        b >= 2 && b < self.sb.block_count.get() && Self::bit(&self.bitmap, b)
    }

    /// Bloques que ocupa el bitmap publicado.
    pub fn bitmap_blocks(&self) -> u32 {
        self.sb.bitmap_blocks.get()
    }

    pub fn block_count(&self) -> u64 {
        self.sb.block_count.get()
    }

    /// Bloques libres en la generación en construcción.
    pub fn free_blocks(&self) -> u64 {
        let total = self.sb.block_count.get();
        (0..total).filter(|&b| self.bitmap[(b / 8) as usize] & (1 << (b % 8)) == 0
            && !self.is_pinned(b)).count()
            as u64
    }

    /// Physically allocatable 4 KiB blocks, excluding the union of staged,
    /// committed (frozen) and conversion-pinned allocations. A block freed
    /// in the staged tree is not reusable until publication is durable.
    pub fn allocatable_blocks(&self) -> Result<u64, FsError> {
        self.allocatable_blocks_with_geometry(self.sb.block_count.get())
    }

    /// The offline grow path may allocate its replacement bitmap within
    /// the proposed geometry, which already has extended bitmap storage.
    pub(crate) fn allocatable_blocks_with_geometry(&self, total: u64)
        -> Result<u64, FsError>
    {
        if total < 2 { return Err(FsError::Corrupt); }
        let bytes = usize::try_from(total.div_ceil(8)).map_err(|_| FsError::Corrupt)?;
        if bytes > self.bitmap.len() || bytes > self.frozen.len() {
            return Err(FsError::Corrupt);
        }
        let mut available = 0u64;
        for i in 0..bytes {
            let unavailable = self.bitmap[i] | self.frozen[i]
                | self.pinned.get(i).copied().unwrap_or(0);
            let mut valid = u8::MAX;
            if i == 0 { valid &= !3; } // superblock slots
            if i == bytes - 1 && total % 8 != 0 {
                valid &= (1u8 << (total % 8)) - 1;
            }
            available += u64::from((!unavailable & valid).count_ones());
        }
        Ok(available)
    }

    /// Held for a possible return to v11: neither free nor allocatable.
    pub(crate) fn is_pinned(&self, b: u64) -> bool {
        self.pinned.get((b / 8) as usize).is_some_and(|byte| byte & (1 << (b % 8)) != 0)
    }

    // ---- árbol ----

    pub(crate) fn read_node(&mut self, block: u64) -> Result<Box<Block>, FsError> {
        if self.write_fenced { return Err(FsError::Io); }
        self.nodos_leidos = self.nodos_leidos.wrapping_add(1);
        let mut buf: Box<Block> = self.tomar_nodo();
        self.dev.read_block(block, &mut buf).map_err(|_| FsError::Io)?;
        let (hdr, _) = NodeHeader::read_from_prefix(&buf[..]).map_err(|_| FsError::Corrupt)?;
        // El CRC se comprueba cuando el bloque **llega del dispositivo**, no
        // cada vez que se lee de RAM. Un bloque cacheado ya pasó por aquí, y
        // la caché se invalida al escribir, así que un acierto es exactamente
        // lo último que se verificó.
        //
        // Lo que se ahorra no es una micro-optimización: N-012 midió que un
        // `stat` de cinco componentes equivalía a ~49 CRC de bloque de 4 KiB,
        // y casi todos eran del mismo puñado de nodos del árbol.
        //
        // Lo que **no** se ahorra: si el bloque viene corrupto, se saca de la
        // caché antes de devolver el error. Si no, la siguiente lectura sería
        // un acierto y se daría por buena sin mirar.
        // A v12 cache hit is not proof that this block was previously read
        // as a tree node (it might have been read as data or a bitmap).
        if self.sb.magic == MAGIC_V12 || !self.dev.last_read_cached() {
            if crate::crc32c(&buf[4..]) != hdr.crc.get() {
                self.dev.invalidate_block(block);
                return Err(FsError::BadChecksum { block });
            }
            if hdr.expected_block.get() != block {
                self.dev.invalidate_block(block);
                return Err(FsError::MisplacedNode { block });
            }
        }
        Ok(buf)
    }

    /// Recorre el árbol y entrega los items con clave en `[min, max]`,
    /// en orden.
    pub fn scan_range(
        &mut self,
        min: Key,
        max: Key,
        out: &mut Vec<(Key, [u8; ITEM_PAYLOAD])>,
    ) -> Result<(), FsError> {
        let root = self.tree_root;
        self.scan_node(root, min, max, out)
    }

    fn scan_node(
        &mut self,
        block: u64,
        min: Key,
        max: Key,
        out: &mut Vec<(Key, [u8; ITEM_PAYLOAD])>,
    ) -> Result<(), FsError> {
        let node = self.read_node(block)?;
        let (hdr, _) = NodeHeader::read_from_prefix(&node[..]).map_err(|_| FsError::Corrupt)?;
        let n = hdr.nkeys.get() as usize;

        if hdr.level == 0 {
            if n > LEAF_CAP {
                return Err(FsError::Corrupt);
            }
            for i in 0..n {
                let off = NODE_HEADER_SIZE + i * LEAF_ENTRY;
                let (dk, _) = DiskKey::read_from_prefix(&node[off..]).map_err(|_| FsError::Corrupt)?;
                let key = dk.key();
                if key >= min && key <= max {
                    let mut payload = [0u8; ITEM_PAYLOAD];
                    payload.copy_from_slice(&node[off + DiskKey::SIZE..off + LEAF_ENTRY]);
                    out.push((key, payload));
                }
            }
            self.soltar_nodo(node);
        } else {
            if n > INT_CAP {
                return Err(FsError::Corrupt);
            }
            // Invariante: la clave de la entrada i es la mínima de su
            // subárbol; el hijo i cubre [clave_i, clave_{i+1}).
            for i in 0..n {
                let off = NODE_HEADER_SIZE + i * INT_ENTRY;
                let (dk, _) = DiskKey::read_from_prefix(&node[off..]).map_err(|_| FsError::Corrupt)?;
                let low = dk.key();
                let high = if i + 1 < n {
                    let noff = NODE_HEADER_SIZE + (i + 1) * INT_ENTRY;
                    let (nk, _) =
                        DiskKey::read_from_prefix(&node[noff..]).map_err(|_| FsError::Corrupt)?;
                    Some(nk.key())
                } else {
                    None
                };
                if low <= max && high.is_none_or(|h| h > min) {
                    let child = u64::from_le_bytes(
                        node[off + DiskKey::SIZE..off + INT_ENTRY].try_into().unwrap(),
                    );
                    self.scan_node(child, min, max, out)?;
                }
            }
            self.soltar_nodo(node);
        }
        Ok(())
    }

    /// Un búfer de nodo: del pool si hay, recién pedido si no.
    fn tomar_nodo(&mut self) -> Box<Block> {
        self.nodos_libres.pop().unwrap_or_else(|| Box::new([0; BLOCK_SIZE]))
    }

    /// Devuelve un búfer al pool. Si está lleno, se libera como cualquier otro.
    ///
    /// El tope es bajo a propósito: la profundidad del árbol acota cuántos se
    /// usan a la vez, y guardar más sería retener memoria por si acaso.
    fn soltar_nodo(&mut self, buf: Box<Block>) {
        if self.nodos_libres.len() < NODOS_POOL {
            self.nodos_libres.push(buf);
        }
    }

    /// Nodos del árbol leídos desde el montaje. Ver [`Self::nodos_leidos`].
    pub fn nodos_leidos(&self) -> u64 {
        self.nodos_leidos
    }

    /// Como [`Self::scan_range`], pero **para en cuanto `pred` acepta uno**.
    ///
    /// Existe porque `lookup` no necesita el directorio entero: necesita **un**
    /// nombre. Recogerlos todos en un `Vec` hacía que resolver una ruta
    /// costara O(entradas del directorio) — medido en
    /// [N-012](../../../docs/self-improvement/native/N-012.md): 13 µs con 8
    /// entradas, 39 µs con 64 y 135 µs con 256, en RAM y sin tocar el disco.
    ///
    /// El recorrido es **en orden**, así que «el primero que acepta» es el
    /// primero por clave, que es lo que el sondeo lineal de los dirents
    /// necesita.
    pub(crate) fn find_first(
        &mut self,
        min: Key,
        max: Key,
        pred: &mut dyn FnMut(&[u8; ITEM_PAYLOAD]) -> bool,
    ) -> Result<Option<(Key, [u8; ITEM_PAYLOAD])>, FsError> {
        self.find_first_keyed(min, max, &mut |_, payload| pred(payload))
    }

    /// Key-aware scan without retaining the tree's items. The caller can
    /// bound work by returning true and then rejecting the sentinel hit.
    pub(crate) fn find_first_keyed(
        &mut self, min: Key, max: Key,
        pred: &mut dyn FnMut(Key, &[u8; ITEM_PAYLOAD]) -> bool,
    ) -> Result<Option<(Key, [u8; ITEM_PAYLOAD])>, FsError> {
        let root = self.tree_root;
        self.find_node(root, min, max, pred)
    }

    fn find_node(
        &mut self,
        block: u64,
        min: Key,
        max: Key,
        pred: &mut dyn FnMut(Key, &[u8; ITEM_PAYLOAD]) -> bool,
    ) -> Result<Option<(Key, [u8; ITEM_PAYLOAD])>, FsError> {
        let node = self.read_node(block)?;
        let (hdr, _) = NodeHeader::read_from_prefix(&node[..]).map_err(|_| FsError::Corrupt)?;
        let n = hdr.nkeys.get() as usize;

        if hdr.level == 0 {
            if n > LEAF_CAP {
                return Err(FsError::Corrupt);
            }
            for i in 0..n {
                let off = NODE_HEADER_SIZE + i * LEAF_ENTRY;
                let (dk, _) = DiskKey::read_from_prefix(&node[off..]).map_err(|_| FsError::Corrupt)?;
                let key = dk.key();
                if key >= min && key <= max {
                    let mut payload = [0u8; ITEM_PAYLOAD];
                    payload.copy_from_slice(&node[off + DiskKey::SIZE..off + LEAF_ENTRY]);
                    if pred(key, &payload) {
                        self.soltar_nodo(node);
                        return Ok(Some((key, payload)));
                    }
                }
            }
            self.soltar_nodo(node);
        } else {
            if n > INT_CAP {
                return Err(FsError::Corrupt);
            }
            for i in 0..n {
                let off = NODE_HEADER_SIZE + i * INT_ENTRY;
                let (dk, _) = DiskKey::read_from_prefix(&node[off..]).map_err(|_| FsError::Corrupt)?;
                let low = dk.key();
                let high = if i + 1 < n {
                    let noff = NODE_HEADER_SIZE + (i + 1) * INT_ENTRY;
                    let (nk, _) =
                        DiskKey::read_from_prefix(&node[noff..]).map_err(|_| FsError::Corrupt)?;
                    Some(nk.key())
                } else {
                    None
                };
                if low <= max && high.is_none_or(|h| h > min) {
                    let child = u64::from_le_bytes(
                        node[off + DiskKey::SIZE..off + INT_ENTRY].try_into().unwrap(),
                    );
                    if let Some(hit) = self.find_node(child, min, max, pred)? {
                        self.soltar_nodo(node);
                        return Ok(Some(hit));
                    }
                }
            }
            self.soltar_nodo(node);
        }
        Ok(None)
    }

    /// Busca el dirent de `name` en `dir` sin recorrer el directorio entero.
    ///
    /// La clave del dirent es `name_hash(name)` con **sondeo lineal hacia
    /// delante** si colisiona — lo hacen igual el builder
    /// (`builder.rs`) y la escritura en caliente (`write.rs`). Así que la
    /// entrada, si existe, está en `[hash, MAX]`; y la vuelta `[0, hash)` se
    /// mira sólo si no apareció, por si el sondeo dio la vuelta al contador.
    ///
    /// Buscar sin encontrar sigue costando lo de antes. Encontrar, que es el
    /// caso de todas las rutas que se resuelven, cuesta la profundidad del
    /// árbol.
    pub(crate) fn dirent_buscar(
        &mut self,
        dir: u64,
        name: &str,
    ) -> Result<Option<(Key, DirentItem)>, FsError> {
        let objetivo = name.as_bytes();
        let mut encontrado: Option<DirentItem> = None;
        let mut pred = |payload: &[u8; ITEM_PAYLOAD]| match DirentItem::read_from_prefix(payload) {
            Ok((de, _)) if de.name_bytes() == objetivo => {
                encontrado = Some(de);
                true
            }
            _ => false,
        };
        let h = name_hash(objetivo);
        let hit = self.find_first(
            Key { inode: dir, kind: KIND_DIRENT, offset: h },
            Key { inode: dir, kind: KIND_DIRENT, offset: u64::MAX },
            &mut pred,
        )?;
        if let Some((key, _)) = hit {
            return Ok(encontrado.map(|de| (key, de)));
        }
        let Some(antes) = h.checked_sub(1) else {
            return Ok(None);
        };
        let hit = self.find_first(
            Key { inode: dir, kind: KIND_DIRENT, offset: 0 },
            Key { inode: dir, kind: KIND_DIRENT, offset: antes },
            &mut pred,
        )?;
        Ok(hit.and_then(|(key, _)| encontrado.map(|de| (key, de))))
    }

    // ---- API de ficheros ----

    pub fn inode_permissions(&mut self, ino: u64) -> Result<InodePermissions, FsError> {
        if self.sb.magic != MAGIC_V12 { return Err(FsError::Corrupt); }
        let k = Key::inode(ino);
        let (_, payload) = self.find_first(k, k, &mut |_| true)?.ok_or(FsError::NotFound)?;
        InodePermissions::decode(&payload).ok_or(FsError::Corrupt)
    }

    pub fn stat_inode(&mut self, ino: u64) -> Result<InodeItem, FsError> {
        // Una consulta puntual no necesita un `Vec`: pedía uno y empujaba un
        // elemento, y eso es **una reserva de montón** por cada `stat`. En
        // soso cada reserva cuesta O(reservas vivas) porque el asignador del
        // kernel audita la tabla entera ([N-013](../../../docs/self-improvement/native/N-013.md)),
        // así que quitar reservas del camino caliente vale más que abaratar lo
        // que hacen.
        let k = Key::inode(ino);
        let mut encontrado: Option<InodeItem> = None;
        let mut pred = |payload: &[u8; ITEM_PAYLOAD]| match InodeItem::read_from_prefix(payload) {
            Ok((item, _)) => {
                encontrado = Some(item);
                true
            }
            Err(_) => false,
        };
        self.find_first(k, k, &mut pred)?;
        encontrado.ok_or(FsError::NotFound)
    }

    pub fn lookup(&mut self, dir: u64, name: &str) -> Result<u64, FsError> {
        if name.len() > NAME_MAX {
            return Err(FsError::NameTooLong);
        }
        match self.dirent_buscar(dir, name)? {
            Some((_, de)) => Ok(de.child.get()),
            None => Err(FsError::NotFound),
        }
    }

    /// Resuelve una ruta absoluta (o relativa a la raíz) a un inode.
    pub fn resolve(&mut self, path: &str) -> Result<u64, FsError> {
        let mut ino = ROOT_INODE;
        for comp in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            let st = self.stat_inode(ino)?;
            if st.file_type != FT_DIR {
                return Err(FsError::NotADir);
            }
            ino = self.lookup(ino, comp)?;
        }
        Ok(ino)
    }

    /// Resolve within a caller-supplied root inode. Absolute link targets
    /// start at that root, not the global filesystem root. Never follow
    /// more than 40 links. The caller must select a trusted root inode.
    /// The legacy resolve() remains a non-following walk for VFS callers
    /// until all container and mount paths can carry an explicit root.
    pub fn resolve_scoped(&mut self, root:u64, path:&str, follow_final:bool) -> Result<u64, FsError> {
        if self.stat_inode(root)?.file_type != FT_DIR { return Err(FsError::NotADir); }
        if path.len()>SYMLINK_MAX || path.as_bytes().contains(&0) { return Err(FsError::NameTooLong); }
        let mut stack=vec![root];
        let mut pending:alloc::collections::VecDeque<String>=path.split('/').filter(|s|!s.is_empty()).map(String::from).collect();
        let mut links=0;
        while let Some(comp)=pending.pop_front() {
            let dir=*stack.last().ok_or(FsError::Corrupt)?;
            if self.stat_inode(dir)?.file_type!=FT_DIR { return Err(FsError::NotADir); }
            if comp=="." { continue; }
            if comp==".." { if stack.len()>1 { stack.pop(); } continue; }
            let ino=self.lookup(dir,&comp)?;
            let st=self.stat_inode(ino)?;
            if st.file_type==FT_SYMLINK && (follow_final || !pending.is_empty()) {
                links+=1;
                if links>40 { return Err(FsError::SymlinkLoop); }
                let target=self.readlink(ino)?;
                if target.starts_with('/') { stack.truncate(1); }
                let expanded=target.len().checked_add(pending.iter().map(|s|s.len()+1).sum::<usize>()).ok_or(FsError::NameTooLong)?;
                if expanded>SYMLINK_MAX { return Err(FsError::NameTooLong); }
                for part in target.split('/').rev().filter(|s|!s.is_empty()) {
                    pending.push_front(String::from(part));
                }
            } else {
                stack.push(ino);
            }
        }
        let ino=*stack.last().ok_or(FsError::Corrupt)?;
        if path.ends_with('/') && self.stat_inode(ino)?.file_type!=FT_DIR { return Err(FsError::NotADir); }
        Ok(ino)
    }

    /// Read the stored target without following it.
    pub fn readlink(&mut self, ino:u64) -> Result<String, FsError> {
        let st=self.stat_inode(ino)?;
        if st.file_type!=FT_SYMLINK { return Err(FsError::NotAFile); }
        if st.size.get()==0 || st.size.get()>SYMLINK_MAX as u64 { return Err(FsError::Corrupt); }
        let mut bytes=vec![0;st.size.get() as usize];
        self.read_extent_bytes(ino,0,bytes.len(),&mut bytes,FT_SYMLINK)?;
        if bytes.contains(&0) { return Err(FsError::Corrupt); }
        String::from_utf8(bytes).map_err(|_|FsError::Corrupt)
    }

    pub fn read_dir(&mut self, dir: u64) -> Result<Vec<(String, u64)>, FsError> {
        let st = self.stat_inode(dir)?;
        if st.file_type != FT_DIR {
            return Err(FsError::NotADir);
        }
        let (min, max) = Key::range(dir, KIND_DIRENT);
        let mut out = Vec::new();
        self.scan_range(min, max, &mut out)?;
        let mut entries = Vec::with_capacity(out.len());
        for (_, payload) in &out {
            let (de, _) = DirentItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
            let name = String::from_utf8_lossy(de.name_bytes()).into_owned();
            entries.push((name, de.child.get()));
        }
        entries.sort();
        Ok(entries)
    }

    /// Lee un fichero completo, verificando el crc de cada extent.
    pub fn read_file(&mut self, ino: u64) -> Result<Vec<u8>, FsError> {
        let st = self.stat_inode(ino)?;
        let size = st.size.get() as usize;
        let mut data = vec![0u8; size];
        self.read_file_range(ino, 0, size, &mut data)?;
        Ok(data)
    }

    /// Lee un rango de bytes sin cargar el fichero entero.
    pub fn read_file_range(
        &mut self,
        ino: u64,
        offset: usize,
        len: usize,
        out: &mut [u8],
    ) -> Result<(), FsError> {
        self.read_extent_bytes(ino,offset,len,out,FT_FILE)
    }

    fn read_extent_bytes(&mut self, ino:u64, offset:usize, len:usize, out:&mut [u8], kind:u8) -> Result<(),FsError> {
        if out.len() < len {
            return Err(FsError::Corrupt);
        }
        let st = self.stat_inode(ino)?;
        if st.file_type != kind {
            return Err(FsError::NotAFile);
        }
        let size = st.size.get() as usize;
        if offset > size || offset.checked_add(len).is_none_or(|end|end>size) {
            return Err(FsError::Corrupt);
        }
        if len == 0 {
            return Ok(());
        }

        let (min, max) = Key::range(ino, KIND_EXTENT);
        let mut extents = Vec::new();
        self.scan_range(min, max, &mut extents)?;

        let mut written = 0usize;
        let mut expected = 0usize;
        let end = offset + len;
        for (key, payload) in &extents {
            let (ext, _) = ExtentItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
            let nblocks = ext.block_count.get() as usize;
            if nblocks == 0 || nblocks as u64 > EXTENT_MAX_BLOCKS {
                return Err(FsError::Corrupt);
            }
            let ext_start = usize::try_from(key.offset).map_err(|_| FsError::Corrupt)?;
            let ext_end = ext_start.checked_add(nblocks * BLOCK_SIZE).ok_or(FsError::Corrupt)?;
            if self.sb.magic == MAGIC_V12 {
                let physical = ext.start_block.get();
                if ext_start != expected || ext_start >= size || physical < 2
                    || physical.checked_add(nblocks as u64).is_none_or(|b| b > self.block_count())
                    || !(physical..physical + nblocks as u64).all(|b| self.bloque_en_uso(b)) {
                    return Err(FsError::Corrupt);
                }
                expected = ext_end;
            }
            if ext_end <= offset || ext_start >= end {
                continue;
            }
            let mut chunk = vec![0u8; nblocks * BLOCK_SIZE];
            // Peticiones de varios bloques: un extent de 32 bloques costaba 32
            // viajes al disco (~28 MiB/s medidos arrancando rustc, que relee
            // ~100 MB del ejecutable en cada proceso).
            let max = self.dev.max_blocks_per_request().max(1);
            let mut i = 0usize;
            while i < nblocks {
                let n = (nblocks - i).min(max);
                self.dev
                    .read_blocks(
                        ext.start_block.get() + i as u64,
                        &mut chunk[i * BLOCK_SIZE..(i + n) * BLOCK_SIZE],
                    )
                    .map_err(|_| FsError::Io)?;
                i += n;
            }
            if crate::crc32c(&chunk) != ext.crc.get() {
                return Err(FsError::BadChecksum { block: ext.start_block.get() });
            }
            let ext_size = (size - ext_start).min(chunk.len());
            chunk.truncate(ext_size);
            let copy_start = offset.saturating_sub(ext_start);
            let copy_end = (end - ext_start).min(chunk.len());
            if copy_start < copy_end {
                let n = copy_end - copy_start;
                // Extents solapados (o un `out` más corto de lo que dice `len`)
                // no deben matar al kernel: es un FS malformado, no un bug del
                // llamante. Sin esto, un append que insertaba extents en claves
                // no alineadas panicaba aquí con «range end index N out of range».
                if written + n > out.len() {
                    return Err(FsError::Corrupt);
                }
                out[written..written + n].copy_from_slice(&chunk[copy_start..copy_end]);
                written += n;
            }
        }
        if written != len || (self.sb.magic == MAGIC_V12 && expected < size) {
            return Err(FsError::Corrupt);
        }
        Ok(())
    }
}
