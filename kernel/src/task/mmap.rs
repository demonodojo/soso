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
    if len == 0 { return None; }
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
