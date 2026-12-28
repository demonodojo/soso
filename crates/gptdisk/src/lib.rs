//! Tablas de particiones GPT: leer, reubicar y reescribir.
//!
//! Todo son funciones puras sobre búferes de sectores; el crate no hace E/S ni
//! reserva memoria, así que sirve igual en el instalador de userspace (con las
//! syscalls `disk_read`/`disk_write`) que en un test del host.
//!
//! El caso de uso es el instalador: `soso-install` clona el USB live sector a
//! sector sobre un NVMe más grande, y el clon hereda una GPT que describe el
//! pendrive — cabecera de respaldo a mitad del disco, última partición del
//! tamaño del USB y los mismos GUID que el original, que dejarían al firmware
//! sin forma de distinguir los dos discos. [`relayout`] y [`reseed_guids`]
//! arreglan justo eso.

#![cfg_attr(not(test), no_std)]

use core::fmt;

pub const SECTOR: usize = 512;

/// Translate a partition-relative sector request without permitting overflow
/// or access to adjacent partitions. The entire request must fit before IO.
pub fn checked_partition_lba(first: u64, sectors: u64, relative: u64, count: u64) -> Option<u64> {
    let end = relative.checked_add(count)?;
    if end > sectors || sectors == 0 { return None; }
    first.checked_add(sectors - 1)?;
    let start = first.checked_add(relative)?;
    if count != 0 { start.checked_add(count - 1)?; }
    Some(start)
}

#[cfg(test)]
#[test]
fn partition_io_never_escapes_or_wraps() {
    assert_eq!(checked_partition_lba(2048, 1024, 0, 8), Some(2048));
    assert_eq!(checked_partition_lba(2048, 1024, 1016, 8), Some(3064));
    assert_eq!(checked_partition_lba(2048, 1024, 1017, 8), None);
    assert_eq!(checked_partition_lba(2048, 1024, 1024, 1), None);
    assert_eq!(checked_partition_lba(2048, 1024, u64::MAX, 2), None);
    assert_eq!(checked_partition_lba(u64::MAX - 2, 8, 0, 1), None);
    assert_eq!(checked_partition_lba(0, 0, 0, 0), None);
}
pub const SIGNATURE: &[u8; 8] = b"EFI PART";
/// Tamaño mínimo de cabecera que exige la UEFI spec (2.8, tabla 5-5).
pub const MIN_HEADER_SIZE: u32 = 92;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// El sector 1 no empieza por `EFI PART`.
    BadSignature,
    /// Cabecera con campos imposibles (tamaño, número de entradas…).
    BadHeader,
    /// El búfer de entradas no cubre `num_entries * entry_size`.
    ShortEntries,
    /// El disco destino no da para la tabla más las particiones que ya hay.
    TooSmall,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Error::BadSignature => "sin firma EFI PART",
            Error::BadHeader => "cabecera GPT inválida",
            Error::ShortEntries => "búfer de entradas incompleto",
            Error::TooSmall => "disco destino demasiado pequeño",
        };
        f.write_str(s)
    }
}

/// Strict read-only admission errors. Kept separate from the historical
/// editing parser so existing resize/recovery callers can retain their
/// explicitly chosen recovery policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationError {
    Header(Error),
    HeaderCrc,
    Geometry,
    EntriesCrc,
    Partition,
    Disagreement,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Header(e) => write!(f, "GPT header: {e}"),
            Self::HeaderCrc => f.write_str("GPT header CRC mismatch"),
            Self::Geometry => f.write_str("unsupported or inconsistent GPT geometry"),
            Self::EntriesCrc => f.write_str("GPT entries CRC mismatch"),
            Self::Partition => f.write_str("invalid, overlapping or duplicate GPT partition"),
            Self::Disagreement => f.write_str("primary and backup GPT disagree"),
        }
    }
}

/// Validate one header before allocating or reading its entry array.
/// Requires a complete disk image with primary LBA 1 and backup at the
/// final sector. This intentionally does not repair truncated/cloned GPTs.
pub fn validate_header(sec: &[u8], disk_sectors: u64, lba: u64) -> Result<Header, ValidationError> {
    let hdr = Header::parse(sec).map_err(ValidationError::Header)?;
    let mut copy = [0u8; SECTOR];
    copy.copy_from_slice(&sec[..SECTOR]);
    let expected = rd32(&copy, 16);
    copy[16..20].fill(0);
    if crc32_ieee(&copy[..hdr.header_size as usize]) != expected {
        return Err(ValidationError::HeaderCrc);
    }
    let final_lba = disk_sectors.checked_sub(1).ok_or(ValidationError::Geometry)?;
    if disk_sectors < 68 || hdr.revision != 0x0001_0000
        || hdr.entry_size > 4096 || hdr.my_lba != lba || hdr.disk_guid.is_zero()
        || hdr.first_usable < 2 || hdr.first_usable > hdr.last_usable || hdr.last_usable >= final_lba {
        return Err(ValidationError::Geometry);
    }
    let end = hdr.entries_lba.checked_add(hdr.entries_sectors()).ok_or(ValidationError::Geometry)?;
    let valid = if lba == 1 {
        hdr.alternate_lba == final_lba && hdr.entries_lba >= 2 && end <= hdr.first_usable
    } else if lba == final_lba {
        hdr.alternate_lba == 1 && hdr.entries_lba > hdr.last_usable && end <= lba
    } else { false };
    if !valid { return Err(ValidationError::Geometry); }
    Ok(hdr)
}

