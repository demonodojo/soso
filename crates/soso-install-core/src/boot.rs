//! The boot partition: loader, kernel and the files the kernel updates in place.
use crate::device::Fat;
use crate::{CHUNK, Disk, Failure, Layout, Personal, Source};
use alloc::vec;
use alloc::vec::Vec;
use espfat_core::{FatError, Sectores, Volumen};
use gptdisk::Guid;
use soso_update_core as upd;
use upd::txn::bootrec::BootLayout;

pub const KERNEL_LONG: &str = "kernel-x86_64";
pub const KERNEL_SHORT: &[u8; 11] = b"KERNEL~1   ";
const DIR: [[u8; 8]; 2] = [*b"EFI     ", *b"BOOT    "];
const BLOCK: usize = 4096;

/// A file as it must read back.
pub(crate) struct Written {
    lba: u64,
    size: u32,
    crc: u32,
}

fn halves(name: &[u8; 11]) -> ([u8; 8], [u8; 3]) {
    let mut n = [0; 8];
    let mut e = [0; 3];
    n.copy_from_slice(&name[..8]);
    e.copy_from_slice(&name[8..]);
    (n, e)
}

/// Sum of a file given in pieces. Every piece but the last is made of whole
/// sectors, so chaining the CRC of each sector does not depend on the cuts.
#[derive(Default)]
struct Sum(u32);

impl Sum {
    fn add(&mut self, data: &[u8]) {
        for sector in data.chunks(crate::SECTOR) {
            self.0 = self.0.rotate_left(5) ^ sosofs::crc32c(sector);
        }
    }
}

pub(crate) fn write<S: Disk, T: Disk>(
    live: &mut S,
    from: &Source,
    disk: &mut T,
    layout: &Layout,
    own: &Personal,
    guid: &Guid,
    serial: u32,
) -> Result<Vec<Written>, Failure> {
    const FAILED: Failure = "no pude escribir la partición de arranque";
    let mut src = Volumen::abrir(Fat { disk: live, part: from.esp })
        .map_err(|_| "no puedo leer la partición de arranque del live")?;
    let part = layout.esp;
    let mut vol = Volumen::formatear(Fat { disk, part }, part.sectors() as u32, part.first as u32, serial)
        .map_err(|_| "no pude formatear la partición de arranque")?;
    let mut buf = vec![0u8; CHUNK];
    let mut done = Vec::new();
    let root = vol.raiz();

    let mode = upd::ModeRecord::nuevo(upd::BootMode::Installed, &own.date, &alloc::format!("{guid}"), 1);
    let record = mode.format().map_err(|_| FAILED)?;
    let mut identity = vec![b'\n'; upd::UPD_MODE_SIZE];
    identity[mode.ranura() * upd::SLOT_SIZE..][..record.len()].copy_from_slice(&record);
    let mut wifi = vec![b'\n'; BLOCK];
    if own.wifi.len() >= wifi.len() {
        return Err(FAILED);
    }
    wifi[..own.wifi.len()].copy_from_slice(own.wifi.as_bytes());
    // Which build this is. Informative: a live without it installs all the same.
    let mut build = vec![b'\n'; BLOCK];
    let _ = src.leer_en(&[], b"SOSOHASH", b"TXT", &mut buf, &mut |at, data| {
        if let Some(out) = build.get_mut(at as usize..at as usize + data.len()) {
            out.copy_from_slice(data);
        }
        Ok(())
    });

    // Slots found by position and rewritten in place: exact sizes, contiguous.
    // Blank means "nothing pending"; a blank decision record, "closed on the
    // installed version".
    let blank = |n: usize| vec![b'\n'; n];
    let small: [(&[u8; 11], Vec<u8>); 9] = [
        (b"SOSOMODETXT", identity),
        (b"SOSOWIFITXT", wifi),
        (b"SOSOHASHTXT", build),
        (b"SOSORES TXT", blank(BLOCK)),
        (b"SOSODRV TXT", blank(16 * 1024)),
        (b"SOSOUPD TXT", blank(upd::UPD_MAILBOX_SIZE)),
        (b"SOSOKRN MET", blank(upd::kernel_meta::KERNEL_META_SIZE)),
        (b"SOSONXT MET", blank(upd::txn::kernel_pair::IMAGE_SIZE)),
        (b"SOSOTXN BIN", vec![0; BootLayout::Native.size()]),
    ];
    for (name, data) in &small {
        let slot = vol.crear(root, name, None, data.len() as u32).map_err(|_| FAILED)?;
        let mut sum = Sum::default();
        sum.add(data);
        let mut padded = data.clone();
        padded.resize(data.len().next_multiple_of(crate::SECTOR), 0);
        for (i, piece) in padded.chunks(CHUNK).enumerate() {
            vol.dispositivo().escribir(slot.data_lba + (i * CHUNK / crate::SECTOR) as u64, piece).map_err(|_| FAILED)?;
        }
        done.push(Written { lba: slot.data_lba, size: slot.size, crc: sum.0 });
    }
    for name in [b"SOSOKRN BIN", b"SOSONXT BIN"] {
        let size = upd::UPD_KERNEL_SLOT_SIZE;
        let slot = vol.crear(root, name, None, size as u32).map_err(|_| FAILED)?;
        buf.fill(0);
        for i in 0..(size / CHUNK) as u64 {
            vol.dispositivo().escribir(slot.data_lba + i * (CHUNK / crate::SECTOR) as u64, &buf).map_err(|_| FAILED)?;
        }
    }

    let efi = vol.crear_directorio(root, b"EFI        ").map_err(|_| FAILED)?;
    let boot = vol.crear_directorio(efi, b"BOOT       ").map_err(|_| FAILED)?;
    // The file the firmware looks for goes last: before it, nothing starts.
    let files: [(&[[u8; 8]], &[u8; 11], Option<&str>, u32, Failure); 3] = [
        (&[], KERNEL_SHORT, Some(KERNEL_LONG), root, "el live no trae el kernel"),
        (&DIR, b"BOOTSOSOEFI", None, boot, "el live no trae el cargador del kernel"),
        (&DIR, b"BOOTX64 EFI", None, boot, "el live no trae el cargador de arranque"),
    ];
    for (dir, name, long, into, missing) in files {
        let (n, e) = halves(name);
        let size = src.tamano_en(dir, &n, &e).map_err(|_| missing)?;
        if size == 0 || size as usize > upd::UPD_KERNEL_SLOT_SIZE {
            return Err(missing);
        }
        let slot = vol.crear(into, name, long, size).map_err(|_| FAILED)?;
        let mut sum = Sum::default();
        let mut tail = Vec::new();
        src.leer_en(dir, &n, &e, &mut buf, &mut |at, data| {
            sum.add(data);
            let lba = slot.data_lba + at as u64 / crate::SECTOR as u64;
            if data.len() % crate::SECTOR == 0 {
                return vol.dispositivo().escribir(lba, data);
            }
            tail.clear();
            tail.extend_from_slice(data);
            tail.resize(data.len().next_multiple_of(crate::SECTOR), 0);
            vol.dispositivo().escribir(lba, &tail)
        })
        .map_err(|_| "no pude copiar el arranque del live")?;
        done.push(Written { lba: slot.data_lba, size, crc: sum.0 });
    }
    vol.dispositivo().vaciar().map_err(|_| FAILED)?;
    Ok(done)
}

