//! Carga de ELF64 nativos ET_EXEC y PIE autocontenidos ET_DYN.
//! Enlace nativo inicial de dependencias mediante DT_NEEDED; PT_INTERP queda pendiente.

use super::addrspace::{AddrSpace, UserProt, BRK_MAX, USER_BASE};
use crate::mm;
use alloc::collections::BTreeMap;
use x86_64::structures::paging::{FrameAllocator, Mapper, Page, Size4KiB};
use x86_64::VirtAddr;
use xmas_elf::ElfFile;
use xmas_elf::header;
use xmas_elf::program::Type;

/// ELF64 x86_64 con la tabla de program headers dentro de `elf.input`.
/// No exige la tabla de secciones: en un ELF típico vive al final del fichero
/// y `load_lazy` solo tiene los primeros 64 KiB.
struct LoadPh {
    vaddr: u64,
    memsz: u64,
    #[allow(dead_code)]
    write: bool,
    exec: bool,
}

/// Preflight común a `load` y `load_lazy` antes de mutar el mapa.
fn check_load_ph(
    vaddr: u64,
    memsz: u64,
    filesz: u64,
    offset: u64,
    file_limit: u64,
) -> Result<(), &'static str> {
    if memsz == 0 {
        return Ok(());
    }
    if filesz > memsz {
        return Err("filesz > memsz");
    }
    if offset.checked_add(filesz).is_none_or(|end| end > file_limit) {
        return Err("segmento truncado");
    }
    if vaddr < USER_BASE || vaddr.checked_add(memsz).is_none_or(|end| end > BRK_MAX) {
        return Err("segmento fuera del rango de usuario");
    }
    let page_delta = vaddr & 0xfff;
    if page_delta > offset {
        return Err("segmento no alineado");
    }
    if (vaddr & 0xfff) != (offset & 0xfff) {
        return Err("segmento incongruente");
    }
    Ok(())
}

fn collect_load_phs(elf: &ElfFile<'_>, file_limit: u64, bias: u64) -> Result<alloc::vec::Vec<LoadPh>, &'static str> {
    let mut out = alloc::vec::Vec::new();
    let mut spans: alloc::vec::Vec<(u64, u64)> = alloc::vec::Vec::new();
    for ph in elf.program_iter() {
        let ty = ph.get_type()?;
        if ty != Type::Load && (ty != Type::Tls || bias != 0) {
            continue;
        }
        let vaddr = ph.virtual_addr().checked_add(bias).ok_or("dirección ELF desbordada")?;
        let memsz = ph.mem_size();
        let filesz = ph.file_size();
        let offset = ph.offset();
        if memsz == 0 {
            continue;
        }
        check_load_ph(vaddr, memsz, filesz, offset, file_limit)?;
        if ty == Type::Load {
            let start = vaddr;
            let end = vaddr + memsz;
            for &(s, e) in &spans {
                if start < e && s < end && !(start == s && end == e) {
                    /* solape de página text/data es habitual; rechazar hueco no aplica aquí */
                }
            }
            spans.push((start, end));
            if ph.flags().is_write() && ph.flags().is_execute() {
                return Err("segmento W+X en el mismo PT_LOAD");
            }
            out.push(LoadPh {
                vaddr,
                memsz,
                write: ph.flags().is_write(),
                exec: ph.flags().is_execute(),
            });
        }
    }
    Ok(out)
}

fn entry_in_exec_load(entry: u64, loads: &[LoadPh]) -> bool {
    loads
        .iter()
        .any(|p| p.exec && entry >= p.vaddr && entry < p.vaddr.saturating_add(p.memsz))
}

fn check_exec(elf: &ElfFile<'_>) -> Result<u64, &'static str> {
    check_exec_mode(elf, false)
}

fn check_exec_mode(elf: &ElfFile<'_>, interpreted: bool) -> Result<u64, &'static str> {
    if elf.header.pt1.magic != header::MAGIC {
        return Err("bad magic number");
    }
    let bias = match elf.header.pt2.type_().as_type() {
        header::Type::Executable => 0,
        header::Type::SharedObject => USER_BASE,
        _ => return Err("tipo ELF no ejecutable"),
    };
    if elf.header.pt2.machine().as_machine() != header::Machine::X86_64 {
        return Err("no es x86_64");
    }
    if !elf.input.starts_with(b"\x7fELF\x02\x01") {
        return Err("ELF no es ELF64 little-endian");
    }
    let pt2 = &elf.header.pt2;
    if pt2.ph_entry_size() != 56 || pt2.ph_count() > 1024 {
        return Err("program headers inválidos");
    }
    let ph_end = pt2
        .ph_offset()
        .saturating_add((pt2.ph_entry_size() as u64).saturating_mul(pt2.ph_count() as u64));
    if ph_end > elf.input.len() as u64 {
        return Err("program header table out of range");
    }
    for ph in elf.program_iter() {
        if ph.get_type()? == Type::Interp && !interpreted {
            return Err("PT_INTERP aún no soportado");
        }
        // El PIE inicial es autocontenido: sólo admite R_X86_64_RELATIVE.

        if bias != 0 && ph.get_type()? == Type::Load {
            let align = ph.align();
            if align > 1 && (!align.is_power_of_two() || bias % align != 0) {
                return Err("alineación PIE no soportada");
            }
        }
        if bias == 0 && ph.get_type()? == Type::Dynamic && !interpreted {
            return Err("PT_DYNAMIC en ET_EXEC aún no soportado");
        }
    }
    Ok(bias)
}

/// ELF64 LE ET_DYN: el camino eager valida y aplica las relocaciones.
pub fn is_pie(head: &[u8]) -> bool {
    head.starts_with(b"\x7fELF\x02\x01") && head.get(16..18) == Some(&[3, 0][..])
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64, &'static str> {
    let end = offset.checked_add(8).ok_or("offset ELF desbordado")?;
    let bytes = data.get(offset..end).ok_or("tabla dinámica truncada")?;
    Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| "u64 ELF inválido")?))
}

