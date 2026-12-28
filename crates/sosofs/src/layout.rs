//! Estructuras on-disk de sosofs v1. Todas little-endian y sin requisitos
//! de alineación (tipos de zerocopy), para leerlas de buffers arbitrarios.

use block_dev::BLOCK_SIZE;
use zerocopy::little_endian::{U16, U32, U64};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

pub const MAGIC: [u8; 8] = *b"SOSOFS11";
/// Reserved for the permission-aware format; not mountable yet.
pub const MAGIC_V12: [u8; 8] = *b"SOSOFS12";
/// Offline migration fence. Legacy kernels reject this magic.
pub const MAGIC_MIGRATING: [u8; 8] = *b"SOSOFSMG";

/// Refuse writable mounting when any slot advertises an incompatible format
/// or migration, even if its checksum is invalid. Never fall back to v11.
/// Classification for inspection tools. Never use an unknown or migration
/// marker as permission to initialize or reformat a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatMarker { Legacy10, Legacy11, Permissions12, Migrating, UnknownSosofs, Other }
pub fn format_marker(block: &[u8]) -> FormatMarker {
    if block.starts_with(&MAGIC) { FormatMarker::Legacy11 }
    else if block.starts_with(&MAGIC_V10) { FormatMarker::Legacy10 }
    else if block.starts_with(&MAGIC_V12) { FormatMarker::Permissions12 }
    else if block.starts_with(&MAGIC_MIGRATING) { FormatMarker::Migrating }
    else if block.starts_with(b"SOSOFS") { FormatMarker::UnknownSosofs }
    else { FormatMarker::Other }
}

/// Disk installation/reinitialization must not treat a permission-aware,
/// interrupted or unknown SosoFS format as a disposable legacy image.
pub fn protects_against_reinitialization(block: &[u8]) -> bool {
    matches!(format_marker(block), FormatMarker::Permissions12 | FormatMarker::Migrating | FormatMarker::UnknownSosofs)
}

/// A GPT root with any permission-aware/migrating/unknown marker must
/// remain reserved to Soso even if the other slot is missing or legacy.
/// This is device discovery, not permission to mount or mutate it.
pub fn reserves_gpt_root(first: &[u8], second: &[u8]) -> bool {
    protects_against_reinitialization(first) || protects_against_reinitialization(second)
        || (matches!(format_marker(first), FormatMarker::Legacy11 | FormatMarker::Other)
            && matches!(format_marker(second), FormatMarker::Legacy11 | FormatMarker::Other)
            && (format_marker(first) == FormatMarker::Legacy11 || format_marker(second) == FormatMarker::Legacy11))
}

#[cfg(test)]
#[test]
fn gpt_root_reservation_is_independent_of_mount_compatibility() {
    assert!(reserves_gpt_root(&MAGIC_V12, &MAGIC));
    assert!(reserves_gpt_root(&MAGIC, &MAGIC_MIGRATING));
    assert!(reserves_gpt_root(b"SOSOFS99", &[0; 8]));
    assert!(reserves_gpt_root(&[0; 8], &MAGIC_V12));
    assert!(reserves_gpt_root(&MAGIC, &[0; 8]));
    assert!(!reserves_gpt_root(&MAGIC_V10, &MAGIC));
    assert!(!reserves_gpt_root(&[0; 8], &[0; 8]));
}

// Experimental encrypted SosoFS must remain an incompatible unknown
// format here. The plaintext mount and initialization paths must not
// interpret its recognizable prefix as permission to mount or reformat.
#[cfg(test)]
#[test]
fn encrypted_candidate_marker_is_not_a_legacy_or_permission_mount() {
    for encrypted in [b"SOSOFSE1",b"SOSOFSE2",b"SOSOFSE3",b"SOSOFSE4"] {
    assert_eq!(format_marker(encrypted),FormatMarker::UnknownSosofs);
    assert!(incompatible_superblock_marker(encrypted));
    assert!(protects_against_reinitialization(encrypted));
    assert!(reserves_gpt_root(encrypted,&[0;8]));
    assert!(reserves_gpt_root(&[0;8],encrypted));
    assert!(reserves_gpt_root(&MAGIC,encrypted));
    assert!(!looks_like_sosofs(encrypted));
    }
}