pub(crate) fn verify<T: Disk>(disk: &mut T, layout: &Layout, files: &[Written]) -> Result<(), Failure> {
    const WRONG: Failure = "la partición de arranque no se lee como se escribió";
    let part = layout.esp;
    let mut vol = Volumen::abrir(Fat { disk, part }).map_err(|_| WRONG)?;
    // What the kernel certifies before it dares to write an update.
    let slots: [(&[u8; 11], usize); 6] = [
        (b"SOSOTXN BIN", BootLayout::Native.size()),
        (b"SOSOUPD TXT", upd::UPD_MAILBOX_SIZE),
        (b"SOSOKRN MET", upd::kernel_meta::KERNEL_META_SIZE),
        (b"SOSOKRN BIN", upd::UPD_KERNEL_SLOT_SIZE),
        (b"SOSONXT MET", upd::txn::kernel_pair::IMAGE_SIZE),
        (b"SOSONXT BIN", upd::UPD_KERNEL_SLOT_SIZE),
    ];
    for (name, size) in slots {
        let (n, e) = halves(name);
        vol.certificar_exclusivo(&n, &e, size, part.sectors()).map_err(|_| WRONG)?;
    }
    let mut buf = vec![0u8; CHUNK];
    for f in files {
        let mut sum = Sum::default();
        let mut at = 0usize;
        while at < f.size as usize {
            let n = (f.size as usize - at).min(CHUNK);
            let padded = &mut buf[..n.next_multiple_of(crate::SECTOR)];
            vol.dispositivo().leer(f.lba + (at / crate::SECTOR) as u64, padded).map_err(|_: FatError| WRONG)?;
            sum.add(&padded[..n]);
            at += n;
        }
        if sum.0 != f.crc {
            return Err(WRONG);
        }
    }
    Ok(())
}