fn file_slice(data: &[u8], offset: u64, len: u64) -> Result<&[u8], &'static str> {
    let end = offset.checked_add(len).ok_or("offset ELF desbordado")?;
    data.get(usize::try_from(offset).map_err(|_| "offset ELF inválido")?..
        usize::try_from(end).map_err(|_| "offset ELF inválido")?)
        .ok_or("tabla dinámica truncada")
}

/// Valida antes de mapear; no admite símbolos externos, REL, RELR ni PLT.
fn relative_relocations(
    elf: &ElfFile<'_>, data: &[u8], bias: u64, loads: &[LoadPh],
) -> Result<alloc::vec::Vec<(u64, u64)>, &'static str> {
    let mut result = alloc::vec::Vec::new();
    if bias == 0 {
        return Ok(result);
    }
    let mut seen = false;
    for ph in elf.program_iter() {
        if ph.get_type()? != Type::Dynamic {
            continue;
        }
        if seen {
            return Err("PT_DYNAMIC duplicado");
        }
        seen = true;
        let table = file_slice(data, ph.offset(), ph.file_size())?;
        if table.len() % 16 != 0 {
            return Err("PT_DYNAMIC inválido");
        }
        let (mut rela, mut size, mut ent) = (None, None, None);
        let mut terminated = false;
        for offset in (0..table.len()).step_by(16) {
            let tag = read_u64(table, offset)?;
            let val = read_u64(table, offset + 8)?;
            match tag {
                0 => { terminated = true; break; }
                7 if rela.is_none() => rela = Some(val),
                8 if size.is_none() => size = Some(val),
                9 if ent.is_none() => ent = Some(val),
                // Metadatos de símbolos/hash y flags de PIE, sin uso en esta fase.
                4 | 5 | 6 | 10 | 11 | 21 | 0x6ffffef5 | 0x6ffffff9 => {},
                30 if val & !8 == 0 => {},
                0x6ffffffb if val & !(0x08000000 | 1) == 0 => {},
                _ => return Err("tag dinámico no soportado"),
            }
        }
        if !terminated {
            return Err("PT_DYNAMIC sin DT_NULL");
        }
        let (addr, len) = match (rela, size, ent) {
            (None, None, None) => continue,
            (Some(addr), Some(len), Some(24)) if len % 24 == 0 => (addr, len),
            _ => return Err("DT_RELA inválido"),
        };
        let end = addr.checked_add(len).ok_or("DT_RELA desbordado")?;
        let mut bytes = None;
        for p in elf.program_iter() {
            if p.get_type()? != Type::Load { continue; }
            let start = p.virtual_addr();
            let limit = start.checked_add(p.file_size()).ok_or("PT_LOAD desbordado")?;
            if addr >= start && end <= limit {
                let off = p.offset().checked_add(addr - start).ok_or("offset DT_RELA desbordado")?;
                bytes = Some(file_slice(data, off, len)?);
                break;
            }
        }
        let bytes = bytes.ok_or("DT_RELA fuera de PT_LOAD")?;
        if bytes.len() / 24 > 65536 { return Err("demasiadas relocaciones"); }
        for off in (0..bytes.len()).step_by(24) {
            let target = read_u64(bytes, off)?.checked_add(bias).ok_or("relocación desbordada")?;
            let info = read_u64(bytes, off + 8)?;
            let addend = read_u64(bytes, off + 16)? as i64;
            if info != 8 { return Err("relocación distinta de R_X86_64_RELATIVE"); }
            let target_end = target.checked_add(8).ok_or("relocación desbordada")?;
            if !loads.iter().any(|p| p.write && !p.exec && target >= p.vaddr
                && target_end <= p.vaddr + p.memsz) {
                return Err("relocación fuera de PT_LOAD escribible");
            }
            let value = bias.checked_add_signed(addend).ok_or("addend desbordado")?;
            result.push((target, value));
        }
    }
    Ok(result)
}

