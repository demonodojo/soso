//! Escritura mínima en FAT16/FAT32 (sin mtools): un fichero contiguo en el directorio raíz.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const SECTOR: u64 = 512;
/// Tamaño de I/O para huecos grandes (kernel / SOSOKRN): nunca un Vec del hueco entero.
const IO_CHUNK: usize = 256 * 1024;

struct Vol {
    base: u64,
    bps: u64,
    spc: u64,
    reserved: u64,
    num_fats: u64,
    spf: u64,
    fat16: bool,
    root_lba: u64,
    root_sectors: u64,
    data_start: u64,
}

pub fn find_root_entry(
    img: &Path,
    part_first_lba: u64,
    name11: &[u8; 11],
) -> Result<Option<(u32, u32)>, String> {
    let mut f = OpenOptions::new()
        .read(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;
    let offsets = root_dir_offsets(&mut f, &vol)?;
    find_entry(&mut f, &offsets, name11, false)
}

pub fn write_root_file(
    img: &Path,
    part_first_lba: u64,
    name: &[u8; 8],
    ext: &[u8; 3],
    data: &[u8],
) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;

    let mut name11 = [0u8; 11];
    name11[..8].copy_from_slice(name);
    name11[8..11].copy_from_slice(ext);

    let offsets = root_dir_offsets(&mut f, &vol)?;
    if let Some((cluster, size)) = find_entry(&mut f, &offsets, &name11, false)? {
        let clusters_needed =
            (data.len() as u64 + vol.bps * vol.spc - 1) / (vol.bps * vol.spc);
        let clusters_have = (size as u64 + vol.bps * vol.spc - 1) / (vol.bps * vol.spc);
        if size as usize == data.len() && clusters_have >= clusters_needed {
            write_at(
                &mut f,
                vol.data_start + (cluster as u64 - 2) * vol.spc * vol.bps,
                data,
            )?;
            return Ok(());
        }
        if size as usize != data.len() {
            return Err(format!(
                "{}.{} ya existe con tamaño {size} B (pedido {} B)",
                String::from_utf8_lossy(name).trim_end(),
                String::from_utf8_lossy(ext),
                data.len()
            ));
        }
    }

    let clusters_needed = (data.len() as u64 + vol.bps * vol.spc - 1) / (vol.bps * vol.spc);
    if clusters_needed == 0 {
        return Err("fichero vacío".into());
    }

    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;

    let start_cluster = if vol.fat16 {
        find_contiguous_run16(&fat, clusters_needed as u32)
    } else {
        find_contiguous_run32(&fat, clusters_needed as u32)
    }
    .ok_or_else(|| format!("sin {clusters_needed} clusters libres contiguos"))?;

    if vol.fat16 {
        mark_contiguous_chain16(&mut fat, start_cluster, clusters_needed as u32);
    } else {
        mark_contiguous_chain32(&mut fat, start_cluster, clusters_needed as u32);
    }
    let fat_off = vol.base + vol.reserved * vol.bps;
    write_at(&mut f, fat_off, &fat)?;
    if vol.num_fats > 1 {
        write_at(&mut f, fat_off + vol.spf * vol.bps, &fat)?;
    }

    write_at(
        &mut f,
        vol.data_start + (start_cluster - 2) as u64 * vol.spc * vol.bps,
        data,
    )?;

    install_dir_entry(
        &mut f,
        &vol,
        name,
        ext,
        start_cluster,
        data.len() as u32,
    )?;

    Ok(())
}

/// Crea (o rellena si ya tiene ese tamaño) un fichero raíz contiguo sin
/// materializar `size` bytes en RAM.
pub fn write_root_file_fill(
    img: &Path,
    part_first_lba: u64,
    name: &[u8; 8],
    ext: &[u8; 3],
    size: u32,
    fill: u8,
) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;

    let mut name11 = [0u8; 11];
    name11[..8].copy_from_slice(name);
    name11[8..11].copy_from_slice(ext);

    let offsets = root_dir_offsets(&mut f, &vol)?;
    if let Some((cluster, existing)) = find_entry(&mut f, &offsets, &name11, false)? {
        if existing == size {
            write_fill(
                &mut f,
                vol.data_start + (cluster as u64 - 2) * vol.spc * vol.bps,
                size as usize,
                fill,
            )?;
            return Ok(());
        }
        return Err(format!(
            "{}.{} ya existe con tamaño {existing} B (pedido {size} B)",
            String::from_utf8_lossy(name).trim_end(),
            String::from_utf8_lossy(ext)
        ));
    }

    let cluster_bytes = vol.bps * vol.spc;
    let n = clusters_needed(size as u64, cluster_bytes);
    if n == 0 {
        return Err("fichero vacío".into());
    }

    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;

    let start_cluster = find_run(&vol, &fat, n)
        .ok_or_else(|| format!("sin {n} clusters libres contiguos"))?;
    mark_run(&vol, &mut fat, start_cluster, n);
    write_fats(&mut f, &vol, &fat)?;
    write_fill(&mut f, cluster_off(&vol, start_cluster), size as usize, fill)?;
    install_dir_entry(&mut f, &vol, name, ext, start_cluster, size)?;
    Ok(())
}

/// Agranda un fichero de la raíz conservando el prefijo y rellenando con ceros.
/// Reubica a un run contiguo nuevo si no se puede extender in situ.
/// Copia y relleno van a trozos: un `Vec` del hueco (64–96 MiB) tumba el host.
pub fn grow_root_file(
    img: &Path,
    part_first_lba: u64,
    name11: &[u8; 11],
    new_size: u32,
) -> Result<u32, String> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;
    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;

    let root_cluster = if vol.fat16 {
        None
    } else {
        Some(((vol.root_lba - vol.data_start) / (vol.spc * vol.bps)) as u32 + 2)
    };
    let offsets = dir_sector_offsets(&vol, &fat, root_cluster);
    let (old_cluster, old_size, dir_off, ent_off) =
        find_entry_loc(&mut f, &offsets, name11, false)?
            .ok_or_else(|| format!("fichero {:?} no encontrado", ascii(name11)))?;

    if old_size >= new_size {
        return Ok(old_size);
    }

    let cluster_bytes = vol.spc * vol.bps;
    let old_n = clusters_needed(old_size as u64, cluster_bytes);
    let new_n = clusters_needed(new_size as u64, cluster_bytes);
    if new_n == 0 {
        return Err("fichero vacío".into());
    }

    let old_off = if old_cluster >= 2 {
        Some(cluster_off(&vol, old_cluster))
    } else {
        None
    };

    let inplace = old_cluster >= 2
        && old_n > 0
        && (new_n <= old_n
            || run_is_free(&vol, &fat, old_cluster + old_n, new_n - old_n));

    let start = if inplace {
        extend_chain(&vol, &mut fat, old_cluster, old_n, new_n);
        write_fats(&mut f, &vol, &fat)?;
        old_cluster
    } else if let Some(start) = find_run(&vol, &fat, new_n) {
        mark_run(&vol, &mut fat, start, new_n);
        write_fats(&mut f, &vol, &fat)?;
        let dst = cluster_off(&vol, start);
        if let Some(src) = old_off {
            if old_size > 0 {
                copy_bytes(&mut f, src, dst, old_size as usize)?;
            }
            if old_cluster >= 2 {
                free_chain(&vol, &mut fat, old_cluster);
                write_fats(&mut f, &vol, &fat)?;
            }
        }
        start
    } else {
        if old_cluster >= 2 {
            free_chain(&vol, &mut fat, old_cluster);
        }
        let start = find_run(&vol, &fat, new_n)
            .ok_or_else(|| format!("sin {new_n} clusters libres contiguos"))?;
        mark_run(&vol, &mut fat, start, new_n);
        write_fats(&mut f, &vol, &fat)?;
        let dst = cluster_off(&vol, start);
        if let Some(src) = old_off {
            if old_size > 0 {
                copy_bytes(&mut f, src, dst, old_size as usize)?;
            }
        }
        start
    };

    let pad_off = cluster_off(&vol, start) + old_size as u64;
    write_fill(&mut f, pad_off, (new_size - old_size) as usize, 0)?;
    write_dirent_cluster_size(&mut f, dir_off, ent_off, start, new_size)?;
    Ok(new_size)
}

fn free_chain(vol: &Vol, fat: &mut [u8], mut c: u32) {
    for _ in 0..1_000_000 {
        if c < 2 {
            break;
        }
        let next = fat_entry(vol, fat, c);
        if vol.fat16 {
            set_fat16(fat, c, 0);
        } else {
            set_fat32(fat, c, 0);
        }
        if next < 2 || is_eoc(vol, next) || next == c {
            break;
        }
        c = next;
    }
}

fn find_entry_loc(
    f: &mut std::fs::File,
    sector_offsets: &[u64],
    name11: &[u8; 11],
    want_dir: bool,
) -> Result<Option<(u32, u32, u64, usize)>, String> {
    for &off in sector_offsets {
        let mut sec = [0u8; 512];
        read_at(f, off, &mut sec)?;
        for i in 0..16 {
            let e = &sec[i * 32..i * 32 + 32];
            if e[0] == 0x00 {
                return Ok(None);
            }
            if e[0] == 0xE5 || e[11] & 0x0F == 0x0F || e[11] & 0x08 != 0 {
                continue;
            }
            if &e[0..11] != name11 || want_dir != (e[11] & 0x10 != 0) {
                continue;
            }
            let hi = u16::from_le_bytes([e[20], e[21]]) as u32;
            let lo = u16::from_le_bytes([e[26], e[27]]) as u32;
            let size = u32::from_le_bytes([e[28], e[29], e[30], e[31]]);
            return Ok(Some(((hi << 16) | lo, size, off, i * 32)));
        }
    }
    Ok(None)
}

/// Nombre 8.3 que fatfs/bootloader deja para `kernel-x86_64`.
pub const KERNEL_8_3: [u8; 11] = *b"KERNEL~1   ";
/// Nombre que el bootloader UEFI abre (`bootloader-x86_64-uefi` `load_kernel`).
const KERNEL_LFN: &str = "kernel-x86_64";

fn lfn_checksum(name11: &[u8; 11]) -> u8 {
    let mut sum: u8 = 0;
    for &b in name11 {
        sum = ((sum & 1) << 7).wrapping_add(sum >> 1).wrapping_add(b);
    }
    sum
}

