//! Discos virtio-blk sobre PCI (ECAM de q35). v1: blk0=sosofs, blk1=sosomfs.

use crate::drivers::virtio_hal::HalImpl;
use crate::klogln;
use alloc::vec::Vec;
use spin::Once;
use crate::arch::percpu::{TrackedMutex, LOCK_BLK0, LOCK_BLK1, io_begin, io_end};
use virtio_drivers::device::blk::{SECTOR_SIZE, VirtIOBlk};
use virtio_drivers::transport::DeviceType;
use virtio_drivers::transport::pci::bus::{Cam, Command, MmioCam, PciRoot};
use virtio_drivers::transport::pci::{PciTransport, virtio_device_type};

type BlkDev = VirtIOBlk<HalImpl, PciTransport>;

pub static BLK0: Once<TrackedMutex<BlkDev>> = Once::new();
pub static BLK1: Once<TrackedMutex<BlkDev>> = Once::new();

pub fn init() {
    let Some((ecam_base, ecam_size)) = crate::drivers::pci::ecam_mmio() else {
        klogln!("virtio-blk: ECAM unavailable; legacy physical PCI not supported by this transport");
        return;
    };
    crate::mm::ensure_mmio_mapped(ecam_base, ecam_size);
    let ecam_ptr = crate::mm::phys_to_virt(ecam_base).as_mut_ptr();
    let mut root = PciRoot::new(unsafe { MmioCam::new(ecam_ptr, Cam::Ecam) });

    let ecam = crate::drivers::pci::ecam();
    let mut dispositivos = Vec::new();
    for bus in ecam.bus_start..=ecam.bus_end {
        dispositivos.extend(root.enumerate_bus(bus));
    }
    let mut slot = 0u32;
    for (df, info) in dispositivos {
        if virtio_device_type(&info) != Some(DeviceType::Block) {
            continue;
        }
        klogln!("pci: virtio-blk[{slot}] en {df} ({info})");
        root.set_command(
            df,
            Command::IO_SPACE | Command::MEMORY_SPACE | Command::BUS_MASTER,
        );
        let transport = PciTransport::new::<HalImpl, _>(&mut root, df)
            .expect("fallo creando el transporte virtio PCI");
        let blk = VirtIOBlk::new(transport).expect("fallo inicializando virtio-blk");
        klogln!(
            "blk[{slot}]: {} sectores ({} MiB)",
            blk.capacity(),
            blk.capacity() * SECTOR_SIZE as u64 / (1024 * 1024)
        );
        if slot == 0 {
            BLK0.call_once(|| TrackedMutex::new(blk, LOCK_BLK0));
        } else if slot == 1 {
            BLK1.call_once(|| TrackedMutex::new(blk, LOCK_BLK1));
        } else {
            klogln!("blk: disco extra ignorado (slot {slot})");
        }
        slot += 1;
    }
    if BLK0.get().is_none() {
        klogln!("blk: no se encontró ningún virtio-blk en el bus PCI 0");
    }
}

fn device(slot: u32) -> Result<&'static TrackedMutex<BlkDev>, &'static str> {
    match slot {
        0 => BLK0.get().ok_or("no hay disco 0"),
        1 => BLK1.get().ok_or("no hay disco 1"),
        _ => Err("slot inválido"),
    }
}

// One common path for rootfs, models and live-disk access. Record progress
// only after acquiring the device lock; never free DMA on a software timeout.
pub fn read_blocks_slot(slot: u32, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
    if buf.is_empty() || buf.len() % SECTOR_SIZE != 0 {
        return Err("longitud no alineada a sector");
    }
    let mut blk = device(slot)?.lock();
    io_begin(slot, 1, sector, buf.len());
    let result = blk.read_blocks(sector as usize, buf).map_err(|_| "error de lectura");
    io_end(slot, result.is_ok());
    result
}

pub fn write_blocks_slot(slot: u32, sector: u64, buf: &[u8]) -> Result<(), &'static str> {
    if buf.is_empty() || buf.len() % SECTOR_SIZE != 0 {
        return Err("longitud no alineada a sector");
    }
    let mut blk = device(slot)?.lock();
    io_begin(slot, 2, sector, buf.len());
    let result = blk.write_blocks(sector as usize, buf).map_err(|_| "error de escritura");
    io_end(slot, result.is_ok());
    result
}

fn read_sector_slot(slot: u32, sector: u64, buf: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    read_blocks_slot(slot, sector, buf)
}

fn write_sector_slot(slot: u32, sector: u64, buf: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    write_sector_slot_nosync(slot, sector, buf)?;
    flush_slot(slot)
}

fn write_sector_slot_nosync(slot: u32, sector: u64, buf: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    write_blocks_slot(slot, sector, buf)
}

pub fn flush_slot(slot: u32) -> Result<(), &'static str> {
    let mut blk = device(slot)?.lock();
    io_begin(slot, 3, 0, 0);
    let result = blk.flush().map_err(|_| "error de flush");
    io_end(slot, result.is_ok());
    result
}

pub fn read_sector(sector: u64, buf: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    read_sector_slot(0, sector, buf)
}

/// `buf.len()/512` sectores consecutivos en una sola cadena de descriptores.
/// El camino live (partición GPT sobre virtio-blk 0) lo necesita para no partir
/// cada bloque de 4 KiB en ocho peticiones.
pub fn read_sectors(sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
    read_blocks_slot(0, sector, buf)
}

pub fn write_sector(sector: u64, buf: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    write_sector_slot(0, sector, buf)
}

/// Escritura sin flush (slides GPT: el caller hace `flush` al terminar).
pub fn write_sector_nosync(sector: u64, buf: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    write_sector_slot_nosync(0, sector, buf)
}

pub fn flush() -> Result<(), &'static str> {
    flush_slot(0)
}

#[allow(dead_code)]
pub fn read_sector1(sector: u64, buf: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    read_sector_slot(1, sector, buf)
}

pub fn capacity_sectors() -> Option<u64> {
    BLK0.get().map(|b| b.lock().capacity())
}

pub fn capacity_sectors1() -> Option<u64> {
    BLK1.get().map(|b| b.lock().capacity())
}