fn ph_user_prot(write: bool, exec: bool) -> UserProt {
    match (write, exec) {
        (false, false) => UserProt::R,
        (true, false) => UserProt::Rw,
        (false, true) => UserProt::Rx,
        (true, true) => UserProt::Rwx,
    }
}

fn merge_page_prot(map: &mut BTreeMap<u64, UserProt>, page: u64, want: UserProt) {
    map.entry(page)
        .and_modify(|cur| *cur = cur.merge(want))
        .or_insert(want);
}

/// Carga los segmentos PT_LOAD y PT_TLS. Devuelve (entry, brk, tls_base).
pub fn load(space: &AddrSpace, data: &[u8]) -> Result<(u64, u64, u64), &'static str> {
    let elf = ElfFile::new(data)?;
    let bias = check_exec(&elf)?;
    if bias != 0 && elf.program_iter().any(|p| p.get_type() == Ok(Type::Tls)) { return Err("PIE TLS requires linked loader"); }
    let loads = collect_load_phs(&elf, data.len() as u64, bias)?;
    let entry = elf.header.pt2.entry_point().checked_add(bias).ok_or("entry ELF desbordada")?;
    if !entry_in_exec_load(entry, &loads) {
        return Err("entry fuera de segmentos cargados");
    }

    let relocations = relative_relocations(&elf, data, bias, &loads)?;
    map_image(space, data, &elf, bias, entry, relocations)
}

fn map_image(space: &AddrSpace, data: &[u8], elf: &ElfFile<'_>, bias: u64,
    entry: u64, relocations: alloc::vec::Vec<(u64,u64)>) -> Result<(u64,u64,u64), &'static str> {
    let mut page_prot = BTreeMap::new();
    for ph in elf.program_iter() {
        let ty = ph.get_type()?;
        if ty != Type::Load && (ty != Type::Tls || bias != 0) {
            continue;
        }
        let vaddr = ph.virtual_addr().checked_add(bias).ok_or("dirección ELF desbordada")?;
        let memsz = ph.mem_size();
        if memsz == 0 {
            continue;
        }
        let want = ph_user_prot(ph.flags().is_write(), ph.flags().is_execute());
        let first_page = vaddr & !0xfff;
        let mut page = first_page;
        while page < vaddr + memsz {
            merge_page_prot(&mut page_prot, page, want);
            page += 4096;
        }
    }
    for prot in page_prot.values() {
        if *prot == UserProt::Rwx {
            if bias != 0 { return Err("PIE/DSO W+X"); }
            crate::klogln!("elf: página W+X compartida entre segmentos PT_LOAD (transición W^X)");
            break;
        }
    }

    let mut brk = USER_BASE;
    let mut tls_base = 0u64;
    for ph in elf.program_iter() {
        let ty = ph.get_type()?;
        if ty != Type::Load && (ty != Type::Tls || bias != 0) {
            continue;
        }
        let vaddr = ph.virtual_addr().checked_add(bias).ok_or("dirección ELF desbordada")?;
        let memsz = ph.mem_size();
        let filesz = ph.file_size();
        let offset = ph.offset();
        if memsz == 0 {
            continue;
        }

        let first_page = vaddr & !0xfff;
        let mut page = first_page;
        while page < vaddr + memsz {
            let prot = page_prot.get(&page).copied().unwrap_or(UserProt::Rw);
            let page_idx = Page::<Size4KiB>::containing_address(VirtAddr::new(page));
            let mapper = space.mapper();
            let frame = if let Ok(f) = mapper.translate_page(page_idx) {
                f
            } else {
                drop(mapper);
                let mut fa = mm::FRAME_ALLOC.get().ok_or("sin memoria")?.lock();
                let f = FrameAllocator::<Size4KiB>::allocate_frame(&mut *fa).ok_or("sin memoria")?;
                unsafe {
                    mm::phys_to_virt(f.start_address().as_u64())
                        .as_mut_ptr::<[u8; 4096]>()
                        .write([0; 4096]);
                }
                f
            };
            let seg_start = vaddr.max(page);
            let seg_end = (vaddr + filesz).min(page + 4096);
            if seg_start < seg_end {
                let src = &data[(offset + (seg_start - vaddr)) as usize
                    ..(offset + (seg_end - vaddr)) as usize];
                let dst = mm::phys_to_virt(frame.start_address().as_u64() + (seg_start - page));
                unsafe {
                    core::ptr::copy_nonoverlapping(src.as_ptr(), dst.as_mut_ptr(), src.len())
                };
            }
            space.map_page(page, frame, prot).ok_or("map_page")?;
            page += 4096;
        }
        brk = brk.max(vaddr + memsz);
        if ty == Type::Tls {
            tls_base = vaddr;
        }
    }

    for (target, value) in relocations {
        space.write(target, &value.to_le_bytes()).ok_or("escritura de relocación")?;
    }
    Ok((entry, brk.next_multiple_of(4096), tls_base))
}