fn lfn_units(e: &[u8]) -> [u16; 13] {
    let mut c = [0u16; 13];
    let mut j = 0;
    for off in [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30] {
        c[j] = u16::from_le_bytes([e[off], e[off + 1]]);
        j += 1;
    }
    c
}

fn encode_lfn(long: &str, name11: &[u8; 11]) -> Vec<[u8; 32]> {
    let mut units: Vec<u16> = long.encode_utf16().collect();
    if units.len() % 13 != 0 {
        units.push(0);
        while units.len() % 13 != 0 {
            units.push(0xFFFF);
        }
    }
    if units.is_empty() {
        units.resize(13, 0xFFFF);
        units[0] = 0;
    }
    let nents = units.len() / 13;
    let chk = lfn_checksum(name11);
    let mut out = Vec::with_capacity(nents);
    for i in (0..nents).rev() {
        let mut e = [0u8; 32];
        let seq = (i as u8) + 1;
        e[0] = if i + 1 == nents { seq | 0x40 } else { seq };
        e[11] = 0x0F;
        e[13] = chk;
        let chunk = &units[i * 13..i * 13 + 13];
        let mut k = 0;
        for off in [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30] {
            e[off..off + 2].copy_from_slice(&chunk[k].to_le_bytes());
            k += 1;
        }
        out.push(e);
    }
    out
}

fn kernel_lfn(name11: &[u8; 11]) -> Option<&'static str> {
    (*name11 == KERNEL_8_3).then_some(KERNEL_LFN)
}

/// Si `KERNEL~1` no tiene LFN `kernel-x86_64`, lo reescribe (el bootloader UEFI
/// no abre el 8.3 `KERNEL~1`).
pub fn ensure_kernel_lfn(img: &Path, part_first_lba: u64) -> Result<(), String> {
    let Ok(name) = find_root_kernel_name(img, part_first_lba) else {
        return Ok(());
    };
    let ents = list_dir_entries(img, part_first_lba, &[])?;
    if ents
        .iter()
        .any(|e| e.name11 == name && e.lfn.as_deref() == Some(KERNEL_LFN))
    {
        return Ok(());
    }
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;
    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;
    let root_cluster = if vol.fat16 {
        None
    } else {
        Some(((vol.root_lba - vol.data_start) / (vol.spc * vol.bps)) as u32 + 2)
    };
    let offsets = dir_sector_offsets(&vol, &fat, root_cluster);
    let (cluster, size) = delete_named_with_lfn(&mut f, &offsets, &name)?;
    install_entry_in_dir(
        &mut f,
        &offsets,
        &name,
        cluster,
        size,
        0x20,
        Some(KERNEL_LFN),
    )
}

fn delete_named_with_lfn(
    f: &mut std::fs::File,
    offsets: &[u64],
    name11: &[u8; 11],
) -> Result<(u32, u32), String> {
    // Todo el directorio en memoria: hay que mirar hacia atrás desde la
    // entrada corta, y el tramo puede cruzar de un sector al siguiente.
    let mut secs: Vec<(u64, [u8; 512])> = Vec::new();
    for &off in offsets {
        let mut sec = [0u8; 512];
        read_at(f, off, &mut sec)?;
        secs.push((off, sec));
    }
    let nslots = secs.len() * 16;

    let mut idx = None;
    for i in 0..nslots {
        let e = &secs[i / 16].1[(i % 16) * 32..(i % 16) * 32 + 32];
        if e[0] == 0x00 {
            break;
        }
        if e[0] == 0xE5 {
            continue;
        }
        if &e[0..11] == name11 && e[11] & 0x10 == 0 {
            idx = Some(i);
            break;
        }
    }
    let i = idx.ok_or_else(|| format!("fichero {:?} no encontrado", ascii(name11)))?;

    let e = &secs[i / 16].1[(i % 16) * 32..(i % 16) * 32 + 32];
    let hi = u16::from_le_bytes([e[20], e[21]]) as u32;
    let lo = u16::from_le_bytes([e[26], e[27]]) as u32;
    let size = u32::from_le_bytes([e[28], e[29], e[30], e[31]]);

    /* Las LFN de un nombre van **siempre** en un tramo contiguo justo delante
     * de su entrada 8.3, así que se borran por posición. Mirar el `checksum`
     * —como se hacía antes— dejaba vivas las que ya no casaban con el nombre:
     * huérfanas que nadie reclama y que el `espfat` del kernel cuenta como
     * ocupadas, hasta dejar la raíz «llena» con cuatro entradas dentro
     * (HP, 2026-11-15: `no pude reponer SOSOKRN.MET (RaizLlena)`). */
    let mut j = i;
    let mut borradas = 0usize;
    while j > 0 {
        j -= 1;
        let eo = (j % 16) * 32;
        let e = &mut secs[j / 16].1[eo..eo + 32];
        if e[0] == 0xE5 || e[11] != 0x0F {
            break;
        }
        e[0] = 0xE5;
        borradas += 1;
        if borradas >= 20 {
            break;
        }
    }
    let eo = (i % 16) * 32;
    secs[i / 16].1[eo] = 0xE5;

    let mut tocados = std::collections::BTreeSet::new();
    tocados.insert(i / 16);
    for k in 0..borradas {
        tocados.insert((i - 1 - k) / 16);
    }
    for si in tocados {
        write_at(f, secs[si].0, &secs[si].1)?;
    }
    Ok(((hi << 16) | lo, size))
}

/// Borra un fichero de la raíz, para poder fabricar en las pruebas una ESP
/// «antigua» a la que le falten los huecos de la transición.
pub fn delete_root_file(img: &Path, part_first_lba: u64, name11: &[u8; 11]) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;
    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;
    let root_cluster = if vol.fat16 {
        None
    } else {
        Some(((vol.root_lba - vol.data_start) / (vol.spc * vol.bps)) as u32 + 2)
    };
    let offsets = dir_sector_offsets(&vol, &fat, root_cluster);
    let (primer_cluster, _) = delete_named_with_lfn(&mut f, &offsets, name11)?;
    // Soltar la cadena: si no, el driver FAT del firmware no podría reutilizar
    // ese espacio y la prueba no se parecería a una ESP antigua de verdad.
    liberar_cadena(&mut f, &vol, &mut fat, primer_cluster)?;
    Ok(())
}

fn liberar_cadena(
    f: &mut std::fs::File,
    vol: &Vol,
    fat: &mut [u8],
    primero: u32,
) -> Result<(), String> {
    let fin = if vol.fat16 { 0xFFF8 } else { 0x0FFF_FFF8 };
    let mut c = primero;
    while c >= 2 && (c as u64) < fin {
        let siguiente = leer_fat(fat, vol, c);
        escribir_fat(fat, vol, c, 0);
        c = siguiente;
    }
    for i in 0..vol.num_fats {
        write_at(f, vol.base + (vol.reserved + i * vol.spf) * vol.bps, fat)?;
    }
    Ok(())
}

fn leer_fat(fat: &[u8], vol: &Vol, c: u32) -> u32 {
    if vol.fat16 {
        let o = c as usize * 2;
        u16::from_le_bytes([fat[o], fat[o + 1]]) as u32
    } else {
        let o = c as usize * 4;
        u32::from_le_bytes([fat[o], fat[o + 1], fat[o + 2], fat[o + 3]]) & 0x0FFF_FFFF
    }
}