/// Validate a complete entry array, including entries after the Soso
/// partitions. Bounded by validate_header (512 entries); no allocation.
/// The caller must pass the same header sector and validated header.
pub fn validate_entries(sec: &[u8], hdr: &Header, entries: &[u8]) -> Result<(), ValidationError> {
    if sec.len() < SECTOR || hdr.num_entries == 0 || hdr.num_entries > 512
        || hdr.entry_size < 128 || hdr.entry_size > 4096 || hdr.entry_size % 8 != 0 {
        return Err(ValidationError::Geometry);
    }
    let bytes = entries.get(..hdr.entries_bytes()).ok_or(ValidationError::Header(Error::ShortEntries))?;
    if crc32_ieee(bytes) != rd32(sec, 88) { return Err(ValidationError::EntriesCrc); }
    for i in 0..hdr.num_entries as usize {
        let e = entry(bytes, hdr, i).ok_or(ValidationError::Partition)?;
        if !entry_used(e) { continue; }
        let first = entry_first_lba(e);
        let last = entry_last_lba(e);
        let id = entry_unique(e);
        if first < hdr.first_usable || first > last || last > hdr.last_usable || id.is_zero() {
            return Err(ValidationError::Partition);
        }
        for j in 0..i {
            let other = entry(bytes, hdr, j).ok_or(ValidationError::Partition)?;
            if entry_used(other) && (id == entry_unique(other)
                || first <= entry_last_lba(other) && entry_first_lba(other) <= last) {
                return Err(ValidationError::Partition);
            }
        }
    }
    Ok(())
}

/// Compare independently validated primary and backup headers and arrays.
/// Padding past the declared entries is not part of the GPT CRC.
pub fn validate_mirror(a: &Header, entries: &[u8], b: &Header, backup: &[u8]) -> Result<(), ValidationError> {
    if a.my_lba != 1 || b.alternate_lba != 1 || a.alternate_lba != b.my_lba
        || a.revision != b.revision || a.disk_guid != b.disk_guid
        || a.first_usable != b.first_usable || a.last_usable != b.last_usable
        || a.num_entries != b.num_entries || a.entry_size != b.entry_size
        || a.header_size != b.header_size || a.num_entries == 0 || a.num_entries > 512
        || a.entry_size < 128 || a.entry_size > 4096 || a.entry_size % 8 != 0 {
        return Err(ValidationError::Disagreement);
    }
    let size = a.entries_bytes();
    if entries.get(..size).is_none() || entries.get(..size) != backup.get(..size) {
        return Err(ValidationError::Disagreement);
    }
    Ok(())
}

// ---------------------------------------------------------------- GUID

/// GUID de 16 bytes tal y como está en disco (los tres primeros campos en
/// little-endian, los dos últimos en big-endian: el famoso «mixed endian»).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Guid(pub [u8; 16]);

impl Guid {
    pub const ZERO: Guid = Guid([0u8; 16]);

    pub fn is_zero(&self) -> bool {
        self.0.iter().all(|&b| b == 0)
    }

    /// Parsea la forma canónica `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
    pub fn parse(s: &str) -> Option<Guid> {
        let b = s.as_bytes();
        if b.len() != 36 || b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
            return None;
        }
        let mut nib = [0u8; 32];
        let mut n = 0;
        for &c in b {
            if c == b'-' {
                continue;
            }
            nib[n] = hex_val(c)?;
            n += 1;
        }
        let byte = |i: usize| (nib[i * 2] << 4) | nib[i * 2 + 1];
        let mut g = [0u8; 16];
        // Campos 1-3 al revés, 4-5 tal cual.
        g[0] = byte(3);
        g[1] = byte(2);
        g[2] = byte(1);
        g[3] = byte(0);
        g[4] = byte(5);
        g[5] = byte(4);
        g[6] = byte(7);
        g[7] = byte(6);
        for i in 8..16 {
            g[i] = byte(i);
        }
        Some(Guid(g))
    }
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let g = &self.0;
        write!(
            f,
            "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-",
            g[3], g[2], g[1], g[0], g[5], g[4], g[7], g[6], g[8], g[9]
        )?;
        for &b in &g[10..16] {
            write!(f, "{b:02X}")?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- CRC32

/// CRC32 IEEE (polinomio reflejado 0xEDB88320). Ojo: GPT usa este, no el
/// crc32c de sosofs.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

// ---------------------------------------------------------------- Cabecera

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub revision: u32,
    pub header_size: u32,
    pub my_lba: u64,
    pub alternate_lba: u64,
    pub first_usable: u64,
    pub last_usable: u64,
    pub disk_guid: Guid,
    pub entries_lba: u64,
    pub num_entries: u32,
    pub entry_size: u32,
}

impl Header {
    pub fn parse(sec: &[u8]) -> Result<Header, Error> {
        if sec.len() < SECTOR {
            return Err(Error::BadHeader);
        }
        if &sec[0..8] != SIGNATURE {
            return Err(Error::BadSignature);
        }
        let header_size = rd32(sec, 12);
        if !(MIN_HEADER_SIZE..=SECTOR as u32).contains(&header_size) {
            return Err(Error::BadHeader);
        }
        let num_entries = rd32(sec, 80);
        let entry_size = rd32(sec, 84);
        if num_entries == 0 || num_entries > 512 || entry_size < 128 || entry_size % 8 != 0 {
            return Err(Error::BadHeader);
        }
        let mut disk_guid = [0u8; 16];
        disk_guid.copy_from_slice(&sec[56..72]);
        Ok(Header {
            revision: rd32(sec, 8),
            header_size,
            my_lba: rd64(sec, 24),
            alternate_lba: rd64(sec, 32),
            first_usable: rd64(sec, 40),
            last_usable: rd64(sec, 48),
            disk_guid: Guid(disk_guid),
            entries_lba: rd64(sec, 72),
            num_entries,
            entry_size,
        })
    }

    /// Bytes que ocupa el array de entradas.
    pub fn entries_bytes(&self) -> usize {
        self.num_entries as usize * self.entry_size as usize
    }

    /// Sectores que ocupa el array de entradas, redondeando hacia arriba.
    pub fn entries_sectors(&self) -> u64 {
        self.entries_bytes().div_ceil(SECTOR) as u64
    }

    /// Serializa a un sector, con los dos CRC ya recalculados.
    pub fn render(&self, entries: &[u8]) -> [u8; SECTOR] {
        let mut sec = [0u8; SECTOR];
        sec[0..8].copy_from_slice(SIGNATURE);
        wr32(&mut sec, 8, self.revision);
        wr32(&mut sec, 12, self.header_size);
        // 16..20: CRC de la cabecera, a cero mientras se calcula.
        wr64(&mut sec, 24, self.my_lba);
        wr64(&mut sec, 32, self.alternate_lba);
        wr64(&mut sec, 40, self.first_usable);
        wr64(&mut sec, 48, self.last_usable);
        sec[56..72].copy_from_slice(&self.disk_guid.0);
        wr64(&mut sec, 72, self.entries_lba);
        wr32(&mut sec, 80, self.num_entries);
        wr32(&mut sec, 84, self.entry_size);
        let n = self.entries_bytes().min(entries.len());
        wr32(&mut sec, 88, crc32_ieee(&entries[..n]));
        let crc = crc32_ieee(&sec[..self.header_size as usize]);
        wr32(&mut sec, 16, crc);
        sec
    }
}

