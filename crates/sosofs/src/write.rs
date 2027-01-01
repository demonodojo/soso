//! Camino de escritura de sosofs: asignador con bitmap dual, mutación CoW
//! del árbol y commit atómico.
//!
//! Invariantes:
//! - Nunca se sobreescribe un bloque marcado en `frozen` (la generación
//!   comprometida): un corte de luz en cualquier punto deja la generación
//!   anterior intacta.
//! - Cada nodo modificado se reescribe en un bloque nuevo, y el camino
//!   hasta la raíz con él (CoW clásico); el commit publica la nueva raíz
//!   escribiendo el superbloque en el slot alterno tras dos flushes.

use crate::fs::{FsError, Sosofs};
use crate::layout::*;
use alloc::vec;
use alloc::vec::Vec;
use block_dev::{BLOCK_SIZE, Block, BlockDevice};
use zerocopy::{FromBytes, IntoBytes};

enum NodeData {
    Leaf(Vec<(Key, [u8; ITEM_PAYLOAD])>),
    Internal(Vec<(Key, u64)>),
}

struct Cow {
    block: u64,
    min_key: Key,
    /// Hermano derecho creado por un split: (su clave mínima, su bloque).
    split: Option<(Key, u64)>,
}

impl<D: BlockDevice> Sosofs<D> {
    // ---- asignador (bitmap dual) ----

    pub(crate) fn bit(map: &[u8], b: u64) -> bool {
        map[(b / 8) as usize] & (1 << (b % 8)) != 0
    }

    fn set_bit(map: &mut [u8], b: u64, v: bool) {
        if v {
            map[(b / 8) as usize] |= 1 << (b % 8);
        } else {
            map[(b / 8) as usize] &= !(1 << (b % 8));
        }
    }

    /// Asigna `n` bloques consecutivos libres en AMBOS bitmaps.
    fn alloc_run(&mut self, n: u64) -> Result<u64, FsError> {
        self.alloc_run_with_geometry(n, self.sb.block_count.get())
    }

