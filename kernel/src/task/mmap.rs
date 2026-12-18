//! Regiones mmap por proceso y resolución de fallos de página.

use alloc::vec::Vec;
use soso_abi::{MMAP_BASE, MMAP_LIMIT};

use super::addrspace::UserProt;

/// Región de fichero mapeada con paginación bajo demanda.
#[derive(Clone)]
pub struct MmapRegion {
    pub virt_start: u64,
    pub len: u64,
    pub inode: u64,
    pub file_offset: u64,
    /// Tamaño del fichero respaldo (0 en regiones anónimas): delimita hasta
    /// dónde puede servirse un fault con página de 2 MiB completa.
    pub file_len: u64,
    pub writable: bool,
    pub exec: bool,
    /// Región **sin acceso** (`PROT_NONE`, N-002).
    ///
    /// No es «no escribible»: es que tocarla —leer o escribir— tiene que matar
    /// al proceso. Es lo que hace útil una guarda de pila, y hasta N-002 no se
    /// podía expresar: `mprotect` exigía `PROT_READ`.
    ///
    /// Se apoya en que el mmap es **perezoso**: la página no está mapeada, y el
    /// manejador de faltas se niega a mapearla. Por eso una guarda no cuesta ni
    /// un marco de memoria.
    pub sin_acceso: bool,
    /// Segmento compartido (`SYS_SHM_*`); 0 si no aplica.
    pub shm_id: u64,
    /// Protected private v12 mapping: inode 0 is an eager resident snapshot;
    /// a synthetic model inode selects the dedicated lazy RO fault path.
    /// Neither may use legacy file faults, change protection or grow.
    pub v12_snapshot: bool,
}

/// Compute the exact file interval for a lazy protected page, including
/// the last partial page. Reject malformed or out-of-region requests
/// before allocating a frame or issuing I/O.
#[cfg(any(feature = "v12-installed-root", test))]
pub(super) fn model_page_range(r: &MmapRegion, va: u64) -> Option<(usize, usize)> {
    if !r.v12_snapshot || r.inode == 0 || r.writable || r.exec
        || r.sin_acceso || r.shm_id != 0 || va % 4096 != 0 {
        return None;
    }
    let delta = va.checked_sub(r.virt_start)?;
    if delta >= r.len || r.len - delta < 4096 {
        return None;
    }
    let off = r.file_offset.checked_add(delta)?;
    let n = r.file_len.checked_sub(off)?.min(4096);
    if n == 0 || off % 4096 != 0 {
        return None;
    }
    Some((usize::try_from(off).ok()?, usize::try_from(n).ok()?))
}

/// Linux private model mapping may include the zero-filled tail of the
/// final file page, but not a whole page beyond EOF (SIGBUS is not
/// implemented for these protected mappings). Return the real byte count
/// and virtual page-aligned length separately.
pub(super) fn linux_model_extent(offset: u64, len: u64, size: u64) -> Option<(u64, u64)> {
    if len == 0 || offset % 4096 != 0 || offset >= size {
        return None;
    }
    let aligned = len.checked_next_multiple_of(4096)?;
    let remaining = size.checked_sub(offset)?;
    if aligned > remaining.checked_next_multiple_of(4096)? {
        return None;
    }
    Some((aligned.min(remaining), aligned))
}

pub fn region_prot(r: &MmapRegion) -> UserProt {
    if r.exec {
        if r.writable {
            UserProt::Rwx
        } else {
            UserProt::Rx
        }
    } else if r.writable {
        UserProt::Rw
    } else {
        UserProt::R
    }
}

/// Alineación de mapeos grandes: permite servir faults con páginas de 2 MiB
/// (el offset de fichero 0 queda 2 MiB-alineado en VA).
const HUGE_ALIGN: u64 = 2 * 1024 * 1024;

/// Siguiente dirección libre para mmap en este proceso. First-fit saltando
/// al final de la región que colisiona (no de 4 KiB en 4 KiB: la ventana es
/// de cientos de GiB).
pub fn next_addr(regions: &[MmapRegion], hint: u64, len: u64) -> Option<u64> {
    if len == 0 {
        return None;
    }
    let len = len.checked_add(4095)? & !4095;
    let align = if len >= HUGE_ALIGN { HUGE_ALIGN } else { 4096 };
    let start = hint.max(MMAP_BASE);
    let mut addr = start.checked_add(align - 1)? & !(align - 1);
    loop {
        if addr.checked_add(len).is_none_or(|end| end > MMAP_LIMIT) {
            return None;
        }
        match first_overlap(regions, addr, len) {
            None => return Some(addr),
            Some(region_end) => {
                addr = region_end.checked_add(align - 1)? & !(align - 1);
            }
        }
    }
}