// ---------------------------------------------------------------- Entradas

/// Vista sobre la entrada `i` del array.
pub fn entry<'a>(entries: &'a [u8], hdr: &Header, i: usize) -> Option<&'a [u8]> {
    let sz = hdr.entry_size as usize;
    let off = i.checked_mul(sz)?;
    entries.get(off..off + sz)
}

pub fn set_entry_first_lba(e: &mut [u8], lba: u64) {
    wr64(e, 32, lba);
}

pub fn set_entry_last_lba(e: &mut [u8], lba: u64) {
    wr64(e, 40, lba);
}

/// Entrada mutable `i` del array GPT.
pub fn entry_mut<'a>(entries: &'a mut [u8], hdr: &Header, i: usize) -> Option<&'a mut [u8]> {
    let sz = hdr.entry_size as usize;
    let off = i.checked_mul(sz)?;
    entries.get_mut(off..off + sz)
}

pub fn entry_used(e: &[u8]) -> bool {
    e[0..16].iter().any(|&b| b != 0)
}

pub fn entry_type(e: &[u8]) -> Guid {
    let mut g = [0u8; 16];
    g.copy_from_slice(&e[0..16]);
    Guid(g)
}

pub fn entry_unique(e: &[u8]) -> Guid {
    let mut g = [0u8; 16];
    g.copy_from_slice(&e[16..32]);
    Guid(g)
}

pub fn entry_first_lba(e: &[u8]) -> u64 {
    rd64(e, 32)
}

pub fn entry_last_lba(e: &[u8]) -> u64 {
    rd64(e, 40)
}

/// Nombre de la partición (UTF-16LE, 36 code units) volcado a ASCII; los
/// caracteres fuera de ASCII se sustituyen por `?`. Devuelve cuántos bytes
/// escribió.
pub fn entry_name_ascii(e: &[u8], out: &mut [u8]) -> usize {
    let mut n = 0;
    for i in 0..36 {
        let off = 56 + i * 2;
        if off + 1 >= e.len() || n >= out.len() {
            break;
        }
        let c = u16::from_le_bytes([e[off], e[off + 1]]);
        if c == 0 {
            break;
        }
        out[n] = if (0x20..0x7F).contains(&c) { c as u8 } else { b'?' };
        n += 1;
    }
    n
}

/// Índice de la última entrada usada, o `None` si la tabla está vacía.
pub fn last_used(entries: &[u8], hdr: &Header) -> Option<usize> {
    let mut best: Option<(u64, usize)> = None;
    for i in 0..hdr.num_entries as usize {
        let Some(e) = entry(entries, hdr, i) else {
            break;
        };
        if !entry_used(e) {
            continue;
        }
        let last = entry_last_lba(e);
        if best.is_none_or(|(lba, _)| last >= lba) {
            best = Some((last, i));
        }
    }
    best.map(|(_, i)| i)
}

/// Número de particiones definidas.
pub fn used_count(entries: &[u8], hdr: &Header) -> usize {
    (0..hdr.num_entries as usize)
        .filter(|&i| entry(entries, hdr, i).is_some_and(entry_used))
        .count()
}

// ---------------------------------------------------------------- Relayout

/// Dónde va cada trozo de la tabla en el disco destino.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub primary_header_lba: u64,
    pub primary_entries_lba: u64,
    pub backup_entries_lba: u64,
    pub backup_header_lba: u64,
    pub entries_sectors: u64,
}

/// Adapta una GPT clonada al tamaño real del disco: recoloca la cabecera de
/// respaldo al final, recalcula `last_usable` y estira la última partición
/// usada hasta llenar el disco.
///
/// No encoge nada: si alguna partición existente no cabe en `disk_sectors`
/// devuelve [`Error::TooSmall`] sin tocar la tabla.
pub fn relayout(hdr: &mut Header, entries: &mut [u8], disk_sectors: u64) -> Result<Plan, Error> {
    if entries.len() < hdr.entries_bytes() {
        return Err(Error::ShortEntries);
    }
    let esec = hdr.entries_sectors();
    // Falta sitio para MBR + cabecera + tabla en los dos extremos.
    if disk_sectors < 2 * esec + 4 {
        return Err(Error::TooSmall);
    }
    let backup_header_lba = disk_sectors - 1;
    let backup_entries_lba = backup_header_lba - esec;
    let last_usable = backup_entries_lba - 1;
    let first_usable = 2 + esec;
    if last_usable <= first_usable {
        return Err(Error::TooSmall);
    }

    for i in 0..hdr.num_entries as usize {
        let Some(e) = entry(entries, hdr, i) else {
            break;
        };
        if entry_used(e) && (entry_last_lba(e) > last_usable || entry_first_lba(e) < first_usable) {
            return Err(Error::TooSmall);
        }
    }

    if let Some(i) = last_used(entries, hdr)
        && let Some(e) = entry_mut(entries, hdr, i)
        && entry_last_lba(e) < last_usable
    {
        wr64(e, 40, last_usable);
    }

    hdr.my_lba = 1;
    hdr.alternate_lba = backup_header_lba;
    hdr.entries_lba = 2;
    hdr.first_usable = first_usable;
    hdr.last_usable = last_usable;

    Ok(Plan {
        primary_header_lba: 1,
        primary_entries_lba: 2,
        backup_entries_lba,
        backup_header_lba,
        entries_sectors: esec,
    })
}

/// Bytes del array de entradas de una tabla nueva: 128 entradas de 128 bytes.
pub const NEW_ENTRIES_BYTES: usize = 128 * 128;

/// Una partición de una tabla nueva.
pub struct NewPart<'a> {
    pub kind: Guid,
    pub unique: Guid,
    pub first: u64,
    pub last: u64,
    pub name: &'a str,
}

