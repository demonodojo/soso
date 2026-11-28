//! Cuánto cuesta cargar una DSDT grande y clasificar sus dispositivos.
//!
//!     cargo run --release -p soso-bateria --example medir -- 3000

use acpi::aml::AmlError;
use acpi::{Handle, Handler, PciAddress, PhysicalMapping};

#[derive(Clone)]
struct H(std::time::Instant);

impl Handler for H {
    unsafe fn map_physical_region<T>(&self, _p: usize, _s: usize) -> PhysicalMapping<Self, T> { panic!() }
    fn unmap_physical_region<T>(_r: &PhysicalMapping<Self, T>) {}
    fn read_u8(&self, _a: usize) -> u8 { 0 }
    fn read_u16(&self, _a: usize) -> u16 { 0 }
    fn read_u32(&self, _a: usize) -> u32 { 0 }
    fn read_u64(&self, _a: usize) -> u64 { 0 }
    fn write_u8(&self, _a: usize, _v: u8) {}
    fn write_u16(&self, _a: usize, _v: u16) {}
    fn write_u32(&self, _a: usize, _v: u32) {}
    fn write_u64(&self, _a: usize, _v: u64) {}
    fn read_io_u8(&self, _p: u16) -> u8 { 0 }
    fn read_io_u16(&self, _p: u16) -> u16 { 0 }
    fn read_io_u32(&self, _p: u16) -> u32 { 0 }
    fn write_io_u8(&self, _p: u16, _v: u8) {}
    fn write_io_u16(&self, _p: u16, _v: u16) {}
    fn write_io_u32(&self, _p: u16, _v: u32) {}
    fn read_pci_u8(&self, _a: PciAddress, _o: u16) -> u8 { 0 }
    fn read_pci_u16(&self, _a: PciAddress, _o: u16) -> u16 { 0 }
    fn read_pci_u32(&self, _a: PciAddress, _o: u16) -> u32 { 0 }
    fn write_pci_u8(&self, _a: PciAddress, _o: u16, _v: u8) {}
    fn write_pci_u16(&self, _a: PciAddress, _o: u16, _v: u16) {}
    fn write_pci_u32(&self, _a: PciAddress, _o: u16, _v: u32) {}
    fn nanos_since_boot(&self) -> u64 { self.0.elapsed().as_nanos() as u64 }
    fn stall(&self, _us: u64) {}
    fn sleep(&self, _ms: u64) {}
    fn create_mutex(&self) -> Handle { Handle(0) }
    fn acquire(&self, _m: Handle, _t: u16) -> Result<(), AmlError> { Ok(()) }
    fn release(&self, _m: Handle) {}
}

fn main() {
    let n: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(3000);
    let aml = soso_bateria::sintetico::aml_grande(n);
    let mut b = soso_bateria::Baterias::new(H(std::time::Instant::now()), 2, &[&aml]).unwrap();
    println!(
        "{} KiB, {} dispositivos: carga {} ms, clasificación {} ms",
        aml.len() / 1024,
        b.n_dispositivos,
        b.ns_carga / 1_000_000,
        b.ns_dispositivos / 1_000_000
    );
    let t = std::time::Instant::now();
    let l = b.leer();
    println!("lectura {:?}: {:?} {:?}", t.elapsed(), l.porcentaje, b.rutas().0);
}