/// Devuelve el final de alguna región que se solape con [start, start+len).
fn first_overlap(regions: &[MmapRegion], start: u64, len: u64) -> Option<u64> {
    let end = start.checked_add(len)?;
    regions
        .iter()
        .filter(|r| {
            let rend = r.virt_start.saturating_add(r.len);
            start < rend && r.virt_start < end
        })
        .map(|r| r.virt_start.saturating_add(r.len))
        .max()
}

pub fn find_region(regions: &[MmapRegion], addr: u64) -> Option<&MmapRegion> {
    // El último mapeo gana: en un ELF la última página de texto y la primera
    // de datos se solapan; si gana el RX, el primer write a .data mata init.
    regions.iter().rev().find(|r| {
        addr >= r.virt_start && addr < r.virt_start.saturating_add(r.len)
    })
}

/// Parte regiones que solapan `[addr, addr+len)` y aplica `writable` solo al
/// subrango. Así un mprotect interior no deja el fault-in con el permiso viejo.
pub fn split_prot(
    regions: &mut Vec<MmapRegion>,
    addr: u64,
    len: u64,
    writable: bool,
    exec: bool,
    sin_acceso: bool,
) -> bool {
    if len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut out = Vec::with_capacity(regions.len() + 2);
    let mut hit = false;
    for r in regions.drain(..) {
        let rend = r.virt_start.saturating_add(r.len);
        if rend <= addr || r.virt_start >= end {
            out.push(r);
            continue;
        }
        hit = true;
        if r.virt_start < addr {
            out.push(MmapRegion {
                virt_start: r.virt_start,
                len: addr - r.virt_start,
                inode: r.inode,
                file_offset: r.file_offset,
                file_len: r.file_len,
                writable: r.writable,
                exec: r.exec,
                sin_acceso: r.sin_acceso,
                shm_id: r.shm_id,
                v12_snapshot: r.v12_snapshot,
            });
        }
        let mid_start = r.virt_start.max(addr);
        let mid_end = rend.min(end);
        if mid_end > mid_start {
            out.push(MmapRegion {
                virt_start: mid_start,
                len: mid_end - mid_start,
                inode: r.inode,
                file_offset: r.file_offset.saturating_add(mid_start - r.virt_start),
                file_len: r.file_len,
                writable,
                exec,
                sin_acceso,
                shm_id: r.shm_id,
                v12_snapshot: r.v12_snapshot,
            });
        }
        if rend > end {
            out.push(MmapRegion {
                virt_start: end,
                len: rend - end,
                inode: r.inode,
                file_offset: r.file_offset.saturating_add(end - r.virt_start),
                file_len: r.file_len,
                writable: r.writable,
                exec: r.exec,
                sin_acceso: r.sin_acceso,
                shm_id: r.shm_id,
                v12_snapshot: r.v12_snapshot,
            });
        }
    }
    *regions = out;
    hit
}