pub fn incompatible_superblock_marker(block: &[u8]) -> bool {
    block.starts_with(&MAGIC_MIGRATING) || (block.starts_with(b"SOSOFS")
        && !block.starts_with(&MAGIC))
}
/// Generación anterior: `DISK_FLAG_SOSO` / reinstalar, no montar.
pub const MAGIC_V10: [u8; 8] = *b"SOSOFS10";

/// Primer sector de p2: soso actual o v10 (clonar/reinstalar es seguro).
pub fn looks_like_sosofs(sector: &[u8]) -> bool {
    sector.starts_with(&MAGIC) || sector.starts_with(&MAGIC_V10)
}
pub const ROOT_INODE: u64 = 1;
pub const NAME_MAX: usize = 255;
/// Tamaño máximo de un extent en bloques (128 KiB): acota la memoria
/// necesaria para verificar su checksum de una pieza.
pub const EXTENT_MAX_BLOCKS: u64 = 32;

// Tipos de item (campo `kind` de la clave).
pub const KIND_INODE: u8 = 1;
pub const KIND_DIRENT: u8 = 2;
pub const KIND_EXTENT: u8 = 3;

// Tipos de inode.
pub const FT_FILE: u8 = 1;
pub const FT_DIR: u8 = 2;
/// Symbolic link: target bytes stored in ordinary checksummed extents.
pub const FT_SYMLINK: u8 = 3;
pub const SYMLINK_MAX: usize = 4096;

/// Clave lógica del árbol. El orden derivado (inode, kind, offset) ES el
/// orden on-disk: no reordenar los campos.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Key {
    pub inode: u64,
    pub kind: u8,
    pub offset: u64,
}

impl Key {
    pub const MIN: Key = Key { inode: 0, kind: 0, offset: 0 };
    pub const MAX: Key = Key { inode: u64::MAX, kind: u8::MAX, offset: u64::MAX };

    pub fn inode(ino: u64) -> Key {
        Key { inode: ino, kind: KIND_INODE, offset: 0 }
    }

    /// Rango completo de un tipo de item dentro de un inode.
    pub fn range(ino: u64, kind: u8) -> (Key, Key) {
        (
            Key { inode: ino, kind, offset: 0 },
            Key { inode: ino, kind, offset: u64::MAX },
        )
    }
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
pub struct DiskKey {
    pub inode: U64,
    pub offset: U64,
    pub kind: u8,
    pub _pad: [u8; 7],
}

impl DiskKey {
    pub const SIZE: usize = 24;

    pub fn from_key(k: Key) -> Self {
        Self { inode: k.inode.into(), offset: k.offset.into(), kind: k.kind, _pad: [0; 7] }
    }

    pub fn key(&self) -> Key {
        Key { inode: self.inode.get(), kind: self.kind, offset: self.offset.get() }
    }
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
pub struct Superblock {
    pub magic: [u8; 8],
    /// crc32c de los bytes del superbloque a partir de `generation`.
    pub crc: U32,
    pub generation: U64,
    pub block_count: U64,
    pub tree_root: U64,
    pub bitmap_start: U64,
    pub bitmap_blocks: U32,
    pub next_inode: U64,
}

impl Superblock {
    pub const SIZE: usize = 56;
    /// Offset del primer byte cubierto por el crc (tras magic + crc).
    pub const CRC_FROM: usize = 12;

    pub fn parse(block: &[u8; BLOCK_SIZE]) -> Option<Superblock> {
        let (sb, _) = Superblock::read_from_prefix(block).ok()?;
        if sb.magic != MAGIC {
            return None;
        }
        if crate::crc32c(&block[Self::CRC_FROM..Self::SIZE]) != sb.crc.get() {
            return None;
        }
        Some(sb)
    }