fn escribir_fat(fat: &mut [u8], vol: &Vol, c: u32, v: u32) {
    if vol.fat16 {
        let o = c as usize * 2;
        fat[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes());
    } else {
        let o = c as usize * 4;
        fat[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
}

/// Localiza el kernel en la raíz: `KERNEL~1` o el primer fichero ELF.
pub fn find_root_kernel_name(img: &Path, part_first_lba: u64) -> Result<[u8; 11], String> {
    let files = list_root_files(img, part_first_lba)?;
    if files.iter().any(|(n, _)| *n == KERNEL_8_3) {
        return Ok(KERNEL_8_3);
    }
    for (name, size) in files {
        if size < 4 {
            continue;
        }
        let head = read_in_dir_prefix(img, part_first_lba, &[], &name, 4)?;
        if head == b"\x7fELF" {
            return Ok(name);
        }
    }
    Err("sin kernel ELF (KERNEL~1 / kernel-x86_64) en la ESP".into())
}

/// Sectores totales anunciados en el BPB (FAT16 `total_16` o FAT32 `total_32`).
#[allow(dead_code)] // test `--only kernel` 31→96 MiB
pub fn bpb_total_sectors(img: &Path, part_first_lba: u64) -> Result<u32, String> {
    let mut f = OpenOptions::new()
        .read(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let mut boot = [0u8; 512];
    read_at(&mut f, part_first_lba * SECTOR, &mut boot)?;
    if boot[510] != 0x55 || boot[511] != 0xAA {
        return Err("sin firma FAT boot".into());
    }
    let total16 = u16::from_le_bytes([boot[19], boot[20]]) as u32;
    let total32 = u32::from_le_bytes([boot[32], boot[33], boot[34], boot[35]]);
    Ok(if total16 != 0 { total16 } else { total32 })
}

/// Lee un fichero 8.3 existente (`dir_path` vacío = raíz).
pub fn read_in_dir(
    img: &Path,
    part_first_lba: u64,
    dir_path: &[[u8; 11]],
    file_name11: &[u8; 11],
) -> Result<Vec<u8>, String> {
    let mut f = OpenOptions::new()
        .read(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let located = locate_in_dir(&mut f, part_first_lba, dir_path, file_name11)?;
    let mut buf = vec![0u8; located.size as usize];
    read_at(&mut f, located.data_off, &mut buf)?;
    Ok(buf)
}

pub(crate) fn read_in_dir_prefix(
    img: &Path,
    part_first_lba: u64,
    dir_path: &[[u8; 11]],
    file_name11: &[u8; 11],
    n: usize,
) -> Result<Vec<u8>, String> {
    let mut f = OpenOptions::new()
        .read(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let located = locate_in_dir(&mut f, part_first_lba, dir_path, file_name11)?;
    let take = n.min(located.size as usize);
    let mut buf = vec![0u8; take];
    read_at(&mut f, located.data_off, &mut buf)?;
    Ok(buf)
}

/// Exchange two existing files' allocations in a freshly built offline image.
/// Directory names, FAT chains and free-space accounting remain unchanged.
/// The caller must discard the image on failure (not a live-update primitive).
pub fn swap_offline_file_allocations(
    img: &Path,
    part_first_lba: u64,
    dir_path: &[[u8; 11]],
    first: &[u8; 11],
    second: &[u8; 11],
) -> Result<(), String> {
    if first == second { return Err("identical swap names".into()); }
    let mut f = OpenOptions::new().read(true).write(true).open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;
    let fat = load_fat(&mut f, &vol)?;
    let dir = resolve_dir_cluster(&mut f, &vol, &fat, dir_path)?;
    let offsets = dir_sector_offsets(&vol, &fat, dir);
    let (a, a_size, a_off, a_ent) = find_entry_loc(&mut f, &offsets, first, false)?
        .ok_or_else(|| "first swap file missing".to_string())?;
    let (b, b_size, b_off, b_ent) = find_entry_loc(&mut f, &offsets, second, false)?
        .ok_or_else(|| "second swap file missing".to_string())?;
    if a < 2 || b < 2 || a == b || a_size == 0 || b_size == 0 {
        return Err("invalid swap allocations".into());
    }
    let a_data = locate_in_dir(&mut f, part_first_lba, dir_path, first)?;
    let b_data = locate_in_dir(&mut f, part_first_lba, dir_path, second)?;
    let a_end = a_data.data_off.checked_add(u64::from(a_size)).ok_or("swap overflow")?;
    let b_end = b_data.data_off.checked_add(u64::from(b_size)).ok_or("swap overflow")?;
    if a_data.data_off < b_end && b_data.data_off < a_end {
        return Err("overlapping swap allocations".into());
    }
    write_dirent_cluster_size(&mut f, a_off, a_ent, b, b_size)?;
    write_dirent_cluster_size(&mut f, b_off, b_ent, a, a_size)?;
    f.sync_all().map_err(|e| format!("sync offline swap: {e}"))?;
    let new_a = locate_in_dir(&mut f, part_first_lba, dir_path, first)?;
    let new_b = locate_in_dir(&mut f, part_first_lba, dir_path, second)?;
    if new_a.data_off != b_data.data_off || new_a.size != b_size
        || new_b.data_off != a_data.data_off || new_b.size != a_size {
        return Err("swap readback mismatch".into());
    }
    Ok(())
}

/// Sobrescribe **in situ** los datos de un fichero existente (`dir_path` son
/// componentes 8.3 de 11 bytes, p. ej. `EFI` → `b"EFI        "`), rellenando
/// con ceros hasta el tamaño original. No toca FAT ni directorios: exige que
/// `data` quepa en el fichero y que sus clusters sean contiguos (cierto en la
/// ESP recién generada por fatfs). Devuelve el tamaño original del fichero.
pub fn overwrite_in_dir(
    img: &Path,
    part_first_lba: u64,
    dir_path: &[[u8; 11]],
    file_name11: &[u8; 11],
    data: &[u8],
) -> Result<u32, String> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let located = locate_in_dir(&mut f, part_first_lba, dir_path, file_name11)?;

    if data.len() as u64 > located.size as u64 {
        return Err(format!(
            "los datos ({} B) no caben en el fichero original ({} B)",
            data.len(),
            located.size
        ));
    }

    write_at(&mut f, located.data_off, data)?;
    write_fill(
        &mut f,
        located.data_off + data.len() as u64,
        located.size as usize - data.len(),
        0,
    )?;
    Ok(located.size)
}

/// Copia un fichero 8.3 de `src` al hueco de `dst` (relleno a ceros) sin
/// cargar el hueco ni el origen entero en RAM.
pub fn overwrite_in_dir_from(
    dst: &Path,
    dst_lba: u64,
    dst_dir: &[[u8; 11]],
    dst_name: &[u8; 11],
    src: &Path,
    src_lba: u64,
    src_dir: &[[u8; 11]],
    src_name: &[u8; 11],
) -> Result<(u32, u32), String> {
    let mut src_f = OpenOptions::new()
        .read(true)
        .open(src)
        .map_err(|e| format!("open {}: {e}", src.display()))?;
    let mut dst_f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dst)
        .map_err(|e| format!("open {}: {e}", dst.display()))?;
    let src_loc = locate_in_dir(&mut src_f, src_lba, src_dir, src_name)?;
    let dst_loc = locate_in_dir(&mut dst_f, dst_lba, dst_dir, dst_name)?;
    if src_loc.size as u64 > dst_loc.size as u64 {
        return Err(format!(
            "los datos ({} B) no caben en el fichero original ({} B)",
            src_loc.size, dst_loc.size
        ));
    }
    copy_between(
        &mut src_f,
        src_loc.data_off,
        &mut dst_f,
        dst_loc.data_off,
        src_loc.size as usize,
    )?;
    let rest = dst_loc.size as usize - src_loc.size as usize;
    // Hueco live (64 MiB): el grow ya lo rellenó. No volver a escribir
    // decenas de MiB de ceros al USB (page cache → OOM). Huecos pequeños
    // (tests, EFI) sí se recortan enteros.
    let pad = if rest > 1024 * 1024 {
        IO_CHUNK.min(rest)
    } else {
        rest
    };
    write_fill(
        &mut dst_f,
        dst_loc.data_off + src_loc.size as u64,
        pad,
        0,
    )?;
    // `DONTNEED` a mitad de la copia tira páginas sucias: en el stick los
    // primeros 349 sectores del kernel no llegaban y el bootloader no veía ELF.
    // Primero se sincroniza, luego se suelta la caché y se relee del dispositivo.
    dst_f
        .sync_all()
        .map_err(|e| format!("fsync {}: {e}", dst.display()))?;
    drop_written_pages(&dst_f, dst_loc.data_off, src_loc.size as u64 + pad as u64);
    if let Err(e) = ranges_match(
        &mut src_f,
        src_loc.data_off,
        &mut dst_f,
        dst_loc.data_off,
        src_loc.size as usize,
    ) {
        copy_between(
            &mut src_f,
            src_loc.data_off,
            &mut dst_f,
            dst_loc.data_off,
            src_loc.size as usize,
        )?;
        write_fill(
            &mut dst_f,
            dst_loc.data_off + src_loc.size as u64,
            pad,
            0,
        )?;
        dst_f
            .sync_all()
            .map_err(|e| format!("fsync {}: {e}", dst.display()))?;
        drop_written_pages(&dst_f, dst_loc.data_off, src_loc.size as u64 + pad as u64);
        ranges_match(
            &mut src_f,
            src_loc.data_off,
            &mut dst_f,
            dst_loc.data_off,
            src_loc.size as usize,
        )
        .map_err(|e2| format!("{e}; reintento: {e2}"))?;
    }
    Ok((src_loc.size, dst_loc.size))
}

struct LocatedFile {
    data_off: u64,
    size: u32,
}

fn locate_in_dir(
    f: &mut std::fs::File,
    part_first_lba: u64,
    dir_path: &[[u8; 11]],
    file_name11: &[u8; 11],
) -> Result<LocatedFile, String> {
    let vol = read_vol(f, part_first_lba)?;

    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(f, vol.base + vol.reserved * vol.bps, &mut fat)?;

    // Raíz: área fija en FAT16; primer cluster (recalculado) en FAT32.
    let root_cluster = if vol.fat16 {
        None
    } else {
        Some(((vol.root_lba - vol.data_start) / (vol.spc * vol.bps)) as u32 + 2)
    };

    let mut dir = root_cluster;
    let mut in_root = vol.fat16;
    for comp in dir_path {
        let offsets = dir_sector_offsets(&vol, &fat, if in_root { None } else { dir });
        let (cluster, _) = find_entry(f, &offsets, comp, true)?
            .ok_or_else(|| format!("directorio {:?} no encontrado", ascii(comp)))?;
        dir = Some(cluster);
        in_root = false;
    }

    let offsets = dir_sector_offsets(&vol, &fat, if in_root { None } else { dir });
    let (cluster, size) = find_entry(f, &offsets, file_name11, false)?
        .ok_or_else(|| format!("fichero {:?} no encontrado", ascii(file_name11)))?;

    let cluster_bytes = vol.spc * vol.bps;
    if size > 0 {
        let clusters = ((size as u64 + cluster_bytes - 1) / cluster_bytes) as u32;
        let mut c = cluster;
        for i in 0..clusters {
            let next = fat_entry(&vol, &fat, c);
            if i + 1 < clusters {
                if next != c + 1 {
                    return Err(format!("fichero no contiguo (cluster {c} → {next})"));
                }
                c = next;
            } else if !is_eoc(&vol, next) {
                return Err(format!("cadena FAT no termina donde debería (cluster {c})"));
            }
        }
    }

    Ok(LocatedFile {
        data_off: vol.data_start + (cluster - 2) as u64 * cluster_bytes,
        size,
    })
}

/// Lista ficheros 8.3 del directorio raíz (sin LFN): `(nombre 11 bytes, tamaño)`.
pub fn list_root_files(img: &Path, part_first_lba: u64) -> Result<Vec<([u8; 11], u32)>, String> {
    let mut f = OpenOptions::new()
        .read(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;

    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;

    let root_cluster = if vol.fat16 {
        None
    } else {
        Some(((vol.root_lba - vol.data_start) / (vol.spc * vol.bps)) as u32 + 2)
    };
    let offsets = dir_sector_offsets(&vol, &fat, root_cluster);
    let mut out = Vec::new();
    for &off in &offsets {
        let mut sec = [0u8; 512];
        read_at(&mut f, off, &mut sec)?;
        for i in 0..16 {
            let e = &sec[i * 32..i * 32 + 32];
            if e[0] == 0x00 {
                return Ok(out);
            }
            if e[0] == 0xE5 || e[11] & 0x0F == 0x0F || e[11] & 0x08 != 0 {
                continue;
            }
            if e[11] & 0x10 != 0 {
                continue;
            }
            let size = u32::from_le_bytes([e[28], e[29], e[30], e[31]]);
            let name11: [u8; 11] = e[0..11].try_into().map_err(|_| "entry name")?;
            out.push((name11, size));
        }
    }
    Ok(out)
}

/// Lee un fichero contiguo del directorio raíz. Sirve para inspeccionar desde
/// el host lo que el guest dejó en la ESP (`SOSOBOOT.TXT`, `SOSOLOG.TXT`).
pub fn read_root_file(
    img: &Path,
    part_first_lba: u64,
    file_name11: &[u8; 11],
) -> Result<Vec<u8>, String> {
    let mut f = OpenOptions::new()
        .read(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;

    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;

    let root_cluster = if vol.fat16 {
        None
    } else {
        Some(((vol.root_lba - vol.data_start) / (vol.spc * vol.bps)) as u32 + 2)
    };
    let offsets = dir_sector_offsets(&vol, &fat, root_cluster);
    let (cluster, size) = find_entry(&mut f, &offsets, file_name11, false)?
        .ok_or_else(|| format!("fichero {:?} no encontrado", ascii(file_name11)))?;

    // Por la cadena, no de corrido: lo que reescriben el firmware o mtools puede
    // quedar fragmentado, y leer seguido devuelve bytes de otro fichero.
    let cluster_bytes = (vol.spc * vol.bps) as usize;
    let mut buf = vec![0u8; size as usize];
    let mut c = cluster;
    let trozos = buf.len().div_ceil(cluster_bytes);
    for (i, trozo) in buf.chunks_mut(cluster_bytes).enumerate() {
        read_at(&mut f, cluster_off(&vol, c), trozo)?;
        if i + 1 < trozos {
            let next = fat_entry(&vol, &fat, c);
            if next < 2 || next >= fat_cluster_max(&vol, &fat) {
                return Err(format!(
                    "cadena FAT de {:?} rota (cluster {c} → {next})", ascii(file_name11)));
            }
            c = next;
        }
    }
    Ok(buf)
}

/// Offsets absolutos (bytes) de los sectores de un directorio: raíz FAT16
/// (`None`) o cadena de clusters.
fn dir_sector_offsets(vol: &Vol, fat: &[u8], start_cluster: Option<u32>) -> Vec<u64> {
    match start_cluster {
        None => (0..vol.root_sectors)
            .map(|s| vol.root_lba + s * SECTOR)
            .collect(),
        Some(mut c) => {
            let mut v = Vec::new();
            loop {
                let lba = vol.data_start + (c as u64 - 2) * vol.spc * vol.bps;
                for s in 0..vol.spc {
                    v.push(lba + s * SECTOR);
                }
                let next = fat_entry(vol, fat, c);
                if next < 2 || is_eoc(vol, next) || v.len() > 65536 {
                    break;
                }
                c = next;
            }
            v
        }
    }
}

/// Busca una entrada 8.3 (nombre+extensión, 11 bytes) en los sectores dados.
/// Devuelve (primer cluster, tamaño). Ignora entradas LFN y etiquetas.
fn find_entry(
    f: &mut std::fs::File,
    sector_offsets: &[u64],
    name11: &[u8; 11],
    want_dir: bool,
) -> Result<Option<(u32, u32)>, String> {
    for &off in sector_offsets {
        let mut sec = [0u8; 512];
        read_at(f, off, &mut sec)?;
        for i in 0..16 {
            let e = &sec[i * 32..i * 32 + 32];
            if e[0] == 0x00 {
                return Ok(None);
            }
            if e[0] == 0xE5 || e[11] & 0x0F == 0x0F || e[11] & 0x08 != 0 {
                continue;
            }
            if &e[0..11] != name11 || want_dir != (e[11] & 0x10 != 0) {
                continue;
            }
            let hi = u16::from_le_bytes([e[20], e[21]]) as u32;
            let lo = u16::from_le_bytes([e[26], e[27]]) as u32;
            let size = u32::from_le_bytes([e[28], e[29], e[30], e[31]]);
            return Ok(Some(((hi << 16) | lo, size)));
        }
    }
    Ok(None)
}

fn fat_entry(vol: &Vol, fat: &[u8], cluster: u32) -> u32 {
    if vol.fat16 {
        fat16_entry(fat, cluster) as u32
    } else {
        fat32_entry(fat, cluster)
    }
}

fn is_eoc(vol: &Vol, entry: u32) -> bool {
    if vol.fat16 {
        entry >= 0xFFF8
    } else {
        entry >= 0x0FFF_FFF8
    }
}

fn load_fat(f: &mut std::fs::File, vol: &Vol) -> Result<Vec<u8>, String> {
    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(f, vol.base + vol.reserved * vol.bps, &mut fat)?;
    Ok(fat)
}

fn root_start_cluster(vol: &Vol) -> Option<u32> {
    if vol.fat16 {
        None
    } else {
        Some(((vol.root_lba - vol.data_start) / (vol.spc * vol.bps)) as u32 + 2)
    }
}

fn root_dir_offsets(f: &mut std::fs::File, vol: &Vol) -> Result<Vec<u64>, String> {
    match root_start_cluster(vol) {
        None => Ok(dir_sector_offsets(vol, &[], None)),
        Some(c) => {
            let fat = load_fat(f, vol)?;
            Ok(dir_sector_offsets(vol, &fat, Some(c)))
        }
    }
}

fn chain_last(vol: &Vol, fat: &[u8], start: u32) -> u32 {
    let mut c = start;
    loop {
        let next = fat_entry(vol, fat, c);
        if next < 2 || is_eoc(vol, next) {
            return c;
        }
        c = next;
    }
}

fn grow_fat32_root(
    f: &mut std::fs::File,
    vol: &Vol,
    fat: &mut [u8],
) -> Result<(), String> {
    let start = root_start_cluster(vol).ok_or_else(|| String::from("directorio raíz lleno"))?;
    let last = chain_last(vol, fat, start);
    let new = find_run(vol, fat, 1)
        .ok_or_else(|| String::from("sin cluster para ampliar el directorio raíz"))?;
    mark_run(vol, fat, new, 1);
    set_fat32(fat, last, new);
    write_fats(f, vol, fat)?;
    write_fill(
        f,
        cluster_off(vol, new),
        (vol.spc * vol.bps) as usize,
        0,
    )?;
    Ok(())
}

fn ascii(name: &[u8; 11]) -> String {
    String::from_utf8_lossy(name).trim().to_string()
}

fn read_vol(f: &mut std::fs::File, part_first_lba: u64) -> Result<Vol, String> {
    let base = part_first_lba * SECTOR;
    let mut boot = [0u8; 512];
    read_at(f, base, &mut boot)?;
    if boot[510] != 0x55 || boot[511] != 0xAA {
        return Err("sin firma FAT boot".into());
    }
    let bps = u16::from_le_bytes([boot[11], boot[12]]) as u64;
    if bps != SECTOR {
        return Err(format!("sector size {bps} != 512").into());
    }
    let spc = boot[13] as u64;
    if spc == 0 {
        return Err("sectors_per_cluster=0".into());
    }
    let reserved = u16::from_le_bytes([boot[14], boot[15]]) as u64;
    let num_fats = boot[16] as u64;
    let root_entries = u16::from_le_bytes([boot[17], boot[18]]);
    let spf16 = u16::from_le_bytes([boot[22], boot[23]]) as u64;
    let spf32 = u32::from_le_bytes([boot[36], boot[37], boot[38], boot[39]]) as u64;

    if root_entries != 0 {
        if spf16 == 0 {
            return Err("BPB FAT16 inválido".into());
        }
        let root_sectors = ((root_entries as u64 * 32) + bps - 1) / bps;
        let data_start = base + (reserved + num_fats * spf16 + root_sectors) * bps;
        Ok(Vol {
            base,
            bps,
            spc,
            reserved,
            num_fats,
            spf: spf16,
            fat16: true,
            root_lba: base + (reserved + num_fats * spf16) * bps,
            root_sectors,
            data_start,
        })
    } else {
        if spf32 == 0 {
            return Err("BPB FAT32 inválido".into());
        }
        let root_cluster = u32::from_le_bytes([boot[44], boot[45], boot[46], boot[47]]);
        if root_cluster < 2 {
            return Err("root_cluster inválido".into());
        }
        let data_start = base + (reserved + num_fats * spf32) * bps;
        Ok(Vol {
            base,
            bps,
            spc,
            reserved,
            num_fats,
            spf: spf32,
            fat16: false,
            root_lba: data_start + (root_cluster as u64 - 2) * spc * bps,
            root_sectors: spc,
            data_start,
        })
    }
}

fn read_at(f: &mut std::fs::File, off: u64, buf: &mut [u8]) -> Result<(), String> {
    f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
    f.read_exact(buf).map_err(|e| e.to_string())
}

fn write_at(f: &mut std::fs::File, off: u64, buf: &[u8]) -> Result<(), String> {
    f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
    f.write_all(buf).map_err(|e| e.to_string())
}

fn clusters_needed(size: u64, cluster_bytes: u64) -> u32 {
    if size == 0 {
        0
    } else {
        size.div_ceil(cluster_bytes) as u32
    }
}

fn cluster_off(vol: &Vol, cluster: u32) -> u64 {
    vol.data_start + (cluster as u64 - 2) * vol.spc * vol.bps
}

fn fat_cluster_max(vol: &Vol, fat: &[u8]) -> u32 {
    if vol.fat16 {
        (fat.len() / 2) as u32
    } else {
        (fat.len() / 4) as u32
    }
}

fn run_is_free(vol: &Vol, fat: &[u8], start: u32, count: u32) -> bool {
    if count == 0 {
        return true;
    }
    let max = fat_cluster_max(vol, fat);
    if start < 2 || start.saturating_add(count) > max {
        return false;
    }
    (0..count).all(|i| fat_entry(vol, fat, start + i) == 0)
}

fn find_run(vol: &Vol, fat: &[u8], count: u32) -> Option<u32> {
    if vol.fat16 {
        find_contiguous_run16(fat, count)
    } else {
        find_contiguous_run32(fat, count)
    }
}

fn mark_run(vol: &Vol, fat: &mut [u8], start: u32, count: u32) {
    if vol.fat16 {
        mark_contiguous_chain16(fat, start, count);
    } else {
        mark_contiguous_chain32(fat, start, count);
    }
}

fn extend_chain(vol: &Vol, fat: &mut [u8], start: u32, old_n: u32, new_n: u32) {
    if new_n <= old_n {
        return;
    }
    let extra = start + old_n;
    if old_n > 0 {
        if vol.fat16 {
            set_fat16(fat, start + old_n - 1, extra as u16);
        } else {
            set_fat32(fat, start + old_n - 1, extra);
        }
    }
    mark_run(vol, fat, extra, new_n - old_n);
}

/// Refresh only the advisory FAT32 FSInfo fields on a bounded offline ESP
/// copy after raw allocation changes. Never repair FAT chains or directories:
/// the subsequent read-only fsck must still reject structural corruption.
pub(crate) fn refresh_offline_fsinfo(img: &Path) -> Result<(), String> {
    let mut f = OpenOptions::new().read(true).write(true).open(img)
        .map_err(|e| format!("open FSInfo {}: {e}", img.display()))?;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > 1024 * 1024 * 1024 {
        return Err("FSInfo requires a bounded regular ESP copy".into());
    }
    let mut boot = [0u8; 512];
    read_at(&mut f, 0, &mut boot)?;
    let p = espfat_core::Params::parse(&boot).map_err(|e| format!("FSInfo BPB: {e:?}"))?;
    if !p.is_fat32 { return Ok(()); }
    let total = u64::from(p.total_sectors);
    let reserved = u64::from(p.reserved_sectors);
    let spf = u64::from(p.sectors_per_fat);
    let fats = u64::from(p.num_fats);
    let data_start = reserved + fats * spf;
    let spc = u64::from(p.sectors_per_cluster);
    if total * SECTOR > meta.len() || total <= data_start || !spc.is_power_of_two() {
        return Err("invalid FAT32 FSInfo geometry".into());
    }
    let clusters = (total - data_start) / spc;
    if clusters < 65525 || clusters + 2 > spf * SECTOR / 4
        || u64::from(p.root_cluster) > clusters + 1 {
        return Err("invalid FAT32 cluster count".into());
    }
    let mut fat = vec![0u8; (spf * SECTOR) as usize];
    read_at(&mut f, reserved * SECTOR, &mut fat)?;
    let mut mirror = vec![0u8; fat.len()];
    for i in 1..fats {
        read_at(&mut f, (reserved + i * spf) * SECTOR, &mut mirror)?;
        if mirror != fat { return Err("FAT mirrors disagree; refusing FSInfo refresh".into()); }
    }
    let mut free = 0u32;
    let mut next = u32::MAX;
    for c in 2..clusters + 2 {
        let off = c as usize * 4;
        let v = u32::from_le_bytes(fat[off..off+4].try_into().unwrap()) & 0x0fff_ffff;
        if v == 0 {
            free += 1;
            if next == u32::MAX { next = c as u32; }
        }
    }
    let info = u64::from(u16::from_le_bytes([boot[48], boot[49]]));
    let backup = u64::from(u16::from_le_bytes([boot[50], boot[51]]));
    if info == 0 || info >= reserved {
        return Err("invalid primary FSInfo sector".into());
    }
    let mut sectors = vec![info];
    if backup != 0 && backup != 0xffff {
        if backup >= reserved || backup + info >= reserved || backup + info == info {
            return Err("invalid backup FSInfo sector".into());
        }
        sectors.push(backup + info);
    }
    // Validate both copies before changing either one.
    let mut updates = Vec::new();
    for lba in sectors {
        let mut sec = [0u8; 512];
        read_at(&mut f, lba * SECTOR, &mut sec)?;
        if sec[0..4] != 0x4161_5252u32.to_le_bytes()
            || sec[484..488] != 0x6141_7272u32.to_le_bytes()
            || sec[508..512] != 0xaa55_0000u32.to_le_bytes() {
            return Err(format!("invalid FSInfo signatures at sector {lba}"));
        }
        sec[488..492].copy_from_slice(&free.to_le_bytes());
        sec[492..496].copy_from_slice(&next.to_le_bytes());
        updates.push((lba, sec));
    }
    for (lba, sec) in updates {
        write_at(&mut f, lba * SECTOR, &sec)?;
    }
    f.sync_all().map_err(|e| e.to_string())
}

fn write_fats(f: &mut std::fs::File, vol: &Vol, fat: &[u8]) -> Result<(), String> {
    let fat_off = vol.base + vol.reserved * vol.bps;
    write_at(f, fat_off, fat)?;
    if vol.num_fats > 1 {
        write_at(f, fat_off + vol.spf * vol.bps, fat)?;
    }
    Ok(())
}

fn write_dirent_cluster_size(
    f: &mut std::fs::File,
    dir_off: u64,
    ent_off: usize,
    cluster: u32,
    size: u32,
) -> Result<(), String> {
    let mut sec = [0u8; 512];
    read_at(f, dir_off, &mut sec)?;
    sec[ent_off + 20..ent_off + 22].copy_from_slice(&(cluster >> 16).to_le_bytes()[..2]);
    sec[ent_off + 26..ent_off + 28].copy_from_slice(&(cluster as u16).to_le_bytes());
    sec[ent_off + 28..ent_off + 32].copy_from_slice(&size.to_le_bytes());
    write_at(f, dir_off, &sec)
}

fn write_fill(f: &mut std::fs::File, off: u64, len: usize, byte: u8) -> Result<(), String> {
    if len == 0 {
        return Ok(());
    }
    let chunk = vec![byte; IO_CHUNK.min(len)];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(chunk.len());
        write_at(f, off + done as u64, &chunk[..n])?;
        done += n;
        if len > IO_CHUNK {
            drop_written_pages(f, off + (done - n) as u64, n as u64);
        }
    }
    Ok(())
}

#[cfg(all(unix, target_os = "linux"))]
fn drop_written_pages(f: &std::fs::File, off: u64, len: u64) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        posix_fadvise(f.as_raw_fd(), off as i64, len as i64, POSIX_FADV_DONTNEED);
    }
}

#[cfg(all(unix, target_os = "linux"))]
const POSIX_FADV_DONTNEED: i32 = 4;

#[cfg(all(unix, target_os = "linux"))]
unsafe extern "C" {
    fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
}

#[cfg(not(all(unix, target_os = "linux")))]
fn drop_written_pages(_f: &std::fs::File, _off: u64, _len: u64) {}

pub(crate) fn drop_path_cache(path: &Path) {
    if let Ok(f) = OpenOptions::new().read(true).open(path) {
        drop_written_pages(&f, 0, 0);
    }
}

/// Copia recursiva de un árbol FAT (16/32, 8.3 + subdirs) sin montar ni root.
/// El destino debe ser FAT32 (p. ej. ESP live de 192 MiB).
pub fn copy_fat_partition(
    src: &Path,
    src_lba: u64,
    dst: &Path,
    dst_lba: u64,
) -> Result<(), String> {
    let mut probe = OpenOptions::new()
        .read(true)
        .open(dst)
        .map_err(|e| format!("open {}: {e}", dst.display()))?;
    let dst_vol = read_vol(&mut probe, dst_lba)?;
    if dst_vol.fat16 {
        return Err("copy_fat_partition: destino FAT16 no soportado".into());
    }
    copy_dir_tree(src, src_lba, dst, dst_lba, &[])
}

fn copy_dir_tree(
    src: &Path,
    src_lba: u64,
    dst: &Path,
    dst_lba: u64,
    dir_path: &[[u8; 11]],
) -> Result<(), String> {
    for ent in list_dir_entries(src, src_lba, dir_path)? {
        if ent.is_dir {
            mkdir_in_dir(dst, dst_lba, dir_path, &ent.name11)?;
            let mut sub = dir_path.to_vec();
            sub.push(ent.name11);
            copy_dir_tree(src, src_lba, dst, dst_lba, &sub)?;
        } else {
            let data = read_in_dir(src, src_lba, dir_path, &ent.name11)?;
            let lfn = ent.lfn.as_deref().or_else(|| kernel_lfn(&ent.name11));
            write_in_dir(dst, dst_lba, dir_path, &ent.name11, &data, lfn)?;
        }
    }
    Ok(())
}

struct DirEnt {
    name11: [u8; 11],
    is_dir: bool,
    lfn: Option<String>,
}

fn list_dir_entries(
    img: &Path,
    part_first_lba: u64,
    dir_path: &[[u8; 11]],
) -> Result<Vec<DirEnt>, String> {
    let mut f = OpenOptions::new()
        .read(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;
    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;
    let dir_cluster = resolve_dir_cluster(&mut f, &vol, &fat, dir_path)?;
    let offsets = dir_sector_offsets(&vol, &fat, dir_cluster);
    let mut out = Vec::new();
    let mut pending: Vec<(u8, u8, [u16; 13])> = Vec::new();
    for &off in &offsets {
        let mut sec = [0u8; 512];
        read_at(&mut f, off, &mut sec)?;
        for i in 0..16 {
            let e = &sec[i * 32..i * 32 + 32];
            if e[0] == 0x00 {
                return Ok(out);
            }
            if e[0] == 0xE5 {
                pending.clear();
                continue;
            }
            if e[11] == 0x0F {
                pending.push((e[0] & 0x1F, e[13], lfn_units(e)));
                continue;
            }
            if e[11] & 0x08 != 0 {
                pending.clear();
                continue;
            }
            if &e[0..8] == b".       " || &e[0..8] == b"..      " {
                pending.clear();
                continue;
            }
            let name11: [u8; 11] = e[0..11].try_into().map_err(|_| "entry name")?;
            let lfn = take_lfn(&mut pending, &name11);
            out.push(DirEnt {
                name11,
                is_dir: e[11] & 0x10 != 0,
                lfn,
            });
        }
    }
    Ok(out)
}

fn take_lfn(pending: &mut Vec<(u8, u8, [u16; 13])>, name11: &[u8; 11]) -> Option<String> {
    let chk = lfn_checksum(name11);
    if pending.is_empty() || pending.iter().any(|(_, c, _)| *c != chk) {
        pending.clear();
        return None;
    }
    pending.sort_by_key(|(s, _, _)| *s);
    let mut units = Vec::new();
    for (_, _, ch) in pending.drain(..) {
        for u in ch {
            if u == 0 {
                return Some(String::from_utf16_lossy(&units));
            }
            if u != 0xFFFF {
                units.push(u);
            }
        }
    }
    Some(String::from_utf16_lossy(&units))
}

/// `None` = raíz FAT16; `Some(c)` = raíz FAT32 o subdirectorio.
fn resolve_dir_cluster(
    f: &mut std::fs::File,
    vol: &Vol,
    fat: &[u8],
    dir_path: &[[u8; 11]],
) -> Result<Option<u32>, String> {
    let mut cluster = if vol.fat16 {
        None
    } else {
        Some(((vol.root_lba - vol.data_start) / (vol.spc * vol.bps)) as u32 + 2)
    };
    for comp in dir_path {
        let offsets = dir_sector_offsets(vol, fat, cluster);
        cluster = Some(
            find_entry(f, &offsets, comp, true)?
                .map(|(c, _)| c)
                .ok_or_else(|| format!("directorio {:?} no encontrado", ascii(comp)))?,
        );
    }
    Ok(cluster)
}

fn write_in_dir(
    img: &Path,
    part_first_lba: u64,
    dir_path: &[[u8; 11]],
    name11: &[u8; 11],
    data: &[u8],
    lfn: Option<&str>,
) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;
    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;

    let dir_cluster = resolve_dir_cluster(&mut f, &vol, &fat, dir_path)?;
    let offsets = dir_sector_offsets(&vol, &fat, dir_cluster);
    if find_entry(&mut f, &offsets, name11, false)?.is_some() {
        return Err(format!("fichero {:?} ya existe", ascii(name11)));
    }

    let cluster_bytes = vol.bps * vol.spc;
    let n = clusters_needed(data.len() as u64, cluster_bytes);
    if n == 0 {
        return Err("fichero vacío".into());
    }
    let start = find_run(&vol, &fat, n).ok_or_else(|| format!("sin {n} clusters libres"))?;
    mark_run(&vol, &mut fat, start, n);
    write_fats(&mut f, &vol, &fat)?;
    write_at(&mut f, cluster_off(&vol, start), data)?;
    install_entry_in_dir(
        &mut f,
        &offsets,
        name11,
        start,
        data.len() as u32,
        0x20,
        lfn.or_else(|| kernel_lfn(name11)),
    )
}

fn mkdir_in_dir(
    img: &Path,
    part_first_lba: u64,
    parent_path: &[[u8; 11]],
    name11: &[u8; 11],
) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .map_err(|e| format!("open: {e}"))?;
    let vol = read_vol(&mut f, part_first_lba)?;
    let fat_bytes = (vol.spf * vol.bps) as usize;
    let mut fat = vec![0u8; fat_bytes];
    read_at(&mut f, vol.base + vol.reserved * vol.bps, &mut fat)?;

    let parent_cluster = resolve_dir_cluster(&mut f, &vol, &fat, parent_path)?;
    let parent_offsets = dir_sector_offsets(&vol, &fat, parent_cluster);
    if find_entry(&mut f, &parent_offsets, name11, true)?.is_some() {
        return Ok(());
    }

    let start = find_run(&vol, &fat, 1).ok_or_else(|| "sin cluster para directorio".to_string())?;
    mark_run(&vol, &mut fat, start, 1);
    write_fats(&mut f, &vol, &fat)?;
    write_fill(
        &mut f,
        cluster_off(&vol, start),
        (vol.spc * vol.bps) as usize,
        0,
    )?;

    let dot = *b".          ";
    let dotdot = *b"..         ";
    // FAT encodes the root as cluster zero in a child's '..' entry,
    // including FAT32 (where the root itself occupies a real cluster).
    let parent_num = if parent_path.is_empty() {
        0
    } else {
        parent_cluster.ok_or("subdirectory without parent cluster")?
    };
    let new_offsets = dir_sector_offsets(&vol, &fat, Some(start));
    install_entry_in_dir(&mut f, &new_offsets, &dot, start, 0, 0x10, None)?;
    install_entry_in_dir(&mut f, &new_offsets, &dotdot, parent_num, 0, 0x10, None)?;
    install_entry_in_dir(
        &mut f,
        &parent_offsets,
        name11,
        start,
        0,
        0x10,
        None,
    )
}

fn install_entry_in_dir(
    f: &mut std::fs::File,
    sector_offsets: &[u64],
    name11: &[u8; 11],
    cluster: u32,
    size: u32,
    attr: u8,
    lfn: Option<&str>,
) -> Result<(), String> {
    let lfn_ents = lfn.map(|s| encode_lfn(s, name11)).unwrap_or_default();
    let need = lfn_ents.len() + 1;
    let mut secs: Vec<(u64, [u8; 512])> = Vec::new();
    for &off in sector_offsets {
        let mut sec = [0u8; 512];
        read_at(f, off, &mut sec)?;
        secs.push((off, sec));
    }
    let nslots = secs.len() * 16;
    let is_free = |secs: &[(u64, [u8; 512])], i: usize| {
        let b = secs[i / 16].1[(i % 16) * 32];
        b == 0x00 || b == 0xE5
    };
    let mut start = 0usize;
    while start + need <= nslots {
        if (0..need).all(|k| is_free(&secs, start + k)) {
            for (k, ent) in lfn_ents.iter().enumerate() {
                let i = start + k;
                let eo = (i % 16) * 32;
                secs[i / 16].1[eo..eo + 32].copy_from_slice(ent);
            }
            let i = start + lfn_ents.len();
            let si = i / 16;
            let eo = (i % 16) * 32;
            let e = &mut secs[si].1;
            e[eo..eo + 11].copy_from_slice(name11);
            e[eo + 11] = attr;
            e[eo + 12..eo + 32].fill(0);
            e[eo + 20..eo + 22].copy_from_slice(&(cluster >> 16).to_le_bytes()[..2]);
            e[eo + 26..eo + 28].copy_from_slice(&(cluster as u16).to_le_bytes());
            e[eo + 28..eo + 32].copy_from_slice(&size.to_le_bytes());
            let mut written = std::collections::BTreeSet::new();
            for k in 0..need {
                written.insert((start + k) / 16);
            }
            for si in written {
                write_at(f, secs[si].0, &secs[si].1)?;
            }
            return Ok(());
        }
        start += 1;
    }
    Err(format!("directorio lleno al crear {:?}", ascii(name11)))
}

fn copy_bytes(f: &mut std::fs::File, src: u64, dst: u64, len: usize) -> Result<(), String> {
    if len == 0 || src == dst {
        return Ok(());
    }
    let mut buf = vec![0u8; IO_CHUNK.min(len)];
    if dst > src && dst < src + len as u64 {
        let mut done = 0usize;
        while done < len {
            let n = (len - done).min(buf.len());
            let off = len - done - n;
            read_at(f, src + off as u64, &mut buf[..n])?;
            write_at(f, dst + off as u64, &buf[..n])?;
            done += n;
        }
    } else {
        let mut done = 0usize;
        while done < len {
            let n = (len - done).min(buf.len());
            read_at(f, src + done as u64, &mut buf[..n])?;
            write_at(f, dst + done as u64, &buf[..n])?;
            done += n;
        }
    }
    Ok(())
}

fn ranges_match(
    src: &mut std::fs::File,
    src_off: u64,
    dst: &mut std::fs::File,
    dst_off: u64,
    len: usize,
) -> Result<(), String> {
    if len == 0 {
        return Ok(());
    }
    let mut a = vec![0u8; IO_CHUNK.min(len)];
    let mut b = vec![0u8; a.len()];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(a.len());
        read_at(src, src_off + done as u64, &mut a[..n])?;
        read_at(dst, dst_off + done as u64, &mut b[..n])?;
        if a[..n] != b[..n] {
            let rel = a[..n]
                .iter()
                .zip(b[..n].iter())
                .position(|(x, y)| x != y)
                .unwrap_or(0);
            let at = done + rel;
            return Err(format!(
                "el destino no conserva el origen en el byte {at} (origen {:02x?}, destino {:02x?})",
                &a[rel..(rel + 4).min(n)],
                &b[rel..(rel + 4).min(n)]
            ));
        }
        done += n;
    }
    Ok(())
}