/// Quita `[addr, addr+len)` del libro. Una región que lo solapa **a medias** se
/// parte y conserva lo que queda fuera: la glibc de LLVM reserva 128 MiB, alinea
/// desmapeando los extremos y se queda con el medio, y borrar la región entera
/// dejaba ese medio sin registro («sin región mmap» en la primera escritura).
pub fn remove_region(regions: &mut Vec<MmapRegion>, addr: u64, len: u64) -> bool {
    if len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut out = Vec::with_capacity(regions.len() + 1);
    let mut hit = false;
    for r in regions.drain(..) {
        let rend = r.virt_start.saturating_add(r.len);
        if rend <= addr || r.virt_start >= end {
            out.push(r);
            continue;
        }
        hit = true;
        if r.virt_start < addr {
            out.push(MmapRegion { len: addr - r.virt_start, ..r.clone() });
        }
        if rend > end {
            out.push(MmapRegion {
                virt_start: end,
                len: rend - end,
                file_offset: r.file_offset.saturating_add(end - r.virt_start),
                ..r.clone()
            });
        }
    }
    *regions = out;
    hit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_region() -> MmapRegion {
        MmapRegion {
            virt_start: MMAP_BASE,
            len: 3 * 4096,
            inode: 42,
            file_offset: 8192,
            file_len: 5 * 4096,
            writable: false,
            exec: false,
            sin_acceso: false,
            shm_id: 0,
            v12_snapshot: true,
        }
    }

    #[test]
    fn linux_model_extent_allows_only_the_partial_eof_page() {
        assert_eq!(linux_model_extent(4096, 4096, 4096 + 17), Some((17, 4096)));
        assert_eq!(linux_model_extent(4096, 12, 4096 + 17), Some((17, 4096)));
        assert_eq!(linux_model_extent(0, 12, 8192), Some((4096, 4096)));
        assert_eq!(linux_model_extent(0, 8192, 4096 + 17), Some((4113, 8192)));
        assert_eq!(linux_model_extent(4096, 4097, 4096 + 17), None);
        assert_eq!(linux_model_extent(8192, 1, 8192), None);
        assert_eq!(linux_model_extent(1, 4096, 8192), None);
        assert_eq!(linux_model_extent(0, 0, 8192), None);
        assert_eq!(linux_model_extent(0, u64::MAX, 8192), None);
    }

    #[test]
    fn address_allocation_rejects_invalid_ranges() {
        assert_eq!(next_addr(&[], 0, 0), None);
        assert_eq!(next_addr(&[], 0, u64::MAX), None);
        assert_eq!(next_addr(&[], u64::MAX, 4096), None);
        assert_eq!(next_addr(&[], MMAP_LIMIT, 4096), None);
        assert_eq!(next_addr(&[], 1, 1), next_addr(&[], 0, 1));
    }

    #[test]
    fn allocation_skips_existing_model_region() {
        let r = model_region();
        assert_eq!(next_addr(&[r], MMAP_BASE, 4096), Some(MMAP_BASE + 3 * 4096));
    }

    #[test]
    fn partial_unmap_preserves_model_identity_and_offset() {
        let mut regions = Vec::new();
        regions.push(model_region());
        assert!(remove_region(&mut regions, MMAP_BASE + 4096, 4096));
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].len, 4096);
        assert_eq!(regions[1].virt_start, MMAP_BASE + 8192);
        assert_eq!(regions[1].file_offset, 16384);
        assert!(regions.iter().all(|r| r.v12_snapshot && r.inode == 42 && !r.writable && !r.exec));
        assert!(find_region(&regions, MMAP_BASE + 4096).is_none());
    }

    #[test]
    fn model_page_ranges_respect_requested_end_and_split() {
        let mut r = model_region();
        r.file_len -= 17;
        assert_eq!(model_page_range(&r, MMAP_BASE), Some((8192, 4096)));
        assert_eq!(model_page_range(&r, MMAP_BASE + 8192), Some((16384, 4079)));
        assert_eq!(model_page_range(&r, MMAP_BASE + 12288), None);
        assert_eq!(model_page_range(&r, MMAP_BASE - 4096), None);
        assert_eq!(model_page_range(&r, MMAP_BASE + 1), None);
        let mut regions = alloc::vec![r];
        assert!(remove_region(&mut regions, MMAP_BASE + 4096, 4096));
        assert_eq!(model_page_range(&regions[1], MMAP_BASE + 8192), Some((16384, 4079)));
        assert_eq!(model_page_range(&regions[0], MMAP_BASE + 4096), None);
    }

    #[test]
    fn model_page_ranges_reject_invalid_backing() {
        let mut r = model_region();
        r.writable = true;
        assert_eq!(model_page_range(&r, MMAP_BASE), None);
        r.writable = false;
        r.file_offset = u64::MAX - 4095;
        r.file_len = u64::MAX;
        assert_eq!(model_page_range(&r, MMAP_BASE + 4096), None);
        r.file_offset = 8192;
        r.file_len = 8192;
        assert_eq!(model_page_range(&r, MMAP_BASE), None);
    }

    #[test]
    fn empty_ranges_leave_model_book_unchanged() {
        let mut regions = Vec::new();
        regions.push(model_region());
        assert!(!remove_region(&mut regions, MMAP_BASE + 4096, 0));
        assert!(!split_prot(&mut regions, MMAP_BASE + 4096, 0, true, true, false));
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].len, 3 * 4096);
        assert!(!regions[0].writable);
    }
}