/// GPT desde cero para un disco de `disk_sectors`. `entries` se vacía antes de
/// rellenarlo; una partición `None` deja su índice libre.
pub fn new_table(
    disk_sectors: u64,
    disk_guid: Guid,
    parts: &[Option<NewPart>],
    entries: &mut [u8],
) -> Result<(Header, Plan), Error> {
    if entries.len() < NEW_ENTRIES_BYTES || parts.len() > 128 {
        return Err(Error::ShortEntries);
    }
    let mut hdr = Header {
        revision: 0x0001_0000,
        header_size: MIN_HEADER_SIZE,
        my_lba: 1,
        alternate_lba: 0,
        first_usable: 0,
        last_usable: 0,
        disk_guid,
        entries_lba: 2,
        num_entries: 128,
        entry_size: 128,
    };
    entries.fill(0);
    for (e, part) in entries.chunks_exact_mut(128).zip(parts) {
        let Some(p) = part else { continue };
        e[..16].copy_from_slice(&p.kind.0);
        e[16..32].copy_from_slice(&p.unique.0);
        wr64(e, 32, p.first);
        wr64(e, 40, p.last);
        for (i, c) in p.name.encode_utf16().take(36).enumerate() {
            e[56 + i * 2..58 + i * 2].copy_from_slice(&c.to_le_bytes());
        }
    }
    // `relayout` coloca las tablas, pero estira la última partición: aquí cada
    // una mide lo que se ha pedido.
    let last = last_used(entries, &hdr).and_then(|i| entry(entries, &hdr, i).map(|e| (i, entry_last_lba(e))));
    let plan = relayout(&mut hdr, entries, disk_sectors)?;
    if let Some((i, lba)) = last
        && let Some(e) = entry_mut(entries, &hdr, i)
    {
        set_entry_last_lba(e, lba);
    }
    Ok((hdr, plan))
}

/// Sector de la cabecera primaria.
pub fn render_primary(hdr: &Header, entries: &[u8], plan: &Plan) -> [u8; SECTOR] {
    let mut h = *hdr;
    h.my_lba = plan.primary_header_lba;
    h.alternate_lba = plan.backup_header_lba;
    h.entries_lba = plan.primary_entries_lba;
    h.render(entries)
}

/// Sector de la cabecera de respaldo (la del final del disco).
pub fn render_backup(hdr: &Header, entries: &[u8], plan: &Plan) -> [u8; SECTOR] {
    let mut h = *hdr;
    h.my_lba = plan.backup_header_lba;
    h.alternate_lba = plan.primary_header_lba;
    h.entries_lba = plan.backup_entries_lba;
    h.render(entries)
}

/// GUID nuevo para el disco y para cada partición usada. Sin esto el destino
/// sería indistinguible del USB del que se clonó y el device path UEFI podría
/// resolver al pendrive.
pub fn reseed_guids(hdr: &mut Header, entries: &mut [u8], rng: &mut Rng) {
    hdr.disk_guid = rng.guid();
    for i in 0..hdr.num_entries as usize {
        let Some(e) = entry_mut(entries, hdr, i) else {
            break;
        };
        if entry_used(e) {
            let g = rng.guid();
            e[16..32].copy_from_slice(&g.0);
        }
    }
}

/// Ajusta el MBR protector al tamaño del disco (campo de 32 bits, saturado a
/// 0xFFFFFFFF en discos de más de 2 TiB, como hace sgdisk).
pub fn protective_mbr_fix(mbr: &mut [u8; SECTOR], disk_sectors: u64) {
    let size = (disk_sectors - 1).min(0xFFFF_FFFF) as u32;
    mbr[446] = 0x00; // no arrancable
    mbr[446 + 4] = 0xEE; // tipo: GPT protective
    wr32(mbr, 446 + 8, 1); // primer LBA
    wr32(mbr, 446 + 12, size);
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
}

// ---------------------------------------------------------------- Tipos

pub const T_ESP: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const T_LINUX: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
const T_SWAP: &str = "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F";
const T_LVM: &str = "E6D6D379-F507-44C2-A23C-238F2A3DF928";
const T_RAID: &str = "A19D880F-05FC-4D3B-A006-743F0F84911E";
const T_MSDATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
const T_MSRESERVED: &str = "E3C9E316-0B5C-4DB8-817D-F92DF00215AE";
const T_WINRE: &str = "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC";
const T_LINUX_HOME: &str = "933AC7E1-2EB4-4F13-B844-0E14E2AEF915";
const T_LINUX_ROOT_X64: &str = "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709";
const T_BIOSBOOT: &str = "21686148-6449-6E6F-744E-656564454649";

/// Etiqueta legible del tipo de partición, para que el instalador pueda
/// enseñar qué hay en un disco antes de borrarlo.
pub fn type_label(t: &Guid) -> &'static str {
    let known = [
        (T_ESP, "ESP"),
        (T_LINUX, "linux"),
        (T_LINUX_ROOT_X64, "linux-root"),
        (T_LINUX_HOME, "linux-home"),
        (T_SWAP, "swap"),
        (T_LVM, "lvm"),
        (T_RAID, "raid"),
        (T_MSDATA, "windows"),
        (T_MSRESERVED, "ms-reserved"),
        (T_WINRE, "windows-recovery"),
        (T_BIOSBOOT, "bios-boot"),
    ];
    for (guid, label) in known {
        if Guid::parse(guid).is_some_and(|g| g == *t) {
            return label;
        }
    }
    "desconocido"
}

/// ¿Es esta partición de otro sistema operativo? El live de soso usa `linux`
/// (0x8300) para sus particiones 2 y 3, así que ese tipo por sí solo no
/// delata a nadie: quien decide es el contenido (magic sosofs) y esta función
/// solo marca lo que es inequívocamente ajeno.
pub fn is_foreign(t: &Guid) -> bool {
    matches!(
        type_label(t),
        "swap" | "lvm" | "raid" | "windows" | "ms-reserved" | "windows-recovery"
            | "linux-root" | "linux-home" | "bios-boot"
    )
}