    /// Serializa al principio de un bloque, sellando el crc.
    pub fn write_to_block(&self, block: &mut [u8; BLOCK_SIZE]) {
        block[..Self::SIZE].copy_from_slice(self.as_bytes());
        let crc = crate::crc32c(&block[Self::CRC_FROM..Self::SIZE]);
        block[8..12].copy_from_slice(&crc.to_le_bytes());
    }
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
pub struct NodeHeader {
    /// crc32c de los bytes [4..BLOCK_SIZE] del nodo.
    pub crc: U32,
    pub generation: U64,
    /// Bloque donde este nodo espera vivir: detecta punteros desviados.
    pub expected_block: U64,
    /// 0 = hoja; >0 = interno.
    pub level: u8,
    pub _pad: u8,
    pub nkeys: U16,
    pub _pad2: [u8; 8],
}

pub const NODE_HEADER_SIZE: usize = 32;
/// Hoja: DiskKey (24) + payload (64).
pub const ITEM_PAYLOAD: usize = 272;
pub const LEAF_ENTRY: usize = DiskKey::SIZE + ITEM_PAYLOAD; // 296
pub const LEAF_CAP: usize = (BLOCK_SIZE - NODE_HEADER_SIZE) / LEAF_ENTRY; // 13
/// Interno: DiskKey (24) + hijo (8).
pub const INT_ENTRY: usize = DiskKey::SIZE + 8; // 32
pub const INT_CAP: usize = (BLOCK_SIZE - NODE_HEADER_SIZE) / INT_ENTRY; // 127

// ---- payloads (64 bytes, rellenos con ceros) ----

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy, Debug)]
#[repr(C)]
pub struct InodeItem {
    pub file_type: u8,
    pub _pad: [u8; 7],
    pub size: U64,
    /// Segundos desde epoch.
    pub mtime: U64,
}

impl InodeItem {
    /// Legacy zero padding represents one link. Explicit counts are stored
    /// little-endian in the first four reserved bytes.
    pub fn nlink(&self)->u32 {
        u32::from_le_bytes(self._pad[..4].try_into().unwrap()).max(1)
    }
    pub fn set_nlink(&mut self,n:u32){
        self._pad[..4].copy_from_slice(&n.to_le_bytes());
    }
}

/// V12 inode metadata encoding, in the existing fixed-size leaf payload.
/// Do not write this extension to a mounted v11 filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InodePermissions {
    pub uid: u32,
    pub gid: u32,
    pub mode: u16,
}

impl InodePermissions {
    const OFFSET: usize = 24;
    const END: usize = 40;
    const TAG: [u8; 4] = *b"PRM1";

    pub fn decode(payload: &[u8; ITEM_PAYLOAD]) -> Option<Self> {
        let p = &payload[Self::OFFSET..Self::END];
        if p[..4] != Self::TAG || p[14..16] != [0; 2] { return None; }
        let uid = u32::from_le_bytes(p[4..8].try_into().ok()?);
        let gid = u32::from_le_bytes(p[8..12].try_into().ok()?);
        let mode = u16::from_le_bytes(p[12..14].try_into().ok()?);
        if uid == u32::MAX || gid == u32::MAX || mode & !0o7777 != 0 { return None; }
        Some(Self { uid, gid, mode })
    }