    // Only the bitmap publication of an offline grow may use a geometry
    // larger than the last committed superblock.
    fn alloc_run_with_geometry(&mut self, n: u64, total: u64) -> Result<u64, FsError> {
        if self.write_fenced { return Err(FsError::Io); }
        if self.sb.generation.get() == u64::MAX { return Err(FsError::Corrupt); }
        let charged=if let Some(limit)=self.transaction_block_limit {
            let next=self.transaction_allocated.checked_add(n).ok_or(FsError::NoSpace)?;
            if next>limit {return Err(FsError::NoSpace);}
            next
        }else{0};
        // This is a global physical floor, not a per-root logical quota.
        // Count only blocks the CoW allocator can actually use. The check
        // covers all allocation paths, including replacement bitmaps.
        if let Some(reserve)=self.global_capacity_reserve.filter(|&n|n>0) {
            let available=self.allocatable_blocks_with_geometry(total)?;
            if available.checked_sub(n).is_none_or(|left|left<reserve) {
                return Err(FsError::NoSpace);
            }
        }
        for base in [self.alloc_hint.max(2), 2] {
            let mut b = base;
            'candidato: while b.checked_add(n).is_some_and(|end| end <= total) {
                for i in 0..n {
                    if Self::bit(&self.bitmap, b + i) || Self::bit(&self.frozen, b + i)
                        || self.is_pinned(b + i) {
                        b = b + i + 1;
                        continue 'candidato;
                    }
                }
                for i in 0..n {
                    Self::set_bit(&mut self.bitmap, b + i, true);
                }
                self.alloc_hint = b + n;
                self.transaction_allocated = charged;
                self.dirty = true;
                return Ok(b);
            }
        }
        Err(FsError::NoSpace)
    }

    /// Intenta `want` bloques consecutivos, reduciendo a la mitad si no hay
    /// hueco contiguo. Devuelve (inicio, conseguidos).
    fn alloc_extent(&mut self, want: u64) -> Result<(u64, u64), FsError> {
        let mut n = want.max(1);
        loop {
            match self.alloc_run(n) {
                Ok(start) => return Ok((start, n)),
                Err(FsError::NoSpace) if n > 1 => n /= 2,
                Err(e) => return Err(e),
            }
        }
    }

    fn free_block(&mut self, b: u64) {
        Self::set_bit(&mut self.bitmap, b, false);
        self.dirty = true;
    }

    // ---- nodos ----

    fn parse_node(&mut self, block: u64) -> Result<NodeData, FsError> {
        let node = self.read_node(block)?;
        let (hdr, _) = NodeHeader::read_from_prefix(&node[..]).map_err(|_| FsError::Corrupt)?;
        let n = hdr.nkeys.get() as usize;
        if hdr.level == 0 {
            if n > LEAF_CAP {
                return Err(FsError::Corrupt);
            }
            let mut v = Vec::with_capacity(n);
            for i in 0..n {
                let off = NODE_HEADER_SIZE + i * LEAF_ENTRY;
                let (dk, _) =
                    DiskKey::read_from_prefix(&node[off..]).map_err(|_| FsError::Corrupt)?;
                let mut payload = [0u8; ITEM_PAYLOAD];
                payload.copy_from_slice(&node[off + DiskKey::SIZE..off + LEAF_ENTRY]);
                v.push((dk.key(), payload));
            }
            Ok(NodeData::Leaf(v))
        } else {
            if n > INT_CAP {
                return Err(FsError::Corrupt);
            }
            let mut v = Vec::with_capacity(n);
            for i in 0..n {
                let off = NODE_HEADER_SIZE + i * INT_ENTRY;
                let (dk, _) =
                    DiskKey::read_from_prefix(&node[off..]).map_err(|_| FsError::Corrupt)?;
                let child =
                    u64::from_le_bytes(node[off + DiskKey::SIZE..off + INT_ENTRY].try_into().unwrap());
                v.push((dk.key(), child));
            }
            Ok(NodeData::Internal(v))
        }
    }

    fn node_level(&mut self, block: u64) -> Result<u8, FsError> {
        let node = self.read_node(block)?;
        let (hdr, _) = NodeHeader::read_from_prefix(&node[..]).map_err(|_| FsError::Corrupt)?;
        Ok(hdr.level)
    }

    /// Escribe un nodo en un bloque recién asignado. Devuelve (bloque, clave mínima).
    fn write_node(&mut self, level: u8, data: &NodeData) -> Result<(u64, Key), FsError> {
        let block = self.alloc_run(1)?;
        let mut buf: Block = [0; BLOCK_SIZE];
        let (nkeys, min_key) = match data {
            NodeData::Leaf(v) => {
                for (i, (key, payload)) in v.iter().enumerate() {
                    let off = NODE_HEADER_SIZE + i * LEAF_ENTRY;
                    buf[off..off + DiskKey::SIZE]
                        .copy_from_slice(DiskKey::from_key(*key).as_bytes());
                    buf[off + DiskKey::SIZE..off + LEAF_ENTRY].copy_from_slice(payload);
                }
                (v.len(), v.first().map_or(Key::MIN, |e| e.0))
            }
            NodeData::Internal(v) => {
                for (i, (key, child)) in v.iter().enumerate() {
                    let off = NODE_HEADER_SIZE + i * INT_ENTRY;
                    buf[off..off + DiskKey::SIZE]
                        .copy_from_slice(DiskKey::from_key(*key).as_bytes());
                    buf[off + DiskKey::SIZE..off + INT_ENTRY]
                        .copy_from_slice(&child.to_le_bytes());
                }
                (v.len(), v.first().map_or(Key::MIN, |e| e.0))
            }
        };
        let hdr = NodeHeader {
            crc: 0.into(),
            generation: (self.sb.generation.get() + 1).into(),
            expected_block: block.into(),
            level,
            _pad: 0,
            nkeys: (nkeys as u16).into(),
            _pad2: [0; 8],
        };
        buf[..NODE_HEADER_SIZE].copy_from_slice(hdr.as_bytes());
        let crc = crate::crc32c(&buf[4..]);
        buf[0..4].copy_from_slice(&crc.to_le_bytes());
        self.dev.write_block(block, &buf).map_err(|_| FsError::Io)?;
        Ok((block, min_key))
    }

    // ---- inserción / borrado CoW ----

    /// Inserta o reemplaza (upsert) un item.
    pub(crate) fn tree_insert(
        &mut self,
        key: Key,
        payload: &[u8; ITEM_PAYLOAD],
    ) -> Result<(), FsError> {
        let mut protected = *payload;
        if self.sb.magic == MAGIC_V12 && key.kind == KIND_INODE {
            // All ordinary inode mutation paths serialize the legacy prefix.
            // Retain the complete existing extension; new inodes start locked.
            let prior = self.find_first(key, key, &mut |_| true)?;
            if let Some((_, old)) = prior {
                if InodePermissions::decode(&old).is_none() { return Err(FsError::Corrupt); }
                protected[24..].copy_from_slice(&old[24..]);
            } else {
                let (st, _) = InodeItem::read_from_prefix(&protected).map_err(|_| FsError::Corrupt)?;
                let perms = InodePermissions { uid: 0, gid: 0,
                    mode: if st.file_type == FT_DIR { 0o700 } else { 0o600 } };
                if !perms.encode(&mut protected) { return Err(FsError::Corrupt); }
            }
        }
        self.tree_insert_raw(key, &protected)
    }

    fn tree_insert_raw(&mut self, key: Key, payload: &[u8; ITEM_PAYLOAD]) -> Result<(), FsError> {
        self.guard_image_write(key.inode)?;
        let old = self.indexed_dirent(key)?;
        let result = self.tree_insert_node(key, payload);
        if result.is_err() { self.parents.discard(); }
        else if key.kind == KIND_DIRENT { self.parents.replace(key.inode, old.as_ref(), Some(payload)); }
        result
    }

    fn tree_insert_node(&mut self, key: Key, payload: &[u8; ITEM_PAYLOAD]) -> Result<(), FsError> {
        let root = self.tree_root;
        let level = self.node_level(root)?;
        let cow = self.insert_rec(root, level, key, payload)?;
        self.tree_root = match cow.split {
            None => cow.block,
            Some((sk, sblk)) => {
                let (nb, _) = self.write_node(
                    level + 1,
                    &NodeData::Internal(vec![(cow.min_key, cow.block), (sk, sblk)]),
                )?;
                nb
            }
        };
        Ok(())
    }

    fn insert_rec(
        &mut self,
        block: u64,
        level: u8,
        key: Key,
        payload: &[u8; ITEM_PAYLOAD],
    ) -> Result<Cow, FsError> {
        match self.parse_node(block)? {
            NodeData::Leaf(mut v) => {
                match v.binary_search_by_key(&key, |e| e.0) {
                    Ok(i) => v[i].1 = *payload,
                    Err(i) => v.insert(i, (key, *payload)),
                }
                self.free_block(block);
                self.write_split(0, v.len() > LEAF_CAP, NodeData::Leaf(v))
            }
            NodeData::Internal(mut v) => {
                let idx = match v.binary_search_by_key(&key, |e| e.0) {
                    Ok(i) => i,
                    Err(0) => 0,
                    Err(i) => i - 1,
                };
                let cow = self.insert_rec(v[idx].1, level - 1, key, payload)?;
                v[idx] = (cow.min_key, cow.block);
                if let Some((sk, sblk)) = cow.split {
                    v.insert(idx + 1, (sk, sblk));
                }
                self.free_block(block);
                self.write_split(level, v.len() > INT_CAP, NodeData::Internal(v))
            }
        }
    }

    /// Escribe el nodo, partiéndolo en dos si `overflow`.
    fn write_split(&mut self, level: u8, overflow: bool, data: NodeData) -> Result<Cow, FsError> {
        if !overflow {
            let (block, min_key) = self.write_node(level, &data)?;
            return Ok(Cow { block, min_key, split: None });
        }
        let (izq, der) = match data {
            NodeData::Leaf(mut v) => {
                let d = v.split_off(v.len() / 2);
                (NodeData::Leaf(v), NodeData::Leaf(d))
            }
            NodeData::Internal(mut v) => {
                let d = v.split_off(v.len() / 2);
                (NodeData::Internal(v), NodeData::Internal(d))
            }
        };
        let (lb, lmin) = self.write_node(level, &izq)?;
        let (rb, rmin) = self.write_node(level, &der)?;
        Ok(Cow { block: lb, min_key: lmin, split: Some((rmin, rb)) })
    }

    pub(crate) fn tree_delete(&mut self, key: Key) -> Result<(), FsError> {
        self.guard_image_write(key.inode)?;
        let old = self.indexed_dirent(key)?;
        let result = self.tree_delete_node(key);
        if result.is_err() { self.parents.discard(); }
        else if key.kind == KIND_DIRENT { self.parents.replace(key.inode, old.as_ref(), None); }
        result
    }

    fn tree_delete_node(&mut self, key: Key) -> Result<(), FsError> {
        let root = self.tree_root;
        let level = self.node_level(root)?;
        match self.delete_rec(root, level, key)? {
            Some((nb, _)) => self.tree_root = nb,
            None => {
                // Árbol vacío: raíz = hoja vacía.
                let (nb, _) = self.write_node(0, &NodeData::Leaf(Vec::new()))?;
                self.tree_root = nb;
            }
        }
        // Encoger la altura mientras la raíz interna tenga un solo hijo.
        loop {
            match self.parse_node(self.tree_root)? {
                NodeData::Internal(v) if v.len() == 1 => {
                    self.free_block(self.tree_root);
                    self.tree_root = v[0].1;
                }
                _ => break,
            }
        }
        Ok(())
    }

    /// None: el nodo quedó vacío (y su bloque liberado).
    fn delete_rec(
        &mut self,
        block: u64,
        level: u8,
        key: Key,
    ) -> Result<Option<(u64, Key)>, FsError> {
        match self.parse_node(block)? {
            NodeData::Leaf(mut v) => {
                let i = v.binary_search_by_key(&key, |e| e.0).map_err(|_| FsError::NotFound)?;
                v.remove(i);
                self.free_block(block);
                if v.is_empty() {
                    return Ok(None);
                }
                let (nb, min) = self.write_node(0, &NodeData::Leaf(v))?;
                Ok(Some((nb, min)))
            }
            NodeData::Internal(mut v) => {
                let idx = match v.binary_search_by_key(&key, |e| e.0) {
                    Ok(i) => i,
                    Err(0) => 0,
                    Err(i) => i - 1,
                };
                match self.delete_rec(v[idx].1, level - 1, key)? {
                    Some((nb, nmin)) => v[idx] = (nmin, nb),
                    None => {
                        v.remove(idx);
                    }
                }
                self.free_block(block);
                if v.is_empty() {
                    return Ok(None);
                }
                let (nb, min) = self.write_node(level, &NodeData::Internal(v))?;
                Ok(Some((nb, min)))
            }
        }
    }

    // ---- transacciones ----

    /// La raíz que se va a publicar tiene que poder abrir el directorio `/`.
    ///
    /// Se mira el dispositivo, no la caché: un hijo cuyo bloque libre o cuya
    /// clave mínima no es el separador, o un inodo 1 que ya no se alcanza,
    /// deja el superbloque donde estaba. Es el fallo de la generación 24 en
    /// la ROG (5 oct 2026): la hoja de `/` seguía en disco y la raíz nueva
    /// no apuntaba a ella.
    fn comprobar_raiz_publicable(&mut self) -> Result<(), FsError> {
        self.dev.invalidate_all();
        let root = self.tree_root;
        if !self.asignado(root) {
            return Err(FsError::Corrupt);
        }
        let nivel = self.node_level(root)?;
        if nivel > 0 {
            let NodeData::Internal(hijos) = self.parse_node(root)? else {
                return Err(FsError::Corrupt);
            };
            for (sep, hijo) in hijos {
                if !self.asignado(hijo) {
                    return Err(FsError::Corrupt);
                }
                self.dev.invalidate_block(hijo);
                let (min, nivel_hijo) = self.clave_minima_y_nivel(hijo)?;
                if min != sep || nivel_hijo + 1 != nivel {
                    return Err(FsError::Corrupt);
                }
            }
        }
        let st = self.stat_inode(ROOT_INODE)?;
        if st.file_type != FT_DIR {
            return Err(FsError::Corrupt);
        }
        Ok(())
    }

    fn asignado(&self, b: u64) -> bool {
        b >= 2 && b < self.sb.block_count.get() && Self::bit(&self.bitmap, b)
    }

    /// Primera clave y nivel de un nodo, leído del dispositivo.
    fn clave_minima_y_nivel(&mut self, block: u64) -> Result<(Key, u8), FsError> {
        let node = self.read_node(block)?;
        let (hdr, _) = NodeHeader::read_from_prefix(&node[..]).map_err(|_| FsError::Corrupt)?;
        if hdr.nkeys.get() == 0 {
            return Err(FsError::Corrupt);
        }
        let (dk, _) =
            DiskKey::read_from_prefix(&node[NODE_HEADER_SIZE..]).map_err(|_| FsError::Corrupt)?;
        Ok((dk.key(), hdr.level))
    }

    /// Publica la transacción: bitmap CoW + superbloque en el slot alterno.
    pub fn commit(&mut self) -> Result<(), FsError> {
        if self.write_fenced { return Err(FsError::Io); }
        let result = self.commit_inner(self.sb.block_count.get());
        if self.sb.magic == MAGIC_V12 && result.is_err() {
            // Direct commit callers must not retain an unpublished tree or
            // bitmap. An I/O error can leave publication ambiguous on disk;
            // only a fresh mount may resume writes in that case.
            if result == Err(FsError::Io) { self.write_fenced = true; }
            self.rollback();
        }
        result
    }

    fn commit_inner(&mut self, block_count: u64) -> Result<(), FsError> {
        if !self.dirty {
            return Ok(());
        }
        if let Err(e) = self.comprobar_raiz_publicable() {
            self.rollback();
            return Err(e);
        }
        if self.sb.magic == MAGIC_V12 {
            if let Err(e)=crate::permissions::check_physical_limits(self) {
                self.rollback();
                return Err(e);
            }
        }
        // Reject generation exhaustion before any publication I/O.
        let new_gen = self.sb.generation.get().checked_add(1).ok_or(FsError::Corrupt)?;
        // Bitmap CoW: liberar los bloques del bitmap viejo y asignar nuevos.
        let old_start = self.sb.bitmap_start.get();
        let old_blocks = self.sb.bitmap_blocks.get() as u64;
        let nblocks = (self.bitmap.len() / BLOCK_SIZE) as u64;
        for i in 0..old_blocks {
            self.free_block(old_start + i);
        }
        let new_start = match self.alloc_run_with_geometry(nblocks, block_count) {
            Ok(start) => start,
            Err(e) => {
                // Publication needs its own CoW bitmap reservation. If it
                // cannot be obtained, never leave the old bitmap freed in
                // the staged transaction, including direct commit callers.
                self.rollback();
                return Err(e);
            }
        };
        for i in 0..nblocks {
            let buf: &Block = (&self.bitmap
                [i as usize * BLOCK_SIZE..(i as usize + 1) * BLOCK_SIZE])
                .try_into()
                .unwrap();
            let buf = *buf; // copia: no se puede prestar self.bitmap y self.dev a la vez
            self.dev.write_block(new_start + i, &buf).map_err(|_| FsError::Io)?;
        }
        self.dev.flush().map_err(|_| FsError::Io)?;

        let sb = Superblock {
            magic: self.sb.magic,
            crc: 0.into(),
            generation: new_gen.into(),
            block_count: block_count.into(),
            tree_root: self.tree_root.into(),
            bitmap_start: new_start.into(),
            bitmap_blocks: (nblocks as u32).into(),
            next_inode: self.next_inode.into(),
        };
        let mut block: Block = [0; BLOCK_SIZE];
        sb.write_to_block(&mut block);
        if let Some(record) = &self.conversion { record.write_to_block(&mut block); }
        self.dev.write_block(new_gen % 2, &block).map_err(|_| FsError::Io)?;
        self.dev.flush().map_err(|_| FsError::Io)?;

        self.sb = sb;
        self.frozen.copy_from_slice(&self.bitmap);
        self.transaction_allocated = 0;
        self.dirty = false;
        self.parents.committed();
        Ok(())
    }

    /// Accept a conversion for good. Two generations are published without the
    /// record, so neither superblock offers the way back, and only then do the
    /// v11 blocks become allocatable. A cut in between leaves either a pending
    /// conversion or an accepted one, both with every v11 block still intact.
    pub(crate) fn confirm_conversion(&mut self) -> Result<bool, FsError> {
        if self.sb.magic != MAGIC_V12 || self.dirty { return Err(FsError::Corrupt); }
        let Some(record) = self.conversion.take() else { return Ok(false); };
        self.dirty = true;
        if let Err(e) = self.commit() {
            self.conversion = Some(record);
            return Err(e);
        }
        self.dirty = true;
        self.commit()?;
        self.pinned = Vec::new();
        Ok(true)
    }

    /// Descarta la transacción en curso: vuelve al estado comprometido.
    pub fn rollback(&mut self) {
        self.bitmap.copy_from_slice(&self.frozen);
        self.tree_root = self.sb.tree_root.get();
        self.next_inode = self.sb.next_inode.get();
        self.transaction_allocated = 0;
        self.dirty = false;
        self.parents.rolled_back();
        self.alloc_hint = 2;
    }

    /// Amplía el volumen hasta `new_block_count` bloques (no encoge).
    ///
    /// Los bloques nuevos quedan libres. Commit atómico en el slot alterno del
    /// superbloque, igual que sosomfs `commit_grow`.
    pub fn grow_to(&mut self, new_block_count: u64) -> Result<(), FsError> {
        if self.write_fenced { return Err(FsError::Io); }
        if self.sb.magic == MAGIC_V12 { return self.grow_v12(new_block_count); }
        let current = self.sb.block_count.get();
        if new_block_count <= current {
            return Ok(());
        }
        if new_block_count > self.dev.block_count() {
            return Err(FsError::NoSpace);
        }
        if self.dirty {
            self.rollback();
        }

        let new_bitmap_blocks = new_block_count.div_ceil(BLOCK_SIZE as u64 * 8);
        let new_bitmap_bytes = (new_bitmap_blocks * BLOCK_SIZE as u64) as usize;
        self.bitmap.resize(new_bitmap_bytes, 0);
        self.frozen.resize(new_bitmap_bytes, 0);

        // `sb.bitmap_blocks` se queda con la cuenta VIEJA hasta publicar: el commit libera
        // con ella el bitmap viejo; la tirada nueva se dimensiona con la longitud del mapa.
        self.sb.block_count = new_block_count.into();
        self.dirty = true;
        self.commit()
    }

    /// Offline v12 geometry change. Keep the committed superblock and
    /// frozen bitmap intact until the alternate slot is durable. A failed
    /// publication restores the original in-memory geometry; I/O failures
    /// fence the mount, since the alternate slot may already be durable.
    fn grow_v12(&mut self, new_block_count: u64) -> Result<(), FsError> {
        let current = self.sb.block_count.get();
        if self.dirty { return Err(FsError::Corrupt); }
        if new_block_count <= current { return Ok(()); }
        if new_block_count > self.dev.block_count() { return Err(FsError::NoSpace); }
        self.sb.generation.get().checked_add(1).ok_or(FsError::Corrupt)?;
        let bitmap_blocks = new_block_count.div_ceil(BLOCK_SIZE as u64 * 8);
        u32::try_from(bitmap_blocks).map_err(|_| FsError::NoSpace)?;
        let len = usize::try_from(bitmap_blocks).ok()
            .and_then(|n| n.checked_mul(BLOCK_SIZE)).ok_or(FsError::NoSpace)?;
        // Allocate before changing the mount. The old bitmap may have
        // arbitrary padding outside its geometry; do not expose those bits.
        let mut bitmap = Vec::new();
        bitmap.try_reserve_exact(len).map_err(|_| FsError::NoSpace)?;
        bitmap.resize(len, 0);
        let full = usize::try_from(current / 8).map_err(|_| FsError::Corrupt)?;
        bitmap[..full].copy_from_slice(&self.bitmap[..full]);
        if current % 8 != 0 {
            bitmap[full] = self.bitmap[full] & ((1u8 << (current % 8)) - 1);
        }
        let mut frozen = Vec::new();
        frozen.try_reserve_exact(len).map_err(|_| FsError::NoSpace)?;
        frozen.extend_from_slice(&bitmap);
        let old_bitmap = core::mem::replace(&mut self.bitmap, bitmap);
        let old_frozen = core::mem::replace(&mut self.frozen, frozen);
        self.dirty = true;
        let result = self.commit_inner(new_block_count);
        if let Err(e) = result {
            self.bitmap = old_bitmap;
            self.frozen = old_frozen;
            self.rollback();
            if e == FsError::Io { self.write_fenced = true; }
        }
        result
    }

    fn finish<T>(&mut self, r: Result<T, FsError>) -> Result<T, FsError> {
        match r {
            Ok(v) => match self.commit() {
                Ok(()) => Ok(v),
                Err(e) => {
                    self.rollback();
                    Err(e)
                }
            },
            Err(e) => {
                if self.sb.magic == MAGIC_V12 && e == FsError::Io { self.write_fenced = true; }
                self.rollback();
                Err(e)
            }
        }
    }

    // ---- operaciones de alto nivel (una transacción cada una) ----

    /// Trusted offline metadata editor. Kernel access control must precede
    /// any future userspace exposure.
    pub(crate) fn set_permissions_offline(&mut self, ino: u64, perms: InodePermissions) -> Result<(), FsError> {
        let r = self.set_permissions_inner(ino, perms);
        self.finish(r)
    }

    fn set_permissions_inner(&mut self, ino: u64, perms: InodePermissions) -> Result<(), FsError> {
        if self.sb.magic != MAGIC_V12 { return Err(FsError::Corrupt); }
        let key = Key::inode(ino);
        let (_, mut payload) = self.find_first(key, key, &mut |_| true)?.ok_or(FsError::NotFound)?;
        if InodePermissions::decode(&payload).is_none() || !perms.encode(&mut payload) {
            return Err(FsError::Corrupt);
        }
        self.tree_insert_raw(key, &payload)
    }

    /// The caller holds the exclusive filesystem borrow and has checked the
    /// parent's permissions. Publish creation and ownership in one commit.
    pub(crate) fn create_owned(&mut self, dir: u64, name: &str, data: &[u8],
        mtime: u64, perms: InodePermissions, directory: bool) -> Result<u64, FsError> {
        if self.sb.magic != MAGIC_V12 { return Err(FsError::Corrupt); }
        match self.lookup(dir, name) {
            Err(FsError::NotFound) => {},
            Ok(_) => return Err(FsError::Exists),
            Err(e) => return Err(e),
        }
        let r = (|| {
            let ino = if directory { self.mkdir_inner(dir, name, mtime)? }
                else { self.create_file_inner(dir, name, data, mtime, FT_FILE)? };
            self.set_permissions_inner(ino, perms)?;
            Ok(ino)
        })();
        self.finish(r)
    }

    /// Publish the bytes of `source` as the whole contents of a file, with
    /// its permissions and mtime, in one generation. `dest` is an existing
    /// inode (kept) or a new name. Copies in bounded chunks: the size is
    /// limited by the volume, not by memory. `verify` sees every copied
    /// chunk and then `None`; unless it accepts, nothing is published.
    pub(crate) fn publish_from_inode(&mut self, source: u64,
        dest: core::result::Result<u64, (u64, &str)>, mtime: u64, perms: InodePermissions,
        verify: &mut dyn FnMut(Option<&[u8]>) -> bool) -> Result<(), FsError> {
        const CHUNK: usize = 256 * BLOCK_SIZE;
        if self.sb.magic != MAGIC_V12 { return Err(FsError::Corrupt); }
        let from = self.stat_inode(source)?;
        if from.file_type != FT_FILE || dest == Ok(source) { return Err(FsError::NotAFile); }
        let size = usize::try_from(from.size.get()).map_err(|_| FsError::NoSpace)?;
        match dest {
            Ok(ino) => {
                let st = self.stat_inode(ino)?;
                if st.file_type != FT_FILE || st.nlink() != 1 { return Err(FsError::NotAFile); }
            }
            Err((dir, name)) => match self.lookup(dir, name) {
                Err(FsError::NotFound) => {},
                Ok(_) => return Err(FsError::Exists),
                Err(e) => return Err(e),
            },
        }
        let mut buf = Vec::new();
        buf.try_reserve_exact(size.min(CHUNK)).map_err(|_| FsError::NoSpace)?;
        buf.resize(size.min(CHUNK), 0);
        let r = (|| {
            let ino = match dest {
                Ok(ino) => { self.replace_contents_inner(ino, &[], mtime)?; ino }
                Err((dir, name)) => self.create_file_inner(dir, name, &[], mtime, FT_FILE)?,
            };
            let mut offset = 0;
            while offset < size {
                let len = (size - offset).min(CHUNK);
                self.read_file_range(source, offset, len, &mut buf[..len])?;
                if !verify(Some(&buf[..len])) { return Err(FsError::Corrupt); }
                self.write_extents_at(ino, offset, &buf[..len])?;
                offset += len;
            }
            if !verify(None) { return Err(FsError::Corrupt); }
            let mut st = self.stat_inode(ino)?;
            st.size = from.size;
            self.put_inode(ino, &st)?;
            self.set_permissions_inner(ino, perms)
        })();
        self.finish(r)
    }

    /// Copy one already-authorized inode into a new name. The source
    /// stays untouched; new extents, dirent and permissions are published
    /// together. A directory is copied shallowly, a symlink literally.
    /// No destination replacement and no shared physical data blocks.
    pub(crate) fn copy_up_owned(&mut self, source: u64, dir: u64, name: &str,
        perms: InodePermissions) -> Result<u64, FsError> {
        let r = self.copy_up_inner(source, dir, name, perms);
        self.finish(r)
    }

    /// Materialize a missing directory chain and its final entry in one
    /// transaction. The caller has checked every source and destination
    /// parent, plus the total quota. No partially published directories.
    pub(crate) fn copy_up_chain_owned(&mut self, dir: u64,
        entries: &[(u64, &str, InodePermissions)]) -> Result<u64, FsError> {
        if entries.is_empty() || entries.len() > 64 { return Err(FsError::NoSpace); }
        let r = (|| {
            let mut parent = dir;
            for (i, &(source,name,perms)) in entries.iter().enumerate() {
                if i+1 < entries.len() && self.stat_inode(source)?.file_type != FT_DIR {
                    return Err(FsError::NotADir);
                }
                parent = self.copy_up_inner(source,parent,name,perms)?;
            }
            Ok(parent)
        })();
        self.finish(r)
    }

    /// Materialize missing parents and a new or copied regular file.
    /// O_TRUNC on a lower file creates an empty owned copy directly,
    /// without reading or allocating the data that will be discarded.
    /// No intermediate generation exposes an untruncated copy.
    pub(crate) fn overlay_open_owned(&mut self, anchor:u64,
        parents:&[(u64,&str,InodePermissions)], name:&str, source:Option<u64>,
        truncate:bool, perms:InodePermissions, mtime:u64, aliases:&[crate::permissions::OverlayAliasPlan]) -> Result<u64,FsError> {
        if self.sb.magic!=MAGIC_V12 || parents.len()>64 || aliases.len()>4096 {return Err(FsError::Corrupt);}
        let r=(|| {
            let mut dir=anchor;
            let mut created=Vec::new();
            for &(origin,component,p) in parents {
                if self.stat_inode(origin)?.file_type!=FT_DIR {return Err(FsError::NotADir);}
                let next=self.copy_up_inner(origin,dir,component,p)?;
                created.push((dir,origin,next));
                dir=next;
            }
            self.guard_image_write(dir)?;
            match self.lookup(dir,name) {
                Ok(_)=>return Err(FsError::Exists),
                Err(FsError::NotFound)=>{},
                Err(e)=>return Err(e),
            }
            let ino=if let Some(source)=source {
                let st=self.stat_inode(source)?;
                if st.file_type!=FT_FILE {return Err(FsError::NotAFile);}
                if st.nlink() as usize!=aliases.len()+1 {return Err(FsError::Corrupt);}
                if !truncate {self.copy_up_inner(source,dir,name,perms)?}
                else {
                    let ino=self.create_file_inner(dir,name,&[],mtime,FT_FILE)?;
                    self.set_permissions_inner(ino,perms)?;
                    ino
                }
            } else {
                if !aliases.is_empty() {return Err(FsError::Corrupt);}
                let ino=self.create_file_inner(dir,name,&[],mtime,FT_FILE)?;
                self.set_permissions_inner(ino,perms)?;
                ino
            };
            self.materialize_overlay_aliases(ino,aliases,&mut created)?;
            Ok(ino)
        })();
        self.finish(r)
    }

    fn materialize_overlay_aliases(&mut self,ino:u64,aliases:&[crate::permissions::OverlayAliasPlan],
        created:&mut Vec<(u64,u64,u64)>)->Result<(),FsError> {
        for alias in aliases {
            let mut parent=alias.anchor;
            for (origin,name,p) in &alias.parents {
                if self.stat_inode(*origin)?.file_type!=FT_DIR {return Err(FsError::NotADir);}
                parent=match self.lookup(parent,name) {
                    Ok(next) if created.contains(&(parent,*origin,next))=>next,
                    Ok(_)=>return Err(FsError::Exists),
                    Err(FsError::NotFound)=>{
                        let next=self.copy_up_inner(*origin,parent,name,*p)?;
                        created.push((parent,*origin,next));
                        next
                    },
                    Err(e)=>return Err(e),
                };
            }
            self.link_inner(ino,parent,&alias.name)?;
        }
        Ok(())
    }

    /// Create a directory or literal symlink and its missing upper
    /// parents in one publication. A preexisting whiteout is retained:
    /// recreating a directory at that name must remain opaque.
    pub(crate) fn overlay_create_owned(&mut self,anchor:u64,
        parents:&[(u64,&str,InodePermissions)],name:&str,target:Option<&str>,
        perms:InodePermissions,mtime:u64)->Result<u64,FsError> {
        if self.sb.magic!=MAGIC_V12 || parents.len()>64 {return Err(FsError::Corrupt);}
        if target.is_some_and(|t|t.is_empty() || t.len()>SYMLINK_MAX || t.as_bytes().contains(&0)) {
            return Err(FsError::NameTooLong);
        }
        let r=(|| {
            let mut dir=anchor;
            for &(source,component,p) in parents {
                if self.stat_inode(source)?.file_type!=FT_DIR {return Err(FsError::NotADir);}
                dir=self.copy_up_inner(source,dir,component,p)?;
            }
            match self.lookup(dir,name) {
                Ok(_)=>return Err(FsError::Exists),
                Err(FsError::NotFound)=>{},
                Err(e)=>return Err(e),
            }
            let ino=match target {
                Some(t)=>self.create_file_inner(dir,name,t.as_bytes(),mtime,FT_SYMLINK)?,
                None=>self.mkdir_inner(dir,name,mtime)?,
            };
            self.set_permissions_inner(ino,perms)?;
            Ok(ino)
        })();
        self.finish(r)
    }

    /// Apply a checked metadata update or resize to a visible upper inode
    /// or copy it up with all missing parents, in one transaction.
    pub(crate) fn overlay_update_owned(&mut self,anchor:u64,
        entries:&[(u64,&str,InodePermissions)],source:u64,perms:Option<InodePermissions>,
        mtime:Option<u64>,size:Option<u64>,now:u64,aliases:&[crate::permissions::OverlayAliasPlan])->Result<(),FsError> {
        if self.sb.magic!=MAGIC_V12 || entries.len()>64 {return Err(FsError::Corrupt);}
        let r=(|| {
            let mut ino=source;
            let mut parent=anchor;
            let mut created=Vec::new();
            if !aliases.is_empty() && (entries.is_empty() || self.stat_inode(source)?.nlink() as usize!=aliases.len()+1) {return Err(FsError::Corrupt);}
            for (i,&(origin,name,p)) in entries.iter().enumerate() {
                let last=i+1==entries.len();
                if !last && self.stat_inode(origin)?.file_type!=FT_DIR {return Err(FsError::NotADir);}
                if last && origin!=source {return Err(FsError::Corrupt);}
                if last && size==Some(0) && self.stat_inode(origin)?.file_type==FT_FILE {
                    match self.lookup(parent,name) {
                        Ok(_)=>return Err(FsError::Exists),
                        Err(FsError::NotFound)=>{},
                        Err(e)=>return Err(e),
                    }
                    ino=self.create_file_inner(parent,name,&[],now,FT_FILE)?;
                    self.set_permissions_inner(ino,p)?;
                }else{ino=self.copy_up_inner(origin,parent,name,p)?;}
                if !last {created.push((parent,origin,ino));}
                parent=ino;
            }
            self.materialize_overlay_aliases(ino,aliases,&mut created)?;
            if let Some(size)=size {
                self.guard_image_write(ino)?;
                let st=self.stat_inode(ino)?;
                if st.file_type!=FT_FILE {return Err(FsError::NotAFile);}
                let old=st.size.get();
                if size<old {self.truncate_inner(ino,size,now)?;}
                else if size>old {
                    let growth=size-old;
                    if growth>1024*1024 || usize::try_from(size).is_err(){return Err(FsError::NoSpace);}
                    let mut zeros=Vec::new();
                    zeros.try_reserve_exact(growth as usize).map_err(|_|FsError::NoSpace)?;
                    zeros.resize(growth as usize,0);
                    self.append_file_inner(ino,&zeros,now)?;
                }
            }
            if let Some(p)=perms {self.set_permissions_inner(ino,p)?;}
            if let Some(t)=mtime {self.set_mtime_inner(ino,t)?;}
            Ok(())
        })();
        self.finish(r)
    }

    /// Publish upper parent copies, an optional upper unlink and the
    /// persistent whiteout together. A failure cannot expose the lower
    /// entry by removing the upper name without its marker.
    pub(crate) fn whiteout_owned(&mut self, dir:u64,
        parents:&[(u64,&str,InodePermissions)], name:&str,
        remove_upper:bool, directory:bool, marker:bool, mtime:u64) -> Result<(),FsError> {
        use crate::permissions::V12_WHITEOUT_DIR;
        if self.sb.magic!=MAGIC_V12 || parents.len()>64 || !(marker || remove_upper) {
            return Err(FsError::Corrupt);
        }
        if name.is_empty() || name=="." || name==".." || name==V12_WHITEOUT_DIR
            || name.len()>NAME_MAX || name.contains('/') || name.as_bytes().contains(&0) {
            return Err(FsError::NameTooLong);
        }
        let r=(|| {
            let mut parent=dir;
            for &(source,component,perms) in parents {
                if self.stat_inode(source)?.file_type!=FT_DIR {return Err(FsError::NotADir);}
                parent=self.copy_up_inner(source,parent,component,perms)?;
            }
            if remove_upper {
                let ino=self.lookup(parent,name)?;
                let kind=self.stat_inode(ino)?.file_type;
                if directory {
                    if kind!=FT_DIR {return Err(FsError::NotADir);}
                    self.remove_whiteout_metadata_inner(ino)?;
                } else if !matches!(kind,FT_FILE|FT_SYMLINK) {
                    return Err(FsError::NotAFile);
                }
                // The raw unlink independently checks that a directory
                // has no remaining ordinary entries.
                self.unlink_inner(parent,name)?;
            } else {
                match self.lookup(parent,name) {
                    Err(FsError::NotFound)=>{},
                    Ok(_)=>return Err(FsError::Exists),
                    Err(e)=>return Err(e),
                }
            }
            // Without a lower entry to hide, the upper removal is enough.
            if marker {self.insert_whiteout_inner(parent,name,mtime)} else {Ok(())}
        })();
        self.finish(r)
    }

    /// The caller verified merged emptiness and every marker before
    /// mutation. Remove only private metadata; never recurse into data.
    fn remove_whiteout_metadata_inner(&mut self, dir:u64) -> Result<(),FsError> {
        use crate::permissions::{V12_WHITEOUT_DIR,WHITEOUT_PERMS};
        let markers=match self.lookup(dir,V12_WHITEOUT_DIR) {
            Ok(ino)=>ino,
            Err(FsError::NotFound)=>return Ok(()),
            Err(e)=>return Err(e),
        };
        if self.stat_inode(markers)?.file_type!=FT_DIR || self.inode_permissions(markers)?!=WHITEOUT_PERMS {
            return Err(FsError::Corrupt);
        }
        let rows=self.read_dir(markers)?;
        if rows.len()>4096 {return Err(FsError::NoSpace);}
        for (name,ino) in rows {
            let st=self.stat_inode(ino)?;
            if st.file_type!=FT_FILE || st.size.get()!=0 || st.nlink()!=1
                || self.inode_permissions(ino)?!=WHITEOUT_PERMS {return Err(FsError::Corrupt);}
            self.unlink_inner(markers,&name)?;
        }
        self.unlink_inner(dir,V12_WHITEOUT_DIR)
    }

    fn insert_whiteout_inner(&mut self,parent:u64,name:&str,mtime:u64) -> Result<(),FsError> {
        use crate::permissions::{V12_WHITEOUT_DIR,WHITEOUT_PERMS};
        let markers=match self.lookup(parent,V12_WHITEOUT_DIR) {
                Ok(ino)=>{
                    if self.stat_inode(ino)?.file_type!=FT_DIR || self.inode_permissions(ino)?!=WHITEOUT_PERMS {
                        return Err(FsError::Corrupt);
                    }
                    ino
                },
                Err(FsError::NotFound)=>{
                    let ino=self.mkdir_inner(parent,V12_WHITEOUT_DIR,mtime)?;
                    self.set_permissions_inner(ino,WHITEOUT_PERMS)?;
                    ino
                },
                Err(e)=>return Err(e),
            };
            match self.lookup(markers,name) {
                Ok(ino)=>{
                    let st=self.stat_inode(ino)?;
                    if st.file_type!=FT_FILE || st.size.get()!=0 || st.nlink()!=1
                        || self.inode_permissions(ino)?!=WHITEOUT_PERMS {return Err(FsError::Corrupt);}
                },
                Err(FsError::NotFound)=>{
                    let ino=self.create_file_inner(markers,name,&[],mtime,FT_FILE)?;
                    self.set_permissions_inner(ino,WHITEOUT_PERMS)?;
                },
                Err(e)=>return Err(e),
            }
        Ok(())
    }

    /// Materialize both parent chains, replace an upper destination,
    /// copy or move the source, and hide its old name in one commit.
    /// Parent plans may share a missing prefix; reuse only directories
    /// created by this transaction from the exact same lower inode.
    pub(crate) fn overlay_rename_owned(&mut self,
        old_anchor:u64, old_parents:&[(u64,&str,InodePermissions)], old_name:&str,
        new_anchor:u64, new_parents:&[(u64,&str,InodePermissions)], new_name:&str,
        source:u64, source_upper:bool, perms:InodePermissions, directory:bool,
        tree:&[crate::permissions::OverlayCopyNode], mtime:u64, file_aliases:&[crate::permissions::OverlayAliasPlan], external:&[(u64,Vec<crate::permissions::OverlayAliasPlan>)]) -> Result<(),FsError> {
        use crate::permissions::OverlayTreeParent;
        if self.sb.magic!=MAGIC_V12 || old_parents.len()+new_parents.len()>128 || tree.len()>512 {
            return Err(FsError::Corrupt);
        }
        let r=(|| {
            let mut created=Vec::new();
            created.try_reserve_exact(old_parents.len()+new_parents.len()).map_err(|_|FsError::NoSpace)?;
            fn parents<D:BlockDevice>(fs:&mut Sosofs<D>, mut dir:u64,
                plan:&[(u64,&str,InodePermissions)], created:&mut Vec<(u64,u64,u64)>)
                -> Result<u64,FsError> {
                for &(origin,name,perms) in plan {
                    if fs.stat_inode(origin)?.file_type!=FT_DIR {return Err(FsError::NotADir);}
                    dir=match fs.lookup(dir,name) {
                        Ok(ino) if created.contains(&(dir,origin,ino))=>ino,
                        Ok(_)=>return Err(FsError::Exists),
                        Err(FsError::NotFound)=>{
                            let ino=fs.copy_up_inner(origin,dir,name,perms)?;
                            created.push((dir,origin,ino));
                            ino
                        },
                        Err(e)=>return Err(e),
                    };
                }
                Ok(dir)
            }
            let old_dir=parents(self,old_anchor,old_parents,&mut created)?;
            let new_dir=parents(self,new_anchor,new_parents,&mut created)?;
            if source_upper && self.lookup(old_dir,old_name)?!=source {return Err(FsError::Corrupt);}
            match self.lookup(new_dir,new_name) {
                Ok(ino)=>{
                    let kind=self.stat_inode(ino)?.file_type;
                    if directory {
                        if kind!=FT_DIR {return Err(FsError::NotADir);}
                        if ino==source {return Err(FsError::Corrupt);}
                        self.remove_whiteout_metadata_inner(ino)?;
                    } else if !matches!(kind,FT_FILE|FT_SYMLINK) {
                        return Err(FsError::NotAFile);
                    }
                    if source_upper && ino==source {return Ok(());}
                    self.unlink_inner(new_dir,new_name)?;
                },
                Err(FsError::NotFound)=>{},
                Err(e)=>return Err(e),
            }
            let destination=if source_upper {
                self.rename_inner(old_dir,old_name,new_dir,new_name,mtime)?;
                source
            } else {
                self.copy_up_inner(source,new_dir,new_name,perms)?
            };
            if !file_aliases.is_empty() {
                if source_upper || directory || self.stat_inode(source)?.file_type!=FT_FILE
                    || self.stat_inode(source)?.nlink() as usize!=file_aliases.len()+1 {
                    return Err(FsError::Corrupt);
                }
                self.materialize_overlay_aliases(destination,file_aliases,&mut created)?;
            }
            // Materialize the visible lower contributions under the
            // moved/copied directory. Keep all existing upper identities.
            let mut copied=Vec::new();
            copied.try_reserve_exact(tree.len()).map_err(|_|FsError::NoSpace)?;
            let mut aliases=alloc::collections::BTreeMap::<u64,u64>::new();
            for node in tree {
                let parent=match node.parent {
                    OverlayTreeParent::Root=>destination,
                    OverlayTreeParent::Existing(ino)=>ino,
                    OverlayTreeParent::Copied(index)=>*copied.get(index).ok_or(FsError::Corrupt)?,
                };
                if !directory {return Err(FsError::Corrupt);}
                let kind=self.stat_inode(node.source)?.file_type;
                let ino=if kind==FT_FILE {
                    if let Some(&ino)=aliases.get(&node.source) {
                        self.link_inner(ino,parent,&node.name)?;
                        ino
                    } else {
                        let ino=self.copy_up_inner(node.source,parent,&node.name,node.perms)?;
                        aliases.insert(node.source,ino);
                        ino
                    }
                } else {self.copy_up_inner(node.source,parent,&node.name,node.perms)?};
                copied.push(ino);
            }
            for (origin,plans) in external {
                let ino=*aliases.get(origin).ok_or(FsError::Corrupt)?;
                self.materialize_overlay_aliases(ino,plans,&mut created)?;
            }
            // Do not merge unrelated lower children at the new location.
            if directory {self.insert_whiteout_inner(new_dir,new_name,mtime)?;}
            self.insert_whiteout_inner(old_dir,old_name,mtime)
        })();
        self.finish(r)
    }

    /// Copy a lower source if necessary, materialize both parent
    /// chains and link the upper inode. Never link to a physical lower.
    pub(crate) fn overlay_link_owned(&mut self,old_anchor:u64,
        old_parents:&[(u64,&str,InodePermissions)],old_name:&str,
        new_anchor:u64,new_parents:&[(u64,&str,InodePermissions)],new_name:&str,
        source:u64,source_upper:bool,perms:InodePermissions,aliases:&[crate::permissions::OverlayAliasPlan])->Result<(),FsError> {
        if self.sb.magic!=MAGIC_V12 || old_parents.len()+new_parents.len()>128 {
            return Err(FsError::Corrupt);
        }
        let r=(|| {
            let mut created=Vec::new();
            created.try_reserve_exact(old_parents.len()+new_parents.len()).map_err(|_|FsError::NoSpace)?;
            fn parents<D:BlockDevice>(fs:&mut Sosofs<D>,mut dir:u64,
                plan:&[(u64,&str,InodePermissions)],created:&mut Vec<(u64,u64,u64)>)
                ->Result<u64,FsError> {
                for &(origin,name,p) in plan {
                    if fs.stat_inode(origin)?.file_type!=FT_DIR {return Err(FsError::NotADir);}
                    dir=match fs.lookup(dir,name) {
                        Ok(ino) if created.contains(&(dir,origin,ino))=>ino,
                        Ok(_)=>return Err(FsError::Exists),
                        Err(FsError::NotFound)=>{
                            let ino=fs.copy_up_inner(origin,dir,name,p)?;
                            created.push((dir,origin,ino));ino
                        },
                        Err(e)=>return Err(e),
                    };
                }
                Ok(dir)
            }
            let old_dir=parents(self,old_anchor,old_parents,&mut created)?;
            let new_dir=parents(self,new_anchor,new_parents,&mut created)?;
            let ino=if source_upper {
                if self.lookup(old_dir,old_name)?!=source {return Err(FsError::Corrupt);}
                source
            }else{
                if self.stat_inode(source)?.nlink() as usize!=aliases.len()+1 {return Err(FsError::Corrupt);}
                self.copy_up_inner(source,old_dir,old_name,perms)?
            };
            if source_upper && !aliases.is_empty() {return Err(FsError::Corrupt);}
            self.materialize_overlay_aliases(ino,aliases,&mut created)?;
            self.link_inner(ino,new_dir,new_name)
        })();
        self.finish(r)
    }

    fn copy_up_inner(&mut self, source:u64, dir:u64, name:&str,
        perms:InodePermissions) -> Result<u64,FsError> {
        if self.sb.magic != MAGIC_V12 { return Err(FsError::Corrupt); }
        if name.is_empty() || name == "." || name == ".." || name.len() > NAME_MAX
            || name.contains('/') || name.as_bytes().contains(&0) { return Err(FsError::NameTooLong); }
        self.check_dir(dir)?;
        match self.lookup(dir, name) {
            Ok(_) => return Err(FsError::Exists),
            Err(FsError::NotFound) => {},
            Err(e) => return Err(e),
        }
        let st = self.stat_inode(source)?;
        let mtime = st.mtime.get();
        let size = usize::try_from(st.size.get()).map_err(|_| FsError::NoSpace)?;
        // Bound work per transaction, not just temporary memory.
        if size > 16 * 1024 * 1024 { return Err(FsError::NoSpace); }
        let ino = match st.file_type {
                FT_DIR => self.mkdir_inner(dir, name, mtime)?,
                FT_SYMLINK => {
                    let target = self.readlink(source)?;
                    self.create_file_inner(dir, name, target.as_bytes(), mtime, FT_SYMLINK)?
                }
                FT_FILE => {
                    let ino = self.create_file_inner(dir, name, &[], mtime, FT_FILE)?;
                    // Copy in aligned chunks. Never allocate a whole file
                    // in the kernel; read_file_range verifies source CRCs.
                    let mut buf = Vec::new();
                    const CHUNK: usize = 16 * BLOCK_SIZE;
                    buf.try_reserve_exact(CHUNK).map_err(|_| FsError::NoSpace)?;
                    buf.resize(CHUNK, 0);
                    let mut offset = 0;
                    while offset < size {
                        let len = (size - offset).min(CHUNK);
                        self.read_file_range(source, offset, len, &mut buf[..len])?;
                        self.write_extents_at(ino, offset, &buf[..len])?;
                        offset += len;
                    }
                    let mut copied = self.stat_inode(ino)?;
                    copied.size = st.size;
                    self.put_inode(ino, &copied)?;
                    ino
                }
                _ => return Err(FsError::Corrupt),
            };
        self.set_permissions_inner(ino, perms)?;
        Ok(ino)
    }

    /// Create a link and its owner in a single transaction, with no
    /// replacement of an existing name.
    pub(crate) fn symlink_owned(&mut self, dir: u64, name: &str, target: &str,
        mtime: u64, perms: InodePermissions) -> Result<u64, FsError> {
        if self.sb.magic != MAGIC_V12 { return Err(FsError::Corrupt); }
        if target.is_empty() || target.len() > SYMLINK_MAX || target.as_bytes().contains(&0)
            || name.is_empty() || name == "." || name == ".." || name.contains('/')
            || name.as_bytes().contains(&0) { return Err(FsError::NameTooLong); }
        match self.lookup(dir, name) {
            Err(FsError::NotFound) => {},
            Ok(_) => return Err(FsError::Exists),
            Err(e) => return Err(e),
        }
        let r = (|| {
            let ino = self.create_file_inner(dir, name, target.as_bytes(), mtime, FT_SYMLINK)?;
            self.set_permissions_inner(ino, perms)?;
            Ok(ino)
        })();
        self.finish(r)
    }

    pub fn mkdir(&mut self, dir: u64, name: &str, mtime: u64) -> Result<u64, FsError> {
        let r = self.mkdir_inner(dir, name, mtime);
        self.finish(r)
    }

    pub fn create_file(
        &mut self,
        dir: u64,
        name: &str,
        data: &[u8],
        mtime: u64,
    ) -> Result<u64, FsError> {
        let r = self.create_file_inner(dir, name, data, mtime, FT_FILE);
        self.finish(r)
    }

    /// Atomically create a new regular file, never replace an existing name.
    /// Caller holds exclusive access to this filesystem for the entire operation.
    pub fn create_file_exclusive(&mut self, dir: u64, name: &str, data: &[u8], mtime: u64)
        -> Result<u64, FsError>
    {
        self.check_dir(dir)?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/')
            || name.as_bytes().contains(&0) || name.len() > NAME_MAX {
            return Err(FsError::NameTooLong);
        }
        match self.lookup(dir, name) {
            Ok(_) => return Err(FsError::Exists),
            Err(FsError::NotFound) => {},
            Err(e) => return Err(e),
        }
        let r = self.create_file_inner(dir, name, data, mtime, FT_FILE);
        self.finish(r)
    }

    /// Create a link without following or replacing an existing dirent.
    pub fn symlink(&mut self, dir:u64, name:&str, target:&str, mtime:u64) -> Result<u64, FsError> {
        if target.is_empty() || target.len()>SYMLINK_MAX || target.as_bytes().contains(&0) ||
            name.is_empty() || name=="." || name==".." || name.contains('/') || name.as_bytes().contains(&0) {
            return Err(FsError::NameTooLong);
        }
        let r=self.create_file_inner(dir,name,target.as_bytes(),mtime,FT_SYMLINK);
        self.finish(r)
    }

    /// Añade bytes al final de un fichero existente (escritura streaming).
    pub fn append_file(&mut self, ino: u64, data: &[u8], mtime: u64) -> Result<(), FsError> {
        let r = self.append_file_inner(ino, data, mtime);
        self.finish(r).map(|_| ())
    }

    pub fn unlink(&mut self, dir: u64, name: &str) -> Result<(), FsError> {
        let r = self.unlink_inner(dir, name);
        self.finish(r)
    }

    /// Renombra o mueve un dirent (mismo volumen).
    pub fn rename(
        &mut self,
        old_dir: u64,
        old_name: &str,
        new_dir: u64,
        new_name: &str,
        mtime: u64,
    ) -> Result<(), FsError> {
        let r = self.rename_inner(old_dir, old_name, new_dir, new_name, mtime);
        self.finish(r)
    }

    /// Replace a non-directory destination and move a name in one CoW
    /// transaction. The caller must authorize both parents and victims
    /// under the same exclusive borrow. Legacy rename is unchanged.
    pub(crate) fn rename_replace_owned(
        &mut self, old_dir: u64, old_name: &str,
        new_dir: u64, new_name: &str, mtime: u64,
    ) -> Result<(), FsError> {
        if self.sb.magic != MAGIC_V12 { return Err(FsError::Corrupt); }
        let source = self.lookup(old_dir, old_name)?;
        if !matches!(self.stat_inode(source)?.file_type, FT_FILE | FT_SYMLINK) {
            return Err(FsError::NotAFile);
        }
        let victim = match self.lookup(new_dir, new_name) {
            Ok(ino) => {
                if !matches!(self.stat_inode(ino)?.file_type, FT_FILE | FT_SYMLINK) {
                    return Err(FsError::NotAFile);
                }
                // POSIX rename of two names for the same inode is a no-op.
                if ino == source { return Ok(()); }
                Some(ino)
            }
            Err(FsError::NotFound) => None,
            Err(e) => return Err(e),
        };
        let result = (|| {
            if victim.is_some() { self.unlink_inner(new_dir, new_name)?; }
            self.rename_inner(old_dir, old_name, new_dir, new_name, mtime)
        })();
        self.finish(result)
    }

    /// Directory move/replacement in one transaction. The authorized
    /// caller supplies the actual resolved destination ancestry, not a
    /// textual prefix (symlinks may change the destination).
    pub(crate) fn rename_directory_owned(
        &mut self, old_dir: u64, old_name: &str,
        new_dir: u64, new_name: &str, ancestry: &[u64], scope_root:u64, mtime: u64,
    ) -> Result<(), FsError> {
        if self.sb.magic != MAGIC_V12 { return Err(FsError::Corrupt); }
        let source = self.lookup(old_dir, old_name)?;
        if source == ROOT_INODE || self.stat_inode(source)?.file_type != FT_DIR {
            return Err(FsError::NotADir);
        }
        if source==scope_root || ancestry.first() != Some(&scope_root) || ancestry.last() != Some(&new_dir)
            || ancestry.contains(&source) {
            return Err(FsError::Corrupt);
        }
        let victim = match self.lookup(new_dir, new_name) {
            Ok(ino) => {
                if ino == source {
                    return if old_dir == new_dir && old_name == new_name {
                        Ok(())
                    } else { Err(FsError::Corrupt) };
                }
                if ino == ROOT_INODE || self.stat_inode(ino)?.file_type != FT_DIR {
                    return Err(FsError::NotADir);
                }
                Some(ino)
            }
            Err(FsError::NotFound) => None,
            Err(e) => return Err(e),
        };
        let result = (|| {
            // unlink_inner refuses a nonempty directory before changing it.
            if victim.is_some() { self.unlink_inner(new_dir, new_name)?; }
            self.rename_inner(old_dir, old_name, new_dir, new_name, mtime)
        })();
        self.finish(result)
    }

    /// Trunca un fichero a `new_size` bytes.
    pub fn truncate_file(&mut self, ino: u64, new_size: u64, mtime: u64) -> Result<(), FsError> {
        let r = self.truncate_inner(ino, new_size, mtime);
        self.finish(r).map(|_| ())
    }

    /// Actualiza solo el mtime de un inode.
    pub fn set_mtime(&mut self, ino: u64, mtime: u64) -> Result<(), FsError> {
        let r = self.set_mtime_inner(ino, mtime);
        self.finish(r)
    }

    fn check_dir(&mut self, dir: u64) -> Result<(), FsError> {
        if self.stat_inode(dir)?.file_type != FT_DIR {
            return Err(FsError::NotADir);
        }
        Ok(())
    }

    fn insert_dirent(&mut self, dir: u64, name: &str, child: u64) -> Result<(), FsError> {
        if name.len() > NAME_MAX || name.is_empty() || name == "." || name == ".."
            || name.contains('/') || name.as_bytes().contains(&0) {
            return Err(FsError::NameTooLong);
        }
        let mut de =
            DirentItem {
                child: child.into(),
                name_len: name.len() as u8,
                _pad: [0; 7],
                name: [0; NAME_MAX],
            };
        de.name[..name.len()].copy_from_slice(name.as_bytes());
        // Sondeo lineal si el hash colisiona con otro nombre.
        let mut off = name_hash(name.as_bytes());
        loop {
            let k = Key { inode: dir, kind: KIND_DIRENT, offset: off };
            let mut out = Vec::new();
            self.scan_range(k, k, &mut out)?;
            if out.is_empty() {
                let mut payload = [0u8; ITEM_PAYLOAD];
                payload[..core::mem::size_of::<DirentItem>()].copy_from_slice(de.as_bytes());
                return self.tree_insert(k, &payload);
            }
            off = off.wrapping_add(1);
        }
    }

    /// Clave exacta del dirent de `name` en `dir` (el offset pudo sondearse).
    fn dirent_key(&mut self, dir: u64, name: &str) -> Result<Key, FsError> {
        let (min, max) = Key::range(dir, KIND_DIRENT);
        let mut out = Vec::new();
        self.scan_range(min, max, &mut out)?;
        for (key, payload) in &out {
            let (de, _) = DirentItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
            if de.name_bytes() == name.as_bytes() {
                return Ok(*key);
            }
        }
        Err(FsError::NotFound)
    }

    fn mkdir_inner(&mut self, dir: u64, name: &str, mtime: u64) -> Result<u64, FsError> {
        self.guard_image_write(dir)?;
        self.check_dir(dir)?;
        match self.lookup(dir, name) {
            Ok(_) => return Err(FsError::Exists),
            Err(FsError::NotFound) => {},
            Err(e) => return Err(e),
        }
        let ino = self.next_inode;
        self.next_inode = self.next_inode.checked_add(1).ok_or(FsError::NoSpace)?;
        let inode =
            InodeItem { file_type: FT_DIR, _pad: [0; 7], size: 0.into(), mtime: mtime.into() };
        let mut payload = [0u8; ITEM_PAYLOAD];
        payload[..core::mem::size_of::<InodeItem>()].copy_from_slice(inode.as_bytes());
        self.tree_insert(Key::inode(ino), &payload)?;
        self.insert_dirent(dir, name, ino)?;
        Ok(ino)
    }

    fn create_file_inner(
        &mut self,
        dir: u64,
        name: &str,
        data: &[u8],
        mtime: u64,
        kind: u8,
    ) -> Result<u64, FsError> {
        self.guard_image_write(dir)?;
        self.check_dir(dir)?;
        match self.lookup(dir, name) {
            Ok(existing) => {
                if kind == FT_SYMLINK { return Err(FsError::Exists); }
                if self.stat_inode(existing)?.file_type == FT_DIR {
                    return Err(FsError::NotAFile);
                }
                self.unlink_inner(dir, name)?;
            }
            Err(FsError::NotFound) => {},
            Err(e) => return Err(e),
        }
        let ino = self.next_inode;
        self.next_inode = self.next_inode.checked_add(1).ok_or(FsError::NoSpace)?;
        let inode = InodeItem {
            file_type: kind,
            _pad: [0; 7],
            size: (data.len() as u64).into(),
            mtime: mtime.into(),
        };
        let mut payload = [0u8; ITEM_PAYLOAD];
        payload[..core::mem::size_of::<InodeItem>()].copy_from_slice(inode.as_bytes());
        self.tree_insert(Key::inode(ino), &payload)?;

        self.write_new_extents(ino,data)?;
        self.insert_dirent(dir, name, ino)?;
        Ok(ino)
    }

    fn write_new_extents(&mut self,ino:u64,data:&[u8])->Result<(),FsError>{
        self.write_extents_at(ino, 0, data)
    }

    /// Write dense data at an aligned file offset, splitting when the
    /// allocator cannot find a contiguous extent of the requested size.
    fn write_extents_at(&mut self, ino: u64, base: usize, data: &[u8]) -> Result<(), FsError> {
        if base % BLOCK_SIZE != 0 { return Err(FsError::Corrupt); }
        base.checked_add(data.len()).ok_or(FsError::NoSpace)?;
        let mut off = 0usize;
        while off < data.len() {
            let restante = data.len() - off;
            let want = (restante.div_ceil(BLOCK_SIZE) as u64).min(EXTENT_MAX_BLOCKS);
            let (start, got) = self.alloc_extent(want)?;
            let chunk_len = restante.min(got as usize * BLOCK_SIZE);
            let mut padded = vec![0u8; got as usize * BLOCK_SIZE];
            padded[..chunk_len].copy_from_slice(&data[off..off + chunk_len]);
            for (j, bloque) in padded.chunks(BLOCK_SIZE).enumerate() {
                self.dev
                    .write_block(start + j as u64, bloque.try_into().unwrap())
                    .map_err(|_| FsError::Io)?;
            }
            let ext = ExtentItem {
                start_block: start.into(),
                block_count: (got as u32).into(),
                crc: crate::crc32c(&padded).into(),
            };
            let mut payload = [0u8; ITEM_PAYLOAD];
            payload[..core::mem::size_of::<ExtentItem>()].copy_from_slice(ext.as_bytes());
            self.tree_insert(Key { inode: ino, kind: KIND_EXTENT, offset: (base + off) as u64 }, &payload)?;
            off += chunk_len;
        }

        Ok(())
    }

    /// Rewrite the touched extents using a bounded working buffer per
    /// chunk, but publish the whole request in a single transaction.
    /// No holes in the unencrypted v12 format.
    pub(crate) fn write_v12_at(&mut self,ino:u64,offset:usize,data:&[u8],mtime:u64)
        ->Result<usize,FsError>{
        if self.sb.magic!=MAGIC_V12{return Err(FsError::Corrupt);}
        let result=(||{
            offset.checked_add(data.len()).ok_or(FsError::NoSpace)?;
            if data.is_empty(){return self.write_v12_at_inner(ino,offset,data,mtime);}
            let mut done=0usize;
            for chunk in data.chunks(crate::permissions::DESCRIPTOR_IO_MAX){
                let pos=offset.checked_add(done).ok_or(FsError::NoSpace)?;
                let n=self.write_v12_at_inner(ino,pos,chunk,mtime)?;
                if n!=chunk.len(){return Err(FsError::Corrupt);}
                done=done.checked_add(n).ok_or(FsError::NoSpace)?;
            }
            Ok(done)
        })();
        self.finish(result)
    }

    /// Dense zero-extension for the legacy v12 format. Stage all
    /// chunks before one commit; a later allocation failure rolls the
    /// entire request back. A reusable buffer replaces a growth-sized
    /// allocation, and the transaction's physical limits still apply.
    pub(crate) fn extend_v12_zeroes(&mut self,ino:u64,new_size:u64,mtime:u64)
        ->Result<(),FsError>{
        if self.sb.magic!=MAGIC_V12{return Err(FsError::Corrupt);}
        let result=(||{
            self.guard_image_write(ino)?;
            let st=self.stat_inode(ino)?;
            if st.file_type!=FT_FILE{return Err(FsError::NotAFile);}
            let mut pos=usize::try_from(st.size.get()).map_err(|_|FsError::NoSpace)?;
            let end=usize::try_from(new_size).map_err(|_|FsError::NoSpace)?;
            if end<pos{return Err(FsError::Corrupt);}
            let capacity=(end-pos).min(crate::permissions::DESCRIPTOR_IO_MAX);
            let mut zeros=Vec::new();
            zeros.try_reserve_exact(capacity).map_err(|_|FsError::NoSpace)?;
            zeros.resize(capacity,0);
            while pos<end{
                let n=(end-pos).min(capacity);
                if self.write_v12_at_inner(ino,pos,&zeros[..n],mtime)?!=n{
                    return Err(FsError::Corrupt);
                }
                pos=pos.checked_add(n).ok_or(FsError::NoSpace)?;
            }
            Ok(())
        })();
        self.finish(result)
    }

    fn write_v12_at_inner(&mut self, ino: u64, offset: usize, data: &[u8], mtime: u64)
        -> Result<usize, FsError> {
        self.guard_image_write(ino)?;
        let mut st = self.stat_inode(ino)?;
        if st.file_type != FT_FILE { return Err(FsError::NotAFile); }
        let size = usize::try_from(st.size.get()).map_err(|_| FsError::NoSpace)?;
        let end = offset.checked_add(data.len()).ok_or(FsError::NoSpace)?;
        if offset > size { return Err(FsError::Corrupt); }
        if data.is_empty() { return Ok(0); }
        let (min, max) = Key::range(ino, KIND_EXTENT);
        let mut extents = Vec::new();
        self.scan_range(min, max, &mut extents)?;
        let mut base = offset;
        let mut old_end = offset;
        let mut touched = Vec::new();
        let mut expected = 0usize;
        for (key, payload) in extents {
            let (ext, _) = ExtentItem::read_from_prefix(&payload).map_err(|_| FsError::Corrupt)?;
            let pos = usize::try_from(key.offset).map_err(|_| FsError::Corrupt)?;
            let count = u64::from(ext.block_count.get());
            let start = ext.start_block.get();
            if pos != expected || pos >= size || count == 0 || count > EXTENT_MAX_BLOCKS
                || start < 2 || start.checked_add(count).is_none_or(|b| b > self.block_count()) {
                return Err(FsError::Corrupt);
            }
            let physical_end = pos.checked_add(count as usize * BLOCK_SIZE).ok_or(FsError::Corrupt)?;
            expected = physical_end;
            // Include the last partial extent when appending at EOF, so
            // the next extent key always starts on a block boundary.
            if physical_end > offset && pos < end {
                base = base.min(pos);
                old_end = old_end.max(physical_end.min(size));
                touched.push((key, start, count));
            }
        }
        if expected < size || base % BLOCK_SIZE != 0 { return Err(FsError::Corrupt); }
        let length = end.max(old_end).checked_sub(base).ok_or(FsError::Corrupt)?;
        // At most two boundary extents plus the input.
        if length > 2 * EXTENT_MAX_BLOCKS as usize * BLOCK_SIZE + data.len() {
            return Err(FsError::Corrupt);
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|_| FsError::NoSpace)?;
        bytes.resize(length, 0);
        if old_end > base {
            self.read_file_range(ino, base, old_end - base, &mut bytes[..old_end - base])?;
        }
        bytes[offset - base..end - base].copy_from_slice(data);
        for (key, start, count) in touched {
            for b in start..start + count { self.free_block(b); }
            self.tree_delete(key)?;
        }
        self.write_extents_at(ino, base, &bytes)?;
        st.size = (size.max(end) as u64).into();
        st.mtime = mtime.into();
        self.put_inode(ino, &st)?;
        Ok(data.len())
    }

    /// Replace contents in place, preserving inode identity and link count.
    pub fn replace_contents(&mut self,ino:u64,data:&[u8],mtime:u64)->Result<(),FsError>{
        let r=self.replace_contents_inner(ino,data,mtime);
        self.finish(r)
    }
    fn replace_contents_inner(&mut self,ino:u64,data:&[u8],mtime:u64)->Result<(),FsError>{
        self.guard_image_write(ino)?;
        let mut st=self.stat_inode(ino)?;
        if st.file_type!=FT_FILE{return Err(FsError::NotAFile)}
        self.release_extents(ino)?;
        self.write_new_extents(ino,data)?;
        st.size=(data.len() as u64).into();st.mtime=mtime.into();
        self.put_inode(ino,&st)
    }
    fn put_inode(&mut self,ino:u64,st:&InodeItem)->Result<(),FsError>{
        let mut payload=[0u8;ITEM_PAYLOAD];
        payload[..core::mem::size_of::<InodeItem>()].copy_from_slice(st.as_bytes());
        self.tree_insert(Key::inode(ino),&payload)
    }
    fn release_extents(&mut self,ino:u64)->Result<(),FsError>{
        let (min,max)=Key::range(ino,KIND_EXTENT);
        let mut extents=Vec::new();
        self.scan_range(min,max,&mut extents)?;
        for (key,payload) in &extents{
            let (ext,_)=ExtentItem::read_from_prefix(payload).map_err(|_|FsError::Corrupt)?;
            for i in 0..ext.block_count.get() as u64{self.free_block(ext.start_block.get()+i);}
            self.tree_delete(*key)?;
        }
        Ok(())
    }
    /// Add a name for an existing regular inode; no new data blocks.
    pub fn link(&mut self,ino:u64,dir:u64,name:&str)->Result<(),FsError>{
        let r=self.link_inner(ino,dir,name);
        self.finish(r)
    }
    fn link_inner(&mut self,ino:u64,dir:u64,name:&str)->Result<(),FsError>{
        // A mounted single file must keep exactly one name.
        self.guard_image_remove(ino)?;
        self.guard_image_write(dir)?;
        self.check_dir(dir)?;
        if name.is_empty()||name=="."||name==".."||name.contains('/')||name.as_bytes().contains(&0)||name.len()>NAME_MAX{return Err(FsError::NameTooLong)}
        match self.lookup(dir,name){Ok(_)=>return Err(FsError::Exists),Err(FsError::NotFound)=>{},Err(e)=>return Err(e)}
        let mut st=self.stat_inode(ino)?;
        if st.file_type!=FT_FILE{return Err(FsError::NotAFile)}
        st.set_nlink(st.nlink().checked_add(1).ok_or(FsError::NoSpace)?);
        self.put_inode(ino,&st)?;
        self.insert_dirent(dir,name,ino)
    }

    fn append_file_inner(&mut self, ino: u64, data: &[u8], mtime: u64) -> Result<u64, FsError> {
        self.guard_image_write(ino)?;
        if data.is_empty() {
            return Ok(ino);
        }
        let st = self.stat_inode(ino)?;
        if st.file_type != FT_FILE {
            return Err(FsError::NotAFile);
        }
        let size = usize::try_from(st.size.get()).map_err(|_| FsError::NoSpace)?;
        let new_size = size.checked_add(data.len()).ok_or(FsError::NoSpace)?;

        // La clave de un extent es un offset de fichero **alineado a bloque**:
        // así los emite `create_file_inner` y así los interpreta
        // `read_file_range`, que calcula `ext_end = key.offset + bloques*4096`.
        //
        // AVERÍA: esto arrancaba en `off = st.size`, el tamaño actual a pelo. Al
        // añadir a un fichero de 6 bytes, el extent nuevo se indexaba en el
        // offset 6 y se solapaba con el que cubre [0, 4096): al leer, los rangos
        // se contaban dos veces, `written` pasaba de `len` y el kernel moría en
        // `fs.rs` con «range end index 9 out of range for slice of length 6».
        // Y como `sys_write` pasa por aquí, le ocurría a **cualquier** escritura
        // de tamaño no múltiplo de 4096.
        //
        // No basta con alinear al bloque que contiene `size`: ese bloque puede
        // estar en medio de un extent de varios bloques, y un extent nuevo a
        // mitad de otro vuelve a solaparse. Hay que reescribir desde el
        // principio del **último extent**, que sí es una clave existente y
        // alineada; así el `tree_insert` lo reemplaza en vez de añadir uno que
        // pise.
        let (min, max) = Key::range(ino, KIND_EXTENT);
        let mut extents = Vec::new();
        self.scan_range(min, max, &mut extents)?;
        let base = extents.last().map(|(k, _)| k.offset as usize).unwrap_or(0);
        if base > size {
            return Err(FsError::Corrupt);
        }

        // Lo que ya había en ese último extent se reescribe junto con lo nuevo.
        let previo = size - base;
        let mut buf = Vec::new();
        buf.try_reserve(previo.checked_add(data.len()).ok_or(FsError::NoSpace)?)
            .map_err(|_| FsError::NoSpace)?;
        if previo > 0 {
            buf.resize(previo, 0);
            self.read_file_range(ino, base, previo, &mut buf)?;
        }
        buf.extend_from_slice(data);
        // The last extent is replaced, not retained as an unreachable
        // allocation. Frozen blocks stay protected until publication.
        if let Some((key, payload)) = extents.last() {
            let (ext, _) = ExtentItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
            let start = ext.start_block.get();
            let count = u64::from(ext.block_count.get());
            if count == 0 || count > EXTENT_MAX_BLOCKS || start < 2
                || start.checked_add(count).is_none_or(|end| end > self.block_count()) {
                return Err(FsError::Corrupt);
            }
            for b in start..start + count { self.free_block(b); }
            self.tree_delete(*key)?;
        }

        let mut payload_inode = [0u8; ITEM_PAYLOAD];
        let inode = InodeItem {
            file_type: FT_FILE,
            _pad: st._pad,
            size: (new_size as u64).into(),
            mtime: mtime.into(),
        };
        payload_inode[..core::mem::size_of::<InodeItem>()].copy_from_slice(inode.as_bytes());
        self.tree_insert(Key::inode(ino), &payload_inode)?;

        self.write_extents_at(ino, base, &buf)?;
        Ok(ino)
    }

    fn unlink_inner(&mut self, dir: u64, name: &str) -> Result<(), FsError> {
        self.guard_image_write(dir)?;
        let dirent_key = self.dirent_key(dir, name)?;
        let ino = self.lookup(dir, name)?;
        self.guard_image_remove(ino)?;
        let st = self.stat_inode(ino)?;

        if st.file_type==FT_FILE && st.nlink()>1 {
            let mut st=st;
            st.set_nlink(st.nlink()-1);
            self.put_inode(ino,&st)?;
            self.tree_delete(dirent_key)?;
            return Ok(())
        }
        if st.file_type == FT_DIR {
            let (min, max) = Key::range(ino, KIND_DIRENT);
            let mut out = Vec::new();
            self.scan_range(min, max, &mut out)?;
            if !out.is_empty() {
                return Err(FsError::DirNotEmpty);
            }
        } else {
            // Liberar los datos y borrar los items EXTENT.
            let (min, max) = Key::range(ino, KIND_EXTENT);
            let mut extents = Vec::new();
            self.scan_range(min, max, &mut extents)?;
            for (key, payload) in &extents {
                let (ext, _) =
                    ExtentItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
                for i in 0..ext.block_count.get() as u64 {
                    self.free_block(ext.start_block.get() + i);
                }
                self.tree_delete(*key)?;
            }
        }
        self.tree_delete(Key::inode(ino))?;
        self.tree_delete(dirent_key)?;
        Ok(())
    }

    fn rename_inner(
        &mut self,
        old_dir: u64,
        old_name: &str,
        new_dir: u64,
        new_name: &str,
        mtime: u64,
    ) -> Result<(), FsError> {
        self.guard_image_write(old_dir)?;
        self.guard_image_write(new_dir)?;
        let guarded_source=self.lookup(old_dir,old_name)?;
        self.guard_image_remove(guarded_source)?;
        self.check_dir(old_dir)?;
        self.check_dir(new_dir)?;
        if new_name.is_empty() || old_name.is_empty() {
            return Err(FsError::NameTooLong);
        }
        match self.lookup(new_dir, new_name) {
            Ok(_) => return Err(FsError::Exists),
            Err(FsError::NotFound) => {},
            Err(e) => return Err(e),
        }
        let ino = self.lookup(old_dir, old_name)?;
        let old_key = self.dirent_key(old_dir, old_name)?;
        self.tree_delete(old_key)?;
        self.insert_dirent(new_dir, new_name, ino)?;
        let st = self.stat_inode(ino)?;
        let inode = InodeItem {
            file_type: st.file_type,
            _pad: st._pad,
            size: st.size,
            mtime: mtime.into(),
        };
        let mut payload = [0u8; ITEM_PAYLOAD];
        payload[..core::mem::size_of::<InodeItem>()].copy_from_slice(inode.as_bytes());
        self.tree_insert(Key::inode(ino), &payload)?;
        Ok(())
    }

    fn truncate_inner(&mut self, ino: u64, new_size: u64, mtime: u64) -> Result<(), FsError> {
        self.guard_image_write(ino)?;
        let st = self.stat_inode(ino)?;
        if st.file_type != FT_FILE {
            return Err(FsError::NotAFile);
        }
        let old_size = st.size.get();
        if new_size >= old_size {
            let inode = InodeItem {
                file_type: FT_FILE,
                _pad: st._pad,
                size: new_size.into(),
                mtime: mtime.into(),
            };
            let mut payload = [0u8; ITEM_PAYLOAD];
            payload[..core::mem::size_of::<InodeItem>()].copy_from_slice(inode.as_bytes());
            self.tree_insert(Key::inode(ino), &payload)?;
            return Ok(());
        }
        let new_size_usize = new_size as usize;
        let (min, max) = Key::range(ino, KIND_EXTENT);
        let mut extents = Vec::new();
        self.scan_range(min, max, &mut extents)?;
        for (key, payload) in &extents {
            let off = key.offset as usize;
            let (ext, _) = ExtentItem::read_from_prefix(payload).map_err(|_| FsError::Corrupt)?;
            let ext_end = off + ext.block_count.get() as usize * BLOCK_SIZE;
            if off >= new_size_usize {
                for i in 0..ext.block_count.get() as u64 {
                    self.free_block(ext.start_block.get() + i);
                }
                self.tree_delete(*key)?;
            } else if ext_end > new_size_usize {
                let keep = new_size_usize - off;
                // Read the entire surviving prefix before dropping the old
                // extent. A fragmented allocation may need several extents;
                // never publish just the first allocation with the full size.
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(keep).map_err(|_| FsError::NoSpace)?;
                bytes.resize(keep, 0);
                self.read_file_range(ino, off, keep, &mut bytes)?;
                for i in 0..ext.block_count.get() as u64 {
                    self.free_block(ext.start_block.get() + i);
                }
                self.tree_delete(*key)?;
                self.write_extents_at(ino, off, &bytes)?;
            }
        }
        let inode = InodeItem {
            file_type: FT_FILE,
            _pad: st._pad,
            size: new_size.into(),
            mtime: mtime.into(),
        };
        let mut payload = [0u8; ITEM_PAYLOAD];
        payload[..core::mem::size_of::<InodeItem>()].copy_from_slice(inode.as_bytes());
        self.tree_insert(Key::inode(ino), &payload)?;
        Ok(())
    }

    fn set_mtime_inner(&mut self, ino: u64, mtime: u64) -> Result<(), FsError> {
        let st = self.stat_inode(ino)?;
        let inode = InodeItem {
            file_type: st.file_type,
            _pad: st._pad,
            size: st.size,
            mtime: mtime.into(),
        };
        let mut payload = [0u8; ITEM_PAYLOAD];
        payload[..core::mem::size_of::<InodeItem>()].copy_from_slice(inode.as_bytes());
        self.tree_insert(Key::inode(ino), &payload)?;
        Ok(())
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use crate::builder::build_image;
    use crate::fs::{FsError, Sosofs};
    use crate::layout::ROOT_INODE;
    use block_dev::MemBlockDevice;

    fn vacio(suffix: &str) -> Sosofs<MemBlockDevice> {
        let dir = std::env::temp_dir().join(std::format!("sosofs-raiz-publicable-{}-{suffix}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut dev = MemBlockDevice::new(4096);
        build_image(&dir, &mut dev).unwrap();
        Sosofs::mount(dev).unwrap()
    }

    #[test]
    fn exclusive_create_preserves_existing_inode_and_bytes() {
        let mut fs = vacio("exclusive");
        let ino = fs.create_file_exclusive(ROOT_INODE, "lock", b"first", 0).unwrap();
        let generation = fs.generation();
        assert!(matches!(fs.create_file_exclusive(ROOT_INODE, "lock", b"second", 0), Err(FsError::Exists)));
        assert_eq!(fs.generation(), generation);
        assert_eq!(fs.lookup(ROOT_INODE, "lock").unwrap(), ino);
        assert_eq!(fs.read_file(ino).unwrap(), b"first");
        fs.symlink(ROOT_INODE, "alias", "lock", 0).unwrap();
        assert!(matches!(fs.create_file_exclusive(ROOT_INODE, "alias", b"bad", 0), Err(FsError::Exists)));
        assert_eq!(fs.read_file(ino).unwrap(), b"first");
    }

    #[test]
    fn invalid_dirent_names_do_not_publish_or_remove_source() {
        let mut fs = vacio("invalid-names");
        let ino = fs.create_file(ROOT_INODE, "source", b"keep", 0).unwrap();
        let generation = fs.generation();
        for name in [".", "..", "a/b", "a\0b", ""] {
            assert!(fs.mkdir(ROOT_INODE, name, 0).is_err());
            assert!(fs.create_file(ROOT_INODE, name, b"bad", 0).is_err());
            assert!(fs.rename(ROOT_INODE, "source", ROOT_INODE, name, 0).is_err());
            assert_eq!(fs.generation(), generation);
            assert_eq!(fs.lookup(ROOT_INODE, "source").unwrap(), ino);
            assert_eq!(fs.read_file(ino).unwrap(), b"keep");
        }
    }

    #[test]
    fn global_physical_floor_counts_frozen_and_staged_blocks() {
        let mut fs=vacio("global-reserve");
        let available=fs.allocatable_blocks().unwrap();
        assert_eq!(available,fs.free_blocks());
        let allocated=fs.alloc_run(1).unwrap();
        assert_eq!(fs.allocatable_blocks().unwrap(),available-1);
        fs.free_block(allocated);
        assert_eq!(fs.allocatable_blocks().unwrap(),available);
        // The currently committed bitmap is still frozen even if its
        // blocks have been released from the staged generation.
        let old=fs.bitmap_start();
        fs.free_block(old);
        assert_eq!(fs.allocatable_blocks().unwrap(),available);
        assert_eq!(fs.free_blocks(),available+1);
        fs.rollback();
        fs.global_capacity_reserve=Some(available-1);
        fs.alloc_run(1).unwrap();
        assert_eq!(fs.alloc_run(1),Err(FsError::NoSpace));
        fs.rollback();
        assert_eq!(fs.allocatable_blocks().unwrap(),available);
        // Reserve also applies to the bitmap needed to publish a change.
        fs.global_capacity_reserve=Some(available);
        fs.dirty=true;
        let generation=fs.generation();
        assert_eq!(fs.commit(),Err(FsError::NoSpace));
        assert_eq!(fs.generation(),generation);
        assert_eq!(fs.allocatable_blocks().unwrap(),available);
        fs.global_capacity_reserve=None;
        fs.create_file(ROOT_INODE,"after",b"ok",0).unwrap();
    }

    #[test]
    fn bitmap_reservation_failure_rolls_back_direct_commit() {
        let mut fs = vacio("bitmap-reservation");
        let generation = fs.generation();
        let bitmap = fs.bitmap.clone();
        let root = fs.tree_root;
        fs.dirty = true;
        fs.transaction_block_limit = Some(0);
        assert!(matches!(fs.commit(), Err(FsError::NoSpace)));
        assert_eq!(fs.generation(), generation);
        assert_eq!(fs.bitmap, bitmap);
        assert_eq!(fs.tree_root, root);
        assert!(!fs.dirty);
        assert_eq!(fs.transaction_allocated, 0);
        fs.transaction_block_limit = None;
        fs.create_file(ROOT_INODE, "after", b"ok", 0).unwrap();
    }

    #[test]
    fn no_publica_si_la_raiz_no_esta_asignada() {
        let mut fs = vacio("root");
        fs.create_file(ROOT_INODE, "ancla", b"raiz", 0).unwrap();
        let generacion = fs.generation();
        let b = fs.tree_root;
        fs.bitmap[(b / 8) as usize] &= !(1 << (b % 8));
        fs.dirty = true;
        let err = fs.commit();
        assert!(matches!(err, Err(FsError::Corrupt)), "{err:?}");
        assert_eq!(fs.generation(), generacion);
        assert!(fs.resolve("/ancla").is_ok());
    }
}
