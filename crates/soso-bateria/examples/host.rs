//! Prueba de `soso-bateria` en el host con las tablas de una máquina de verdad.
//!
//!     cargo run -p soso-bateria --example host --features std -- DIR
//!
//! `DIR` tiene `DSDT`, `SSDT*` (copiados de `/sys/firmware/acpi/tables/`) y
//! `ec.bin`, los 256 bytes del EC (`/sys/kernel/debug/ec/ec0/io`, módulo
//! `ec_sys`). El EC es una foto: lo que el AML escriba se guarda en ella y se
//! anota. La memoria física y los puertos no existen aquí: leen 0 y se anotan,
//! para ver de qué más depende `_BST` en esa placa.

use acpi::aml::op_region::{OpRegion, RegionHandler};
use acpi::aml::AmlError;
use acpi::{Handle, Handler, PciAddress, PhysicalMapping};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Clone)]
struct Host;

macro_rules! leer0 {
    ($($f:ident($t:ty) -> $r:ty;)*) => {$(
        fn $f(&self, a: $t) -> $r { eprintln!("  (sin hardware) {} {:#x}", stringify!($f), a); 0 }
    )*};
}
macro_rules! escribir0 {
    ($($f:ident($t:ty, $v:ty);)*) => {$(
        fn $f(&self, a: $t, v: $v) { eprintln!("  (sin hardware) {} {:#x} = {:#x}", stringify!($f), a, v); }
    )*};
}

impl Handler for Host {
    unsafe fn map_physical_region<T>(&self, _p: usize, _s: usize) -> PhysicalMapping<Self, T> {
        panic!("map_physical_region en el host")
    }
    fn unmap_physical_region<T>(_r: &PhysicalMapping<Self, T>) {}
    leer0! {
        read_u8(usize) -> u8; read_u16(usize) -> u16; read_u32(usize) -> u32; read_u64(usize) -> u64;
        read_io_u8(u16) -> u8; read_io_u16(u16) -> u16; read_io_u32(u16) -> u32;
    }
    escribir0! {
        write_u8(usize, u8); write_u16(usize, u16); write_u32(usize, u32); write_u64(usize, u64);
        write_io_u8(u16, u8); write_io_u16(u16, u16); write_io_u32(u16, u32);
    }
    fn read_pci_u8(&self, _a: PciAddress, _o: u16) -> u8 { 0xff }
    fn read_pci_u16(&self, _a: PciAddress, _o: u16) -> u16 { 0xffff }
    fn read_pci_u32(&self, _a: PciAddress, _o: u16) -> u32 { 0xffff_ffff }
    fn write_pci_u8(&self, _a: PciAddress, _o: u16, _v: u8) {}
    fn write_pci_u16(&self, _a: PciAddress, _o: u16, _v: u16) {}
    fn write_pci_u32(&self, _a: PciAddress, _o: u16, _v: u32) {}
    fn nanos_since_boot(&self) -> u64 { 0 }
    fn stall(&self, _us: u64) {}
    fn sleep(&self, _ms: u64) {}
    fn create_mutex(&self) -> Handle { Handle(0) }
    fn acquire(&self, _m: Handle, _t: u16) -> Result<(), AmlError> { Ok(()) }
    fn release(&self, _m: Handle) {}
}

struct Ec(Rc<RefCell<Vec<u8>>>);

impl RegionHandler for Ec {
    fn read(&self, r: &OpRegion, off: u64, len: usize) -> Result<u64, AmlError> {
        let m = self.0.borrow();
        let mut v = 0u64;
        for i in 0..len {
            let a = (r.base + off) as usize + i;
            v |= (*m.get(a).ok_or(AmlError::IndexOutOfBounds)? as u64) << (8 * i);
        }
        Ok(v)
    }
    fn write(&self, r: &OpRegion, off: u64, len: usize, v: u64) -> Result<(), AmlError> {
        let mut m = self.0.borrow_mut();
        for i in 0..len {
            let a = (r.base + off) as usize + i;
            eprintln!("  EC[{:#04x}] = {:#04x}", a, (v >> (8 * i)) as u8);
            *m.get_mut(a).ok_or(AmlError::IndexOutOfBounds)? = (v >> (8 * i)) as u8;
        }
        Ok(())
    }
}

struct Registro;
impl log::Log for Registro {
    fn enabled(&self, m: &log::Metadata) -> bool { m.level() <= log::Level::Warn }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("  [{}] {}", r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

fn main() {
    log::set_logger(&Registro).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    let dir = std::env::args().nth(1).expect("uso: host DIR");
    let mut tablas = Vec::new();
    let mut nombres: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.path()).collect();
    nombres.sort();
    let mut rev = 2;
    for p in &nombres {
        let n = p.file_name().unwrap().to_string_lossy().to_string();
        if n == "DSDT" || n.starts_with("SSDT") {
            let b = std::fs::read(p).unwrap();
            if n == "DSDT" {
                rev = b[8];
                tablas.insert(0, b);
            } else {
                tablas.push(b);
            }
        }
    }
    let cuerpos: Vec<&[u8]> = tablas.iter().map(|t| &t[36..]).collect();
    let ec = std::fs::read(format!("{dir}/ec.bin")).unwrap_or_else(|_| vec![0; 256]);
    let ec = Ec(Rc::new(RefCell::new(ec)));
    let t0 = std::time::Instant::now();
    let mut b = soso_bateria::Baterias::new(Host, rev, &cuerpos).expect("intérprete");
    eprintln!("carga: {:?}", t0.elapsed());
    println!("puertos del EC (_CRS): {:x?}", b.puertos_ec());
    b.conectar_ec(ec);
    let (bat, car) = b.rutas();
    println!("baterías: {bat:?}\ncargadores: {car:?}");
    let t0 = std::time::Instant::now();
    let l = b.leer();
    eprintln!("lectura: {:?}", t0.elapsed());
    println!("{l:#?}");
}