    /// Encode only in a staging payload, leaving the legacy inode bytes intact.
    /// No filesystem write path calls this until migration is implemented.
    pub fn encode(self, payload: &mut [u8; ITEM_PAYLOAD]) -> bool {
        if self.uid == u32::MAX || self.gid == u32::MAX || self.mode & !0o7777 != 0 {
            return false;
        }
        let p = &mut payload[Self::OFFSET..Self::END];
        p[..4].copy_from_slice(&Self::TAG);
        p[4..8].copy_from_slice(&self.uid.to_le_bytes());
        p[8..12].copy_from_slice(&self.gid.to_le_bytes());
        p[12..14].copy_from_slice(&self.mode.to_le_bytes());
        p[14..16].fill(0);
        true
    }
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
pub struct DirentItem {
    pub child: U64,
    pub name_len: u8,
    pub _pad: [u8; 7],
    pub name: [u8; NAME_MAX],
}

impl DirentItem {
    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..(self.name_len as usize).min(NAME_MAX)]
    }
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy, Debug)]
#[repr(C)]
pub struct ExtentItem {
    pub start_block: U64,
    pub block_count: U32,
    /// crc32c de los datos del extent, incluido el relleno del último bloque.
    pub crc: U32,
}

/// Hash FNV-1a de 64 bits para el offset de los dirents.
pub fn name_hash(name: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in name {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_extension_preserves_legacy_inode_and_link_count() {
        let mut inode = InodeItem { file_type: FT_FILE, _pad: [0; 7],
            size: 123.into(), mtime: 456.into() };
        inode.set_nlink(3);
        let mut payload = [0; ITEM_PAYLOAD];
        let size = core::mem::size_of::<InodeItem>();
        assert_eq!(size, 24);
        payload[..size].copy_from_slice(inode.as_bytes());
        let original = payload;
        assert!(InodePermissions::decode(&payload).is_none());
        let perms = InodePermissions { uid: 1000, gid: 100, mode: 0o640 };
        assert!(perms.encode(&mut payload));
        assert_eq!(InodePermissions::decode(&payload), Some(perms));
        assert_eq!(&payload[..size], &original[..size]);
        assert_eq!(&payload[40..], &original[40..]);
        let (st, _) = InodeItem::read_from_prefix(&payload).unwrap();
        assert_eq!(st.nlink(), 3);
        assert_eq!(st.size.get(), 123);
    }

    #[test]
    fn permission_extension_rejects_invalid_metadata() {
        let mut payload = [0; ITEM_PAYLOAD];
        for perms in [
            InodePermissions { uid: u32::MAX, gid: 0, mode: 0o600 },
            InodePermissions { uid: 0, gid: u32::MAX, mode: 0o600 },
            InodePermissions { uid: 0, gid: 0, mode: 0x8000 },
        ] {
            assert!(!perms.encode(&mut payload));
            assert_eq!(payload, [0; ITEM_PAYLOAD]);
        }
        assert!(InodePermissions { uid: 0, gid: 0, mode: 0o1755 }.encode(&mut payload));
        payload[39] = 1;
        assert!(InodePermissions::decode(&payload).is_none());
    }

    #[test]
    fn migration_and_future_markers_fence_legacy_fallback() {
        for magic in [MAGIC_V12, MAGIC_MIGRATING, *b"SOSOFS13", MAGIC_V10] {
            let mut block = [0; BLOCK_SIZE];
            block[..8].copy_from_slice(&magic);
            assert!(incompatible_superblock_marker(&block));
            assert!(Superblock::parse(&block).is_none());
        }
        assert!(protects_against_reinitialization(&MAGIC_V12));
        assert!(protects_against_reinitialization(&MAGIC_MIGRATING));
        assert!(protects_against_reinitialization(b"SOSOFS99"));
        assert!(!protects_against_reinitialization(&MAGIC));
        assert!(!protects_against_reinitialization(&MAGIC_V10));
        assert!(!incompatible_superblock_marker(&MAGIC));
        assert!(!incompatible_superblock_marker(&[0; 8]));
    }

    #[test]
    fn looks_like_sosofs_accepts_v10_and_v11() {
        assert!(looks_like_sosofs(&MAGIC));
        assert!(looks_like_sosofs(&MAGIC_V10));
        assert!(!looks_like_sosofs(b"XXXXXXXX"));
        assert!(!looks_like_sosofs(b""));
    }
}