fn copy_between(
    src: &mut std::fs::File,
    src_off: u64,
    dst: &mut std::fs::File,
    dst_off: u64,
    len: usize,
) -> Result<(), String> {
    if len == 0 {
        return Ok(());
    }
    let mut buf = vec![0u8; IO_CHUNK.min(len)];
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(buf.len());
        read_at(src, src_off + done as u64, &mut buf[..n])?;
        write_at(dst, dst_off + done as u64, &buf[..n])?;
        done += n;
    }
    Ok(())
}

fn find_contiguous_run16(fat: &[u8], count: u32) -> Option<u32> {
    let max = (fat.len() / 2) as u32;
    let mut cluster = 2u32;
    while cluster + count <= max {
        let mut ok = true;
        for i in 0..count {
            if fat16_entry(fat, cluster + i) != 0 {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(cluster);
        }
        cluster += 1;
    }
    None
}

fn find_contiguous_run32(fat: &[u8], count: u32) -> Option<u32> {
    let max = (fat.len() / 4) as u32;
    let mut cluster = 2u32;
    while cluster + count <= max {
        let mut ok = true;
        for i in 0..count {
            if fat32_entry(fat, cluster + i) != 0 {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(cluster);
        }
        cluster += 1;
    }
    None
}

fn fat16_entry(fat: &[u8], cluster: u32) -> u16 {
    let off = (cluster as usize) * 2;
    u16::from_le_bytes([fat[off], fat[off + 1]])
}

fn fat32_entry(fat: &[u8], cluster: u32) -> u32 {
    let off = (cluster as usize) * 4;
    u32::from_le_bytes([fat[off], fat[off + 1], fat[off + 2], fat[off + 3]]) & 0x0FFF_FFFF
}

fn set_fat16(fat: &mut [u8], cluster: u32, value: u16) {
    let off = (cluster as usize) * 2;
    fat[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

fn set_fat32(fat: &mut [u8], cluster: u32, value: u32) {
    let off = (cluster as usize) * 4;
    let old = u32::from_le_bytes([fat[off], fat[off + 1], fat[off + 2], fat[off + 3]]);
    let new = (old & 0xF000_0000) | (value & 0x0FFF_FFFF);
    fat[off..off + 4].copy_from_slice(&new.to_le_bytes());
}

fn mark_contiguous_chain16(fat: &mut [u8], start: u32, count: u32) {
    for i in 0..count - 1 {
        set_fat16(fat, start + i, (start + i + 1) as u16);
    }
    set_fat16(fat, start + count - 1, 0xFFFF);
}

fn mark_contiguous_chain32(fat: &mut [u8], start: u32, count: u32) {
    for i in 0..count - 1 {
        set_fat32(fat, start + i, start + i + 1);
    }
    set_fat32(fat, start + count - 1, 0x0FFF_FFFF);
}

fn install_dir_entry(
    f: &mut std::fs::File,
    vol: &Vol,
    name: &[u8; 8],
    ext: &[u8; 3],
    cluster: u32,
    size: u32,
) -> Result<(), String> {
    let mut fat = load_fat(f, vol)?;
    for _ in 0..8 {
        let offsets = dir_sector_offsets(vol, &fat, root_start_cluster(vol));
        for &sec_off in &offsets {
            let mut sec = [0u8; 512];
            read_at(f, sec_off, &mut sec)?;
            for i in 0..16 {
                let off = i * 32;
                if sec[off] == 0x00 || sec[off] == 0xE5 {
                    sec[off..off + 8].copy_from_slice(name);
                    sec[off + 8..off + 11].copy_from_slice(ext);
                    sec[off + 11] = 0x20;
                    sec[off + 20..off + 22]
                        .copy_from_slice(&(cluster >> 16).to_le_bytes()[..2]);
                    sec[off + 26..off + 28].copy_from_slice(&(cluster as u16).to_le_bytes());
                    sec[off + 28..off + 32].copy_from_slice(&size.to_le_bytes());
                    write_at(f, sec_off, &sec)?;
                    return Ok(());
                }
            }
        }
        if vol.fat16 {
            return Err("directorio raíz lleno".into());
        }
        grow_fat32_root(f, vol, &mut fat)?;
    }
    Err("directorio raíz lleno".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::Command;

    fn write_min_fat16(img: &mut std::fs::File) {
        let mut boot = [0u8; 512];
        boot[510] = 0x55;
        boot[511] = 0xAA;
        boot[11..13].copy_from_slice(&512u16.to_le_bytes());
        boot[13] = 1;
        boot[16] = 2;
        boot[17..19].copy_from_slice(&512u16.to_le_bytes());
        boot[22..24].copy_from_slice(&1u16.to_le_bytes());
        img.write_all(&boot).unwrap();
        img.write_all(&vec![0u8; 512 * 2]).unwrap();
        img.write_all(&vec![0u8; 512 * 32]).unwrap();
        img.write_all(&vec![0u8; 512 * 64]).unwrap();
    }

    #[test]
    fn write_root_file_twice_no_duplica() {
        let path = std::env::temp_dir().join("soso-fat32-write-test.img");
        {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            write_min_fat16(&mut f);
        }
        let name = *b"TESTFILE";
        let ext = *b"TXT";
        write_root_file(&path, 0, &name, &ext, b"uno").unwrap();
        write_root_file(&path, 0, &name, &ext, b"uno").unwrap();
        let mut name11 = [0u8; 11];
        name11[..8].copy_from_slice(&name);
        name11[8..11].copy_from_slice(&ext);
        let mut f = std::fs::OpenOptions::new().read(true).open(&path).unwrap();
        let vol = read_vol(&mut f, 0).unwrap();
        let mut count = 0;
        for s in 0..vol.root_sectors {
            let mut sec = [0u8; 512];
            read_at(&mut f, vol.root_lba + s * 512, &mut sec).unwrap();
            for i in 0..16 {
                let e = &sec[i * 32..i * 32 + 32];
                if e[0] != 0x00 && e[0] != 0xE5 && &e[0..11] == &name11 {
                    count += 1;
                }
            }
        }
        let _ = std::fs::remove_file(&path);
        assert_eq!(count, 1);
    }

    /// El kernel que reescribe el firmware en una ESP con huecos queda partido.
    #[test]
    fn read_root_file_sigue_la_cadena() {
        let path = std::env::temp_dir()
            .join(format!("soso-fat-cadena-{}.img", std::process::id()));
        write_min_fat16(&mut std::fs::File::create(&path).unwrap());
        // La imagen mínima no declara sectores reservados y su FAT cae encima
        // del sector de arranque; aquí se escribe en ella.
        write_at(&mut OpenOptions::new().write(true).open(&path).unwrap(), 14, &[1, 0]).unwrap();
        let datos: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        write_root_file(&path, 0, b"PARTIDO ", b"BIN", &datos).unwrap();
        // Mueve el segundo cluster tres más allá y deja basura en su sitio.
        let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let vol = read_vol(&mut f, 0).unwrap();
        let fat = load_fat(&mut f, &vol).unwrap();
        let uno = (2..60).find(|c| fat_entry(&vol, &fat, *c) == c + 1).unwrap();
        let lejos = uno + 4;
        write_at(&mut f, cluster_off(&vol, lejos), &datos[512..]).unwrap();
        write_at(&mut f, cluster_off(&vol, uno + 1), &[0xEE; 512]).unwrap();
        let fat_off = vol.base + vol.reserved * vol.bps;
        write_at(&mut f, fat_off + u64::from(uno) * 2, &(lejos as u16).to_le_bytes()).unwrap();
        write_at(&mut f, fat_off + u64::from(lejos) * 2, &0xFFFFu16.to_le_bytes()).unwrap();
        assert_eq!(read_root_file(&path, 0, b"PARTIDO BIN").unwrap(), datos);
        // Una cadena cortada es un error, no bytes ajenos.
        write_at(&mut f, fat_off + u64::from(uno) * 2, &0xFFFFu16.to_le_bytes()).unwrap();
        assert!(read_root_file(&path, 0, b"PARTIDO BIN").is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn offline_efi_swap_accepts_larger_shim() {
        let path = std::env::temp_dir().join(format!("soso-efi-swap-{}", std::process::id()));
        std::fs::File::create(&path).unwrap().set_len(64 * 1024 * 1024).unwrap();
        assert!(Command::new("mkfs.vfat").args(["-F", "32", "-s", "1"])
            .arg(&path).status().unwrap().success());
        let efi = *b"EFI        ";
        let boot = *b"BOOT       ";
        let dir = [efi, boot];
        mkdir_in_dir(&path, 0, &[], &efi).unwrap();
        mkdir_in_dir(&path, 0, &[efi], &boot).unwrap();
        let loader = vec![0x5a; 156672];
        let shim = vec![0xa5; 164352];
        write_in_dir(&path, 0, &dir, b"BOOTX64 EFI", &loader, None).unwrap();
        write_in_dir(&path, 0, &dir, b"BOOTSOSOEFI", &shim, None).unwrap();
        refresh_offline_fsinfo(&path).unwrap();
        swap_offline_file_allocations(&path, 0, &dir, b"BOOTX64 EFI", b"BOOTSOSOEFI").unwrap();
        assert_eq!(read_in_dir(&path, 0, &dir, b"BOOTX64 EFI").unwrap(), shim);
        assert_eq!(read_in_dir(&path, 0, &dir, b"BOOTSOSOEFI").unwrap(), loader);
        let check = Command::new("fsck.fat").arg("-n").arg(&path).output().unwrap();
        assert!(check.status.success(), "{} {}", String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a1_offline_fat_metadata() {
        // The A1 CI job explicitly installs dosfstools and runs this test.
        if Command::new("mkfs.vfat").arg("-V").output().is_err()
            || Command::new("fsck.fat").arg("--help").output().is_err() {
            eprintln!("a1_offline_fat_metadata: dosfstools unavailable");
            return;
        }
        let dir = std::env::temp_dir().join(format!("soso-a1-fat-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let _cleanup = Cleanup(dir.clone());
        let img = dir.join("esp.img");
        std::fs::File::create(&img).unwrap().set_len(64 * 1024 * 1024).unwrap();
        assert!(Command::new("mkfs.vfat").args(["-F", "32", "-s", "1"])
            .arg(&img).status().unwrap().success());
        let efi = *b"EFI        ";
        let boot = *b"BOOT       ";
        mkdir_in_dir(&img, 0, &[], &efi).unwrap();
        mkdir_in_dir(&img, 0, &[efi], &boot).unwrap();
        write_in_dir(&img, 0, &[efi, boot], b"BOOTX64 EFI", &[0x5a; 1024], None).unwrap();
        // Raw allocation deliberately leaves FSInfo stale; only this
        // advisory metadata is refreshed, then fsck checks all structures.
        refresh_offline_fsinfo(&img).unwrap();
        let check = Command::new("fsck.fat").arg("-n").arg(&img).output().unwrap();
        assert!(check.status.success(), "{} {}", String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr));
        let mut f = OpenOptions::new().read(true).write(true).open(&img).unwrap();
        let vol = read_vol(&mut f, 0).unwrap();
        let fat = load_fat(&mut f, &vol).unwrap();
        let efi_cluster = resolve_dir_cluster(&mut f, &vol, &fat, &[efi]).unwrap().unwrap();
        let boot_cluster = resolve_dir_cluster(&mut f, &vol, &fat, &[efi, boot]).unwrap().unwrap();
        for (cluster, parent) in [(efi_cluster, 0), (boot_cluster, efi_cluster)] {
            let mut sec = [0u8; 512];
            read_at(&mut f, cluster_off(&vol, cluster), &mut sec).unwrap();
            assert_eq!(&sec[32..43], b"..         ");
            let hi = u16::from_le_bytes(sec[52..54].try_into().unwrap()) as u32;
            let lo = u16::from_le_bytes(sec[58..60].try_into().unwrap()) as u32;
            assert_eq!((hi << 16) | lo, parent);
        }
        // A disagreement in mirrored FATs must never be silently repaired
        // by the FSInfo helper.
        let mirror = vol.base + (vol.reserved + vol.spf) * vol.bps;
        let mut sec = [0u8; 512];
        read_at(&mut f, mirror, &mut sec).unwrap();
        sec[8] ^= 1;
        write_at(&mut f, mirror, &sec).unwrap();
        f.sync_all().unwrap();
        drop(f);
        assert!(refresh_offline_fsinfo(&img).unwrap_err().contains("mirrors disagree"));
    }

    #[test]
    fn copy_fat_partition_uefi_a_standalone() {
        let uefi = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/soso-uefi.img");
        if !uefi.exists() {
            eprintln!("copy_fat_partition: sin soso-uefi.img, omito");
            return;
        }
        let mkfs = ["mkfs.vfat", "/usr/sbin/mkfs.vfat"]
            .into_iter()
            .find(|p| Command::new(p).arg("-V").output().is_ok());
        let Some(mkfs) = mkfs else {
            eprintln!("copy_fat_partition: sin mkfs.vfat, omito");
            return;
        };
        let dst = std::env::temp_dir().join(format!("soso-esp-copy-{}", std::process::id()));
        {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&dst)
                .unwrap();
            f.set_len(192 * 1024 * 1024).unwrap();
        }
        assert!(Command::new(mkfs)
            .args(["-F", "32", "-n", "KERNEL"])
            .arg(&dst)
            .status()
            .unwrap()
            .success());
        copy_fat_partition(&uefi, 34, &dst, 0).expect("copy ESP uefi");
        find_root_kernel_name(&dst, 0).expect("kernel en dest");
        ensure_kernel_lfn(&dst, 0).expect("LFN kernel-x86_64");
        let ents = list_dir_entries(&dst, 0, &[]).unwrap();
        assert!(
            ents.iter()
                .any(|e| e.lfn.as_deref() == Some("kernel-x86_64")),
            "copy_fat_partition debe dejar LFN kernel-x86_64, no solo KERNEL~1"
        );
        let _ = std::fs::remove_file(&dst);
    }

    #[test]
    fn grow_root_file_relocate_contiguous() {
        let mkfs = ["mkfs.vfat", "/usr/sbin/mkfs.vfat"]
            .into_iter()
            .find(|p| Command::new(p).arg("-V").output().is_ok());
        let Some(mkfs) = mkfs else {
            eprintln!("grow_root_file: sin mkfs.vfat, omito");
            return;
        };
        let path = std::env::temp_dir().join(format!("soso-fat-grow-{}", std::process::id()));
        {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(8 * 1024 * 1024).unwrap();
        }
        let st = Command::new(mkfs)
            .args(["-F", "32"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(st.success());
        let mut small = vec![0x7f, b'E', b'L', b'F'];
        small.resize(4096, 0x11);
        write_root_file(&path, 0, b"KERNEL~1", b"   ", &small).unwrap();
        grow_root_file(&path, 0, &KERNEL_8_3, 256 * 1024).unwrap();
        let got = read_root_file(&path, 0, &KERNEL_8_3).unwrap();
        assert_eq!(got.len(), 256 * 1024);
        assert_eq!(&got[..4], b"\x7fELF");
        assert_eq!(got[4], 0x11);
        assert!(got[4096..].iter().all(|&b| b == 0));

        write_root_file_fill(&path, 0, b"SOSOKRN ", b"BIN", 128 * 1024, b'\n').unwrap();
        let slot = read_root_file(&path, 0, b"SOSOKRN BIN").unwrap();
        assert_eq!(slot.len(), 128 * 1024);
        assert!(slot.iter().all(|&b| b == b'\n'));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_root_file_amplia_raiz_fat32() {
        let mkfs = ["mkfs.vfat", "/usr/sbin/mkfs.vfat"]
            .into_iter()
            .find(|p| Command::new(p).arg("-V").output().is_ok());
        let Some(mkfs) = mkfs else {
            eprintln!("write_root_file_amplia_raiz_fat32: sin mkfs.vfat, omito");
            return;
        };
        let path = std::env::temp_dir().join(format!("soso-fat-root-{}", std::process::id()));
        {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(8 * 1024 * 1024).unwrap();
        }
        assert!(Command::new(mkfs)
            .args(["-F", "32"])
            .arg(&path)
            .status()
            .unwrap()
            .success());
        let mut name = *b"F000    ";
        for i in 0..200u32 {
            let digits = format!("{i:03}");
            name[1..4].copy_from_slice(digits.as_bytes());
            write_root_file(&path, 0, &name, b"DAT", b"x").unwrap();
        }
        let mut sosohash = b"version=test\n".to_vec();
        sosohash.resize(4096, b'\n');
        write_root_file(&path, 0, b"SOSOHASH", b"TXT", &sosohash).unwrap();
        let got = read_root_file(&path, 0, b"SOSOHASHTXT").unwrap();
        assert_eq!(&got[..12], b"version=test");
        assert_eq!(got.len(), 4096);
        let _ = std::fs::remove_file(&path);
    }

    fn sectores_raiz(f: &mut std::fs::File) -> Result<Vec<u64>, String> {
        let vol = read_vol(f, 0)?;
        let mut fat = vec![0u8; (vol.spf * vol.bps) as usize];
        read_at(f, vol.base + vol.reserved * vol.bps, &mut fat)?;
        Ok(dir_sector_offsets(&vol, &fat, root_start_cluster(&vol)))
    }

    /// Entradas LFN vivas en la raíz (attr 0x0F y no borradas), cuenten o no
    /// con la entrada corta que les toca.
    fn contar_lfn_vivas(f: &mut std::fs::File) -> Result<usize, String> {
        let offsets = sectores_raiz(f)?;
        let mut n = 0usize;
        for off in offsets {
            let mut sec = [0u8; 512];
            read_at(f, off, &mut sec)?;
            for i in 0..16 {
                let e = &sec[i * 32..i * 32 + 32];
                if e[0] == 0x00 {
                    return Ok(n);
                }
                if e[0] != 0xE5 && e[11] == 0x0F {
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    #[test]
    fn reescribir_el_lfn_reclama_la_entrada_huerfana() {
        // Estado real del stick (HP, 2026-11-15): delante de `KERNEL~1` hay
        // una LFN viva cuyo checksum ya no casa, así que nadie se la lleva.
        // Se contaba como ocupada y la raíz acabó sin hueco para SOSOKRN.MET.
        let mkfs = ["mkfs.vfat", "/usr/sbin/mkfs.vfat"]
            .into_iter()
            .find(|p| Command::new(p).arg("-V").output().is_ok());
        let Some(mkfs) = mkfs else {
            eprintln!("reescribir_el_lfn: sin mkfs.vfat, omito");
            return;
        };
        let path = std::env::temp_dir().join(format!("soso-fat-huerfana-{}", std::process::id()));
        {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(8 * 1024 * 1024).unwrap();
        }
        assert!(Command::new(mkfs)
            .args(["-F", "32"])
            .arg(&path)
            .status()
            .unwrap()
            .success());

        let mut small = vec![0x7f, b'E', b'L', b'F'];
        small.resize(4096, 0xAA);
        write_root_file(&path, 0, b"KERNEL~1", b"   ", &small).unwrap();
        ensure_kernel_lfn(&path, 0).unwrap();

        // Estropear el checksum de la LFN: pasa a ser huérfana.
        {
            let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
            let offsets = sectores_raiz(&mut f).unwrap();
            let mut sitio = None;
            'busca: for (si, &off) in offsets.iter().enumerate() {
                let mut sec = [0u8; 512];
                read_at(&mut f, off, &mut sec).unwrap();
                for i in 0..16 {
                    let e = &sec[i * 32..i * 32 + 32];
                    if e[0] == 0x00 {
                        break 'busca;
                    }
                    if e[0] != 0xE5 && &e[0..11] == KERNEL_8_3 {
                        sitio = Some(if i > 0 { (si, i - 1) } else { (si - 1, 15) });
                        break 'busca;
                    }
                }
            }
            let (si, i) = sitio.expect("no se encontró KERNEL~1");
            let mut sec = [0u8; 512];
            read_at(&mut f, offsets[si], &mut sec).unwrap();
            let eo = i * 32;
            assert_eq!(sec[eo + 11], 0x0F, "la entrada anterior debería ser la LFN");
            sec[eo + 13] ^= 0xFF;
            write_at(&mut f, offsets[si], &sec).unwrap();
            assert_eq!(contar_lfn_vivas(&mut f).unwrap(), 1);
        }

        // Con el checksum roto, el fichero parece no tener nombre largo.
        let antes = list_dir_entries(&path, 0, &[]).unwrap();
        assert!(
            antes.iter().any(|e| e.name11 == KERNEL_8_3 && e.lfn.is_none()),
            "la LFN huérfana debe quedar descolgada"
        );

        ensure_kernel_lfn(&path, 0).unwrap();

        let mut f = OpenOptions::new().read(true).open(&path).unwrap();
        assert_eq!(
            contar_lfn_vivas(&mut f).unwrap(),
            1,
            "la LFN huérfana sigue ocupando un hueco de la raíz"
        );
        let despues = list_dir_entries(&path, 0, &[]).unwrap();
        assert!(despues
            .iter()
            .any(|e| e.name11 == KERNEL_8_3 && e.lfn.as_deref() == Some(KERNEL_LFN)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ensure_kernel_lfn_on_8_3_only() {
        let mkfs = ["mkfs.vfat", "/usr/sbin/mkfs.vfat"]
            .into_iter()
            .find(|p| Command::new(p).arg("-V").output().is_ok());
        let Some(mkfs) = mkfs else {
            eprintln!("ensure_kernel_lfn: sin mkfs.vfat, omito");
            return;
        };
        let path = std::env::temp_dir().join(format!("soso-fat-lfn-{}", std::process::id()));
        {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(8 * 1024 * 1024).unwrap();
        }
        assert!(Command::new(mkfs)
            .args(["-F", "32"])
            .arg(&path)
            .status()
            .unwrap()
            .success());
        let mut small = vec![0x7f, b'E', b'L', b'F'];
        small.resize(4096, 0xAA);
        write_root_file(&path, 0, b"KERNEL~1", b"   ", &small).unwrap();
        let before = list_dir_entries(&path, 0, &[]).unwrap();
        assert!(
            before.iter().any(|e| e.name11 == KERNEL_8_3 && e.lfn.is_none()),
            "write_root_file no debe crear LFN"
        );
        ensure_kernel_lfn(&path, 0).unwrap();
        let after = list_dir_entries(&path, 0, &[]).unwrap();
        assert!(
            after
                .iter()
                .any(|e| e.name11 == KERNEL_8_3 && e.lfn.as_deref() == Some("kernel-x86_64")),
            "ensure_kernel_lfn debe dejar LFN kernel-x86_64"
        );
        let got = read_root_file(&path, 0, &KERNEL_8_3).unwrap();
        assert_eq!(&got[..4], b"\x7fELF");
        let _ = std::fs::remove_file(&path);
    }
}