/// Carga perezosa: registra regiones mmap sobre `inode` en lugar de copiar el ELF.
pub fn load_lazy(
    space: &AddrSpace,
    head: &[u8],
    inode: u64,
    file_size: u64,
) -> Result<(u64, u64, u64), &'static str> {
    let elf = ElfFile::new(head)?;
    let bias = check_exec(&elf)?;
    if bias != 0 {
        return Err("PIE requiere carga eager");
    }
    let loads = collect_load_phs(&elf, file_size, bias)?;
    let entry = elf.header.pt2.entry_point().checked_add(bias).ok_or("entry ELF desbordada")?;
    if !entry_in_exec_load(entry, &loads) {
        return Err("entry fuera de segmentos cargados");
    }
    let mut brk = USER_BASE;
    let mut tls_base = 0u64;
    for ph in elf.program_iter() {
        let ty = ph.get_type()?;
        let vaddr = ph.virtual_addr().checked_add(bias).ok_or("dirección ELF desbordada")?;
        let memsz = ph.mem_size();
        let filesz = ph.file_size();
        let offset = ph.offset();
        if ty == Type::Tls {
            tls_base = vaddr;
            // `wild-soso` deja la plantilla fuera de los PT_LOAD. El PAL la
            // lee por su vaddr; si el fichero pasa de 64 KiB, este camino
            // perezoso es el que corre y sin región la lectura mata el proceso.
            if memsz == 0 || space.find_mmap_region(vaddr).is_some() {
                continue;
            }
        } else if ty != Type::Load {
            continue;
        }
        if memsz == 0 {
            continue;
        }
        if ty == Type::Load && ph.flags().is_write() && ph.flags().is_execute() {
            return Err("segmento W+X en el mismo PT_LOAD");
        }
        let page_delta = vaddr & 0xfff;
        let virt_start = vaddr - page_delta;
        let file_offset = offset - page_delta;
        let len = (vaddr + memsz - virt_start).next_multiple_of(4096);
        space.with_mmap_mut(|book| {
            book.regions.push(super::mmap::MmapRegion {
                virt_start,
                len,
                inode,
                file_offset,
                file_len: core::cmp::min(offset.saturating_add(filesz), file_size),
                writable: ph.flags().is_write(),
                exec: ph.flags().is_execute(),
                sin_acceso: false,
                shm_id: 0,
                v12_snapshot: false,
            });
        });
        let mut page = (vaddr + filesz).next_multiple_of(4096);
        while page < vaddr + memsz {
            space.ensure_mapped(page).ok_or("sin memoria")?;
            page += 4096;
        }
        brk = brk.max(vaddr + memsz);
    }
    Ok((entry, brk.next_multiple_of(4096), tls_base))
}

pub(crate) mod tls;
mod aslr;
mod dynamic;
pub use dynamic::load_linked;
pub(crate) use dynamic::RuntimeLibraries;
mod interp;
pub use interp::{has_interp, load_interpreted};

pub mod linux;