/// Nombre de la p4 FAT que escribe el empaquetado live (tipo `0700` para que
/// Linux la monte).
pub const NAME_SOSOINSTALL: &[u8] = b"SOSOINSTALL";

/// Como [`is_foreign`], pero mirando la entrada entera: la `SOSOINSTALL` que
/// soso clona en el destino lleva tipo *Microsoft basic data* y no es Windows.
pub fn entry_is_foreign(e: &[u8]) -> bool {
    let t = entry_type(e);
    if !is_foreign(&t) {
        return false;
    }
    if type_label(&t) == "windows" {
        let mut name = [0u8; 36];
        let n = entry_name_ascii(e, &mut name);
        if &name[..n] == NAME_SOSOINSTALL {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------- RNG

/// xorshift128+ para generar GUID. No hace falta calidad criptográfica: solo
/// que el destino no repita los GUID del USB del que se clonó.
pub struct Rng {
    s0: u64,
    s1: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Rng {
        // splitmix64 para que una semilla pobre (uptime en ms) no arranque
        // con un estado casi todo ceros.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut next = || {
            z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut x = z;
            x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^ (x >> 31)
        };
        Rng {
            s0: next(),
            s1: next(),
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.s0;
        let y = self.s1;
        self.s0 = y;
        x ^= x << 23;
        self.s1 = x ^ y ^ (x >> 17) ^ (y >> 26);
        self.s1.wrapping_add(y)
    }

    /// GUID aleatorio con los bits de versión 4 y variante RFC 4122.
    pub fn guid(&mut self) -> Guid {
        let mut g = [0u8; 16];
        g[0..8].copy_from_slice(&self.next_u64().to_le_bytes());
        g[8..16].copy_from_slice(&self.next_u64().to_le_bytes());
        // time_hi_and_version va en little-endian dentro del GUID.
        g[7] = (g[7] & 0x0F) | 0x40;
        g[8] = (g[8] & 0x3F) | 0x80;
        Guid(g)
    }
}

// ---------------------------------------------------------------- Utilidades

fn rd32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn rd64(b: &[u8], off: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(v)
}

fn wr32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn wr64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

// ------------------------------------------------- Rootfs más grande al instalar

/// Tope del rootfs que el instalador reparte por sí solo: 64 GiB.
pub const MAX_ROOT_SECTORS: u64 = 64 * 1024 * 1024 * 1024 / SECTOR as u64;

/// Los huecos se mueven en múltiplos de 1 MiB.
pub const GROW_ALIGN: u64 = 2048;

/// Cómo clonar para que el rootfs salga más grande que el del live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrowRoot {
    /// Sectores desde LBA 0 que se copian donde estaban (hasta el final del rootfs).
    pub head_sectors: u64,
    /// Lo que crece el rootfs; lo que va detrás de él se copia `delta` sectores más allá.
    pub delta: u64,
}

/// Decide cuánto estirar la partición `root` al instalar en un disco de
/// `dst_sectors`. El rootfs pasa a un cuarto del disco (con tope de
/// [`MAX_ROOT_SECTORS`]) y el resto sigue yendo a modelos. `copy_sectors` es el
/// prefijo del origen que se va a copiar: detrás del rootfs tiene que seguir
/// cabiendo lo copiado más 1 MiB de margen.
///
/// Nunca encoge: sin sitio o sin necesidad devuelve `delta == 0`.
pub fn plan_grow_root(
    hdr: &Header,
    entries: &[u8],
    root: usize,
    dst_sectors: u64,
    copy_sectors: u64,
) -> GrowRoot {
    let ninguno = GrowRoot {
        head_sectors: 0,
        delta: 0,
    };
    let Some(e) = entry(entries, hdr, root) else {
        return ninguno;
    };
    if !entry_used(e) {
        return ninguno;
    }
    let head = entry_last_lba(e) + 1;
    if copy_sectors < head {
        return ninguno;
    }
    let actual = head - entry_first_lba(e);
    let deseado = (dst_sectors / 4).min(MAX_ROOT_SECTORS).max(actual);
    let cabe = dst_sectors.saturating_sub(copy_sectors + GROW_ALIGN);
    let mut delta = (deseado - actual).min(cabe);
    delta -= delta % GROW_ALIGN;
    GrowRoot {
        head_sectors: head,
        delta,
    }
}

/// Aplica `delta` a la tabla: `root` termina `delta` sectores después y todo lo
/// que iba detrás de él se desplaza igual (los modelos, que van al final, se
/// recortan al disco). Hay que llamarla antes de [`relayout`].
pub fn apply_grow_root(
    hdr: &Header,
    entries: &mut [u8],
    root: usize,
    delta: u64,
    disk_sectors: u64,
) {
    if delta == 0 {
        return;
    }
    let Some(e) = entry(entries, hdr, root) else {
        return;
    };
    let root_last = entry_last_lba(e);
    let tope = disk_sectors
        .saturating_sub(hdr.entries_sectors() + 2);
    for i in 0..hdr.num_entries as usize {
        let Some(e) = entry_mut(entries, hdr, i) else {
            break;
        };
        if !entry_used(e) {
            continue;
        }
        if i == root {
            set_entry_last_lba(e, root_last + delta);
        } else if entry_first_lba(e) > root_last {
            let first = entry_first_lba(e) + delta;
            let last = (entry_last_lba(e) + delta).min(tope).max(first);
            set_entry_first_lba(e, first);
            set_entry_last_lba(e, last);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NUM: u32 = 128;
    const ESZ: u32 = 128;
    /// USB de 64 MiB: lo que el clon hereda.
    const USB_SECTORS: u64 = 64 * 1024 * 1024 / 512;

    fn base_header() -> Header {
        Header {
            revision: 0x0001_0000,
            header_size: 92,
            my_lba: 1,
            alternate_lba: USB_SECTORS - 1,
            first_usable: 34,
            last_usable: USB_SECTORS - 34,
            disk_guid: Guid::parse("12345678-1234-5678-1234-567812345678").unwrap(),
            entries_lba: 2,
            num_entries: NUM,
            entry_size: ESZ,
        }
    }

    /// Tabla del live: p1 ESP, p2 sosofs, p3 modelos hasta el final del USB.
    fn base_entries() -> Vec<u8> {
        let mut v = vec![0u8; (NUM * ESZ) as usize];
        let parts = [
            (T_ESP, 2048u64, 2048 + 45055, "EFI system partition"),
            (T_LINUX, 47104, 47104 + 65535, "sosofs"),
            (T_LINUX, 112640, USB_SECTORS - 34, "modelos"),
        ];
        for (i, (ty, first, last, name)) in parts.iter().enumerate() {
            let off = i * ESZ as usize;
            let e = &mut v[off..off + ESZ as usize];
            e[0..16].copy_from_slice(&Guid::parse(ty).unwrap().0);
            let uniq = Guid::parse("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeee0").unwrap();
            e[16..32].copy_from_slice(&uniq.0);
            wr64(e, 32, *first);
            wr64(e, 40, *last);
            for (j, c) in name.encode_utf16().enumerate() {
                e[56 + j * 2..56 + j * 2 + 2].copy_from_slice(&c.to_le_bytes());
            }
        }
        v
    }

    #[test]
    fn strict_gpt_admission_checks_crc_geometry_all_entries_and_mirror() {
        let hdr = base_header();
        let mut entries = base_entries();
        for i in 0..3 {
            entry_mut(&mut entries, &hdr, i).unwrap()[16] = (i + 1) as u8;
        }
        let backup_hdr = Header { my_lba: USB_SECTORS - 1, alternate_lba: 1,
            entries_lba: USB_SECTORS - 1 - hdr.entries_sectors(), ..hdr };
        let sec = hdr.render(&entries);
        let back = backup_hdr.render(&entries);
        assert_eq!(validate_header(&sec, USB_SECTORS, 1), Ok(hdr));
        assert_eq!(validate_header(&back, USB_SECTORS, USB_SECTORS - 1), Ok(backup_hdr));
        assert_eq!(validate_entries(&sec, &hdr, &entries), Ok(()));
        assert_eq!(validate_entries(&back, &backup_hdr, &entries), Ok(()));
        assert_eq!(validate_mirror(&hdr, &entries, &backup_hdr, &entries), Ok(()));
        // A larger physical disk is not a certified mirrored image until
        // its backup GPT has been relocated and validated.
        assert_eq!(validate_header(&sec, USB_SECTORS + 1, 1), Err(ValidationError::Geometry));
        let mut bad = sec;
        bad[16] ^= 1;
        assert_eq!(validate_header(&bad, USB_SECTORS, 1), Err(ValidationError::HeaderCrc));
        let bad_hdr = Header { entries_lba: 3, ..hdr };
        assert_eq!(validate_header(&bad_hdr.render(&entries), USB_SECTORS, 1), Err(ValidationError::Geometry));
        let bad_hdr = Header { entries_lba: u64::MAX, ..hdr };
        assert_eq!(validate_header(&bad_hdr.render(&entries), USB_SECTORS, 1), Err(ValidationError::Geometry));
        assert_eq!(validate_entries(&sec, &hdr, &entries[..2048]),
            Err(ValidationError::Header(Error::ShortEntries)));
        let mut bad_entries = entries.clone();
        bad_entries[40 * 128 + 56] ^= 1;
        assert_eq!(validate_entries(&sec, &hdr, &bad_entries), Err(ValidationError::EntriesCrc));

        // A valid CRC does not authorize an overlapping late entry.
        let source = entry(&entries, &hdr, 1).unwrap().to_vec();
        entry_mut(&mut bad_entries, &hdr, 40).unwrap().copy_from_slice(&source);
        entry_mut(&mut bad_entries, &hdr, 40).unwrap()[16] = 99;
        assert_eq!(validate_entries(&hdr.render(&bad_entries), &hdr, &bad_entries), Err(ValidationError::Partition));
        // Nor a duplicate partition GUID with a disjoint valid range.
        let mut duplicate = entries.clone();
        let id = entry_unique(entry(&entries, &hdr, 0).unwrap());
        entry_mut(&mut duplicate, &hdr, 1).unwrap()[16..32].copy_from_slice(&id.0);
        assert_eq!(validate_entries(&hdr.render(&duplicate), &hdr, &duplicate), Err(ValidationError::Partition));
        let mut divergent = entries.clone();
        entry_mut(&mut divergent, &hdr, 1).unwrap()[56] ^= 1;
        assert_eq!(validate_entries(&backup_hdr.render(&divergent), &backup_hdr, &divergent), Ok(()));
        assert_eq!(validate_mirror(&hdr, &entries, &backup_hdr, &divergent), Err(ValidationError::Disagreement));
    }

    #[test]
    fn crc32_vector_conocido() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0);
    }

    #[test]
    fn guid_ida_y_vuelta() {
        let s = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
        let g = Guid::parse(s).unwrap();
        // Mixed endian: el primer byte en disco es el último del primer campo.
        assert_eq!(g.0[0], 0x28);
        assert_eq!(g.0[3], 0xC1);
        assert_eq!(g.0[15], 0x3B);
        assert_eq!(format!("{g}"), s);
        assert!(Guid::parse("no-es-un-guid").is_none());
    }

    #[test]
    fn cabecera_ida_y_vuelta() {
        let hdr = base_header();
        let entries = base_entries();
        let sec = hdr.render(&entries);
        let back = Header::parse(&sec).unwrap();
        assert_eq!(hdr, back);
        // El CRC de la cabecera cuadra con lo que hay escrito.
        let mut check = sec;
        let stored = rd32(&check, 16);
        wr32(&mut check, 16, 0);
        assert_eq!(crc32_ieee(&check[..92]), stored);
        assert_eq!(rd32(&sec, 88), crc32_ieee(&entries[..(NUM * ESZ) as usize]));
    }

    #[test]
    fn cabecera_rechaza_basura() {
        let mut sec = [0u8; SECTOR];
        assert_eq!(Header::parse(&sec), Err(Error::BadSignature));
        sec[0..8].copy_from_slice(SIGNATURE);
        assert_eq!(Header::parse(&sec), Err(Error::BadHeader));
    }

    #[test]
    fn relayout_estira_la_ultima_particion() {
        let mut hdr = base_header();
        let mut entries = base_entries();
        let disco = 40u64 * 1024 * 1024 * 1024 / 512; // 40 GiB

        let plan = relayout(&mut hdr, &mut entries, disco).unwrap();

        assert_eq!(plan.backup_header_lba, disco - 1);
        assert_eq!(plan.entries_sectors, 32);
        assert_eq!(plan.backup_entries_lba, disco - 33);
        assert_eq!(hdr.last_usable, disco - 34);
        assert_eq!(hdr.alternate_lba, disco - 1);
        assert_eq!(hdr.first_usable, 34);

        let p3 = entry(&entries, &hdr, 2).unwrap();
        assert_eq!(entry_last_lba(p3), disco - 34);
        // Las otras dos no se mueven.
        let p1 = entry(&entries, &hdr, 0).unwrap();
        assert_eq!(entry_first_lba(p1), 2048);
        assert_eq!(entry_last_lba(p1), 2048 + 45055);
    }

    #[test]
    fn primaria_y_respaldo_son_coherentes() {
        let mut hdr = base_header();
        let mut entries = base_entries();
        let disco = 40u64 * 1024 * 1024 * 1024 / 512;
        let plan = relayout(&mut hdr, &mut entries, disco).unwrap();

        let prim = Header::parse(&render_primary(&hdr, &entries, &plan)).unwrap();
        let back = Header::parse(&render_backup(&hdr, &entries, &plan)).unwrap();

        assert_eq!(prim.my_lba, 1);
        assert_eq!(prim.alternate_lba, back.my_lba);
        assert_eq!(back.alternate_lba, prim.my_lba);
        assert_eq!(back.my_lba, disco - 1);
        assert_eq!(prim.entries_lba, 2);
        assert_eq!(back.entries_lba, disco - 33);
        // Mismo contenido lógico salvo la ubicación.
        assert_eq!(prim.last_usable, back.last_usable);
        assert_eq!(prim.disk_guid, back.disk_guid);
    }

    #[test]
    fn relayout_rechaza_disco_pequeno() {
        let mut hdr = base_header();
        let mut entries = base_entries();
        // Justo un sector menos de lo que ocupa la última partición.
        let disco = USB_SECTORS - 1;
        assert_eq!(
            relayout(&mut hdr, &mut entries, disco),
            Err(Error::TooSmall)
        );
        // Y no ha tocado la tabla.
        let p3 = entry(&entries, &hdr, 2).unwrap();
        assert_eq!(entry_last_lba(p3), USB_SECTORS - 34);
    }

    #[test]
    fn reseed_cambia_todos_los_guid() {
        let mut hdr = base_header();
        let mut entries = base_entries();
        let antes_disco = hdr.disk_guid;
        let antes: Vec<Guid> = (0..3)
            .map(|i| entry_unique(entry(&entries, &hdr, i).unwrap()))
            .collect();

        let mut rng = Rng::new(0xDEAD_BEEF);
        reseed_guids(&mut hdr, &mut entries, &mut rng);

        assert_ne!(hdr.disk_guid, antes_disco);
        let despues: Vec<Guid> = (0..3)
            .map(|i| entry_unique(entry(&entries, &hdr, i).unwrap()))
            .collect();
        for (a, d) in antes.iter().zip(&despues) {
            assert_ne!(a, d);
        }
        // Y son distintos entre sí (antes los tres compartían GUID).
        assert_ne!(despues[0], despues[1]);
        assert_ne!(despues[1], despues[2]);
        // Versión 4, variante RFC 4122.
        for g in &despues {
            assert_eq!(g.0[7] & 0xF0, 0x40);
            assert_eq!(g.0[8] & 0xC0, 0x80);
        }
        // Las entradas vacías siguen vacías.
        assert!(!entry_used(entry(&entries, &hdr, 3).unwrap()));
    }

    #[test]
    fn mbr_protector_al_tamano_del_disco() {
        let mut mbr = [0u8; SECTOR];
        protective_mbr_fix(&mut mbr, 1000);
        assert_eq!(mbr[450], 0xEE);
        assert_eq!(rd32(&mbr, 454), 1);
        assert_eq!(rd32(&mbr, 458), 999);
        assert_eq!(&mbr[510..512], &[0x55, 0xAA]);

        // Disco de 4 TiB: el campo satura.
        protective_mbr_fix(&mut mbr, 8 * 1024 * 1024 * 1024);
        assert_eq!(rd32(&mbr, 458), 0xFFFF_FFFF);
    }

    #[test]
    fn etiquetas_y_ajenos() {
        let esp = Guid::parse(T_ESP).unwrap();
        let swap = Guid::parse(T_SWAP).unwrap();
        let linux = Guid::parse(T_LINUX).unwrap();
        assert_eq!(type_label(&esp), "ESP");
        assert_eq!(type_label(&swap), "swap");
        assert_eq!(type_label(&Guid::ZERO), "desconocido");
        assert!(is_foreign(&swap));
        // Las particiones del propio live son 0x8300: no cuentan como ajenas.
        assert!(!is_foreign(&linux));
        assert!(!is_foreign(&esp));
    }

    fn entrada(ty: &str, name: &str) -> [u8; 128] {
        let mut e = [0u8; 128];
        e[0..16].copy_from_slice(&Guid::parse(ty).unwrap().0);
        for (j, c) in name.encode_utf16().enumerate() {
            e[56 + j * 2..56 + j * 2 + 2].copy_from_slice(&c.to_le_bytes());
        }
        e
    }

    #[test]
    fn sosoinstall_no_es_windows() {
        assert!(!entry_is_foreign(&entrada(T_MSDATA, "SOSOINSTALL")));
        assert!(entry_is_foreign(&entrada(T_MSDATA, "Basic data partition")));
        assert!(entry_is_foreign(&entrada(T_MSDATA, "SOSOINSTALL2")));
        assert!(entry_is_foreign(&entrada(T_MSRESERVED, "SOSOINSTALL")));
        assert!(entry_is_foreign(&entrada(T_WINRE, "SOSOINSTALL")));
        assert!(!entry_is_foreign(&entrada(T_LINUX, "sosofs")));
    }

    #[test]
    fn nombres_y_recuento() {
        let hdr = base_header();
        let entries = base_entries();
        assert_eq!(used_count(&entries, &hdr), 3);
        assert_eq!(last_used(&entries, &hdr), Some(2));
        let mut buf = [0u8; 36];
        let n = entry_name_ascii(entry(&entries, &hdr, 1).unwrap(), &mut buf);
        assert_eq!(&buf[..n], b"sosofs");
    }

    #[test]
    fn relayout_estira_la_de_mayor_lba_no_el_indice() {
        // Live con SOSOINSTALL (p4) entre rootfs y modelos: hay que estirar p3.
        let mut hdr = base_header();
        let mut entries = vec![0u8; (NUM * ESZ) as usize];
        let parts = [
            (T_ESP, 2048u64, 2048 + 45055, "EFI"),
            (T_LINUX, 47104, 47104 + 20479, "sosofs"),
            (T_LINUX, 69632, USB_SECTORS - 34, "modelos"),
            (T_MSDATA, 67584, 69631, "SOSOINSTALL"),
        ];
        for (i, (ty, first, last, name)) in parts.iter().enumerate() {
            let off = i * ESZ as usize;
            let e = &mut entries[off..off + ESZ as usize];
            e[0..16].copy_from_slice(&Guid::parse(ty).unwrap().0);
            e[16..32].copy_from_slice(&Guid::parse("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeee0").unwrap().0);
            wr64(e, 32, *first);
            wr64(e, 40, *last);
            for (j, c) in name.encode_utf16().enumerate() {
                e[56 + j * 2..56 + j * 2 + 2].copy_from_slice(&c.to_le_bytes());
            }
        }
        assert_eq!(last_used(&entries, &hdr), Some(2));
        let disco = 40u64 * 1024 * 1024 * 1024 / 512;
        relayout(&mut hdr, &mut entries, disco).unwrap();
        let p3 = entry(&entries, &hdr, 2).unwrap();
        assert_eq!(entry_last_lba(p3), disco - 34);
        let p4 = entry(&entries, &hdr, 3).unwrap();
        assert_eq!(entry_first_lba(p4), 67584);
        assert_eq!(entry_last_lba(p4), 69631);
    }
    /// Live con SOSOINSTALL (p4) entre rootfs y modelos, como lo graba `package-usb-live`.
    fn live_con_p4() -> (Header, Vec<u8>) {
        let hdr = base_header();
        let mut entries = vec![0u8; (NUM * ESZ) as usize];
        let parts = [
            (T_ESP, 2048u64, 2048 + 45055, "EFI"),
            (T_LINUX, 47104, 47104 + 20479, "sosofs"),
            (T_LINUX, 69632, USB_SECTORS - 34, "modelos"),
            (T_MSDATA, 67584, 69631, "SOSOINSTALL"),
        ];
        for (i, (ty, first, last, name)) in parts.iter().enumerate() {
            let off = i * ESZ as usize;
            let e = &mut entries[off..off + ESZ as usize];
            e[0..16].copy_from_slice(&Guid::parse(ty).unwrap().0);
            e[16..32].copy_from_slice(&Guid::parse("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeee0").unwrap().0);
            wr64(e, 32, *first);
            wr64(e, 40, *last);
            for (j, c) in name.encode_utf16().enumerate() {
                e[56 + j * 2..56 + j * 2 + 2].copy_from_slice(&c.to_le_bytes());
            }
        }
        (hdr, entries)
    }

    #[test]
    fn el_rootfs_crece_a_un_cuarto_del_disco() {
        let (mut hdr, mut entries) = live_con_p4();
        let disco = 256u64 * 1024 * 1024 * 1024 / 512;
        let copiar = USB_SECTORS - 100;
        let g = plan_grow_root(&hdr, &entries, 1, disco, copiar);
        assert_eq!(g.head_sectors, 67584);
        // 256 GiB / 4 = 64 GiB = el tope.
        assert_eq!(g.delta % GROW_ALIGN, 0);
        assert_eq!(67584 - 47104 + g.delta, MAX_ROOT_SECTORS);
        apply_grow_root(&hdr, &mut entries, 1, g.delta, disco);
        relayout(&mut hdr, &mut entries, disco).unwrap();
        let p2 = entry(&entries, &hdr, 1).unwrap();
        let p4 = entry(&entries, &hdr, 3).unwrap();
        let p3 = entry(&entries, &hdr, 2).unwrap();
        assert_eq!(entry_first_lba(p2), 47104);
        assert_eq!(entry_last_lba(p2), 67583 + g.delta);
        // Contiguas y en el mismo orden: rootfs, SOSOINSTALL, modelos.
        assert_eq!(entry_first_lba(p4), entry_last_lba(p2) + 1);
        assert_eq!(entry_first_lba(p3), entry_last_lba(p4) + 1);
        assert_eq!(entry_last_lba(p3), disco - 34);
    }

    #[test]
    fn en_un_disco_pequeno_el_rootfs_no_crece_de_mas() {
        let (hdr, _) = live_con_p4();
        let (_, entries) = live_con_p4();
        // 8 GiB: un cuarto son 2 GiB.
        let disco = 8u64 * 1024 * 1024 * 1024 / 512;
        let g = plan_grow_root(&hdr, &entries, 1, disco, USB_SECTORS - 100);
        assert_eq!(67584 - 47104 + g.delta, disco / 4);
    }

    #[test]
    fn el_rootfs_no_roba_el_sitio_de_lo_copiado() {
        let (hdr, entries) = live_con_p4();
        // Disco justo para lo que se copia: no hay nada que repartir.
        let copiar = USB_SECTORS - 100;
        let g = plan_grow_root(&hdr, &entries, 1, copiar + GROW_ALIGN + 100, copiar);
        assert_eq!(g.delta, 0);
        // Y con el rootfs ya mayor que un cuarto no se encoge.
        let g = plan_grow_root(&hdr, &entries, 1, 4 * 20480, copiar);
        assert_eq!(g.delta, 0);
    }

    #[test]
    fn sin_particion_de_rootfs_no_hay_plan() {
        let (hdr, entries) = live_con_p4();
        let g = plan_grow_root(&hdr, &entries, 50, 1 << 30, USB_SECTORS);
        assert_eq!(g.delta, 0);
        assert_eq!(g.head_sectors, 0);
    }

}
