//! Diagnóstico offline de GPT y ESP, sin ninguna operación de escritura.
#![no_std]
#![no_main]
extern crate alloc;
use alloc::{string::String, vec};
use espfat_core::{FatError, Sectores, Volumen};
use libsoso::{println, sys};
libsoso::entry!(main);

struct Disco { id: u32, base: u64 }
impl Sectores for Disco {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
        if sys::disk_read(self.id, self.base.checked_add(lba).ok_or(FatError::Io)?, buf) == buf.len() as i64 { Ok(()) } else { Err(FatError::Io) }
    }
    fn escribir(&mut self, _: u64, _: &[u8]) -> Result<(), FatError> { Err(FatError::Io) }
}

fn main(args: &[String]) -> u8 {
    let Some(id) = args.first().and_then(|s| s.parse::<u32>().ok()) else { println!("uso: soso-diagnostico-v12 <id>"); return 2; };
    let mut sec = [0u8; 512];
    if sys::disk_read(id, 1, &mut sec) != 512 { println!("no se puede leer GPT del disco {id}"); return 1; }
    let Ok(h) = gptdisk::Header::parse(&sec) else { println!("GPT inválida"); return 1; };
    if h.entries_sectors() > 256 { println!("GPT demasiado grande"); return 1; }
    let mut entries = vec![0u8; h.entries_sectors() as usize * 512];
    if sys::disk_read(id, h.entries_lba, &mut entries) != entries.len() as i64 { println!("no se puede leer tabla GPT"); return 1; }
    let esp_type = gptdisk::Guid::parse("C12A7328-F81F-11D2-BA4B-00A0C93EC93B").unwrap();
    let mut esp = None;
    for i in 0..h.num_entries as usize {
        let Some(e) = gptdisk::entry(&entries, &h, i) else { continue };
        if !gptdisk::entry_used(e) { continue; }
        let first = gptdisk::entry_first_lba(e); let last = gptdisk::entry_last_lba(e);
        if last < first { println!("partición {} inválida", i + 1); return 1; }
        let mut b = [0u8; 512];
        let read = sys::disk_read(id, first, &mut b);
        println!("p{} lba={}..{} lectura={} firma={:02x?}", i+1, first, last, read, &b[..8]);
        if esp.is_none() && gptdisk::entry_type(e) == esp_type { esp = Some((first, last-first+1)); }
    }
    let Some((base, sectors)) = esp else { println!("ESP no encontrada"); return 1; };
    if args.get(1).map(|s| s.as_str()) == Some("--copiar-esp") {
        let fd = sys::open("/tmp/rog-esp-diagnostico.img", libsoso::abi::O_WRONLY | libsoso::abi::O_CREAT | libsoso::abi::O_TRUNC);
        if fd < 0 { println!("no se puede crear copia temporal: {fd}"); return 1; }
        let mut buf = vec![0u8; 128 * 1024]; let mut offset = 0u64;
        while offset < sectors {
            let count = core::cmp::min(sectors - offset, (buf.len() / 512) as u64) as usize * 512;
            if sys::disk_read(id, base + offset, &mut buf[..count]) != count as i64 || sys::write_all(fd as u64, &buf[..count]).is_err() {
                println!("error copiando ESP en sector {offset}"); sys::close(fd as u64); return 1;
            }
            offset += (count / 512) as u64;
        }
        let result = sys::close(fd as u64);
        println!("ESP copiada: {sectors} sectores, close={result}"); return if result < 0 {1} else {0};
    }
    let mut bpb = [0u8; 512];
    if sys::disk_read(id, base, &mut bpb) != 512 { println!("error leyendo BPB"); return 1; }
    let reserved = u16::from_le_bytes([bpb[14], bpb[15]]) as u64;
    let fats = bpb[16];
    let fat_sectors = u32::from_le_bytes([bpb[36], bpb[37], bpb[38], bpb[39]]) as u64;
    println!("BPB: reservados={reserved}, FATs={fats}, sectores por FAT={fat_sectors}, sectores por cluster={}", bpb[13]);
    let data_start = reserved + u64::from(fats) * fat_sectors;
    let mut cluster = u32::from_le_bytes([bpb[44],bpb[45],bpb[46],bpb[47]]);
    for _ in 0..32 {
        if cluster < 2 || cluster >= 0x0ffffff8 { break; }
        let lba = data_start + (u64::from(cluster) - 2) * u64::from(bpb[13]);
        let mut dir = [0u8; 512];
        if sys::disk_read(id, base + lba, &mut dir) != 512 { println!("error leyendo directorio cluster {cluster}"); break; }
        println!("directorio raíz cluster {cluster}");
        if args.iter().any(|a| a == "--hex") {
            for (i, row) in dir.chunks_exact(16).enumerate() {
                println!("datos {:03x}: {:02x?}", i * 16, row);
            }
        }
        for ent in dir.chunks_exact(32) {
            if ent[0] == 0 { break; }
            if ent[0] == 0xe5 || ent[11] & 15 == 15 || ent[11] & 8 != 0 { continue; }
            let first = u32::from(u16::from_le_bytes([ent[26],ent[27]])) | (u32::from(u16::from_le_bytes([ent[20],ent[21]])) << 16);
            println!("  {} attr={:02x} cluster={first}", core::str::from_utf8(&ent[..11]).unwrap_or("?"), ent[11]);
        }
        let mut fat = [0u8; 512]; let at = u64::from(cluster) * 4;
        if sys::disk_read(id, base + reserved + at / 512, &mut fat) != 512 { break; }
        let p = (at % 512) as usize;
        cluster = u32::from_le_bytes([fat[p],fat[p+1],fat[p+2],fat[p+3]]) & 0x0fffffff;
    }
    if fats == 2 && fat_sectors > 0 && fat_sectors <= sectors / 2 {
        let mut a = [0u8; 512]; let mut b = [0u8; 512]; let mut differences = 0u64;
        for i in 0..fat_sectors {
            if sys::disk_read(id, base + reserved + i, &mut a) != 512 || sys::disk_read(id, base + reserved + fat_sectors + i, &mut b) != 512 { println!("error leyendo FAT en sector {i}"); return 1; }
            for j in 0..128 {
                let at = j * 4;
                let va = u32::from_le_bytes([a[at],a[at+1],a[at+2],a[at+3]]) & 0x0fffffff;
                let vb = u32::from_le_bytes([b[at],b[at+1],b[at+2],b[at+3]]) & 0x0fffffff;
                if va != vb { differences += 1; if differences <= 8 { println!("FAT distinta cluster {}: {:08x} / {:08x}", i*128+j as u64, va, vb); } }
            }
        }
        println!("diferencias entre FAT: {differences}");
    }
    let dev = Disco { id, base };
    let mut vol = match Volumen::abrir(dev) { Ok(v) => v, Err(e) => { println!("ESP inválida: {e:?}"); return 1; } };
    for (name, ext) in [(b"SOSOTXN ", b"BIN"), (b"SOSOUPD ", b"TXT"), (b"SOSOKRN ", b"MET")] {
        match vol.localizar_cualquiera(name, ext) {
            Ok(slot) => {
                println!("{}.{}, tamaño={} cluster={} lba={}", core::str::from_utf8(name).unwrap_or("?"), core::str::from_utf8(ext).unwrap_or("?"), slot.size, slot.cluster, slot.data_lba);
                println!("certificación: {:?}", vol.certificar_exclusivo(name, ext, slot.size as usize, sectors));
            }
            Err(e) => println!("{}: {e:?}", core::str::from_utf8(name).unwrap_or("?")),
        }
    }
    0
}
