//! La SSDT sintética (`soso_bateria::sintetico`) leída con un EC de mentira.

use acpi::aml::op_region::{OpRegion, RegionHandler};
use acpi::aml::AmlError;
use acpi::{Handle, Handler, PciAddress, PhysicalMapping};
use soso_bateria::{sintetico, Baterias, Lectura};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Clone)]
struct SinHw;

impl Handler for SinHw {
    unsafe fn map_physical_region<T>(&self, _p: usize, _s: usize) -> PhysicalMapping<Self, T> {
        panic!()
    }
    fn unmap_physical_region<T>(_r: &PhysicalMapping<Self, T>) {}
    fn read_u8(&self, _a: usize) -> u8 { panic!("memoria") }
    fn read_u16(&self, _a: usize) -> u16 { panic!("memoria") }
    fn read_u32(&self, _a: usize) -> u32 { panic!("memoria") }
    fn read_u64(&self, _a: usize) -> u64 { panic!("memoria") }
    fn write_u8(&self, _a: usize, _v: u8) { panic!("memoria") }
    fn write_u16(&self, _a: usize, _v: u16) { panic!("memoria") }
    fn write_u32(&self, _a: usize, _v: u32) { panic!("memoria") }
    fn write_u64(&self, _a: usize, _v: u64) { panic!("memoria") }
    fn read_io_u8(&self, _p: u16) -> u8 { panic!("io") }
    fn read_io_u16(&self, _p: u16) -> u16 { panic!("io") }
    fn read_io_u32(&self, _p: u16) -> u32 { panic!("io") }
    fn write_io_u8(&self, _p: u16, _v: u8) { panic!("io") }
    fn write_io_u16(&self, _p: u16, _v: u16) { panic!("io") }
    fn write_io_u32(&self, _p: u16, _v: u32) { panic!("io") }
    fn read_pci_u8(&self, _a: PciAddress, _o: u16) -> u8 { panic!("pci") }
    fn read_pci_u16(&self, _a: PciAddress, _o: u16) -> u16 { panic!("pci") }
    fn read_pci_u32(&self, _a: PciAddress, _o: u16) -> u32 { panic!("pci") }
    fn write_pci_u8(&self, _a: PciAddress, _o: u16, _v: u8) { panic!("pci") }
    fn write_pci_u16(&self, _a: PciAddress, _o: u16, _v: u16) { panic!("pci") }
    fn write_pci_u32(&self, _a: PciAddress, _o: u16, _v: u32) { panic!("pci") }
    fn nanos_since_boot(&self) -> u64 { 0 }
    fn stall(&self, _us: u64) {}
    fn sleep(&self, _ms: u64) {}
    fn create_mutex(&self) -> Handle { Handle(0) }
    fn acquire(&self, _m: Handle, _t: u16) -> Result<(), AmlError> { Ok(()) }
    fn release(&self, _m: Handle) {}
}

#[derive(Clone)]
struct Ec(Rc<RefCell<[u8; 256]>>);

impl RegionHandler for Ec {
    fn read(&self, r: &OpRegion, off: u64, len: usize) -> Result<u64, AmlError> {
        let m = self.0.borrow();
        let a = (r.base + off) as usize;
        Ok((0..len).fold(0u64, |v, i| v | (m[a + i] as u64) << (8 * i)))
    }
    fn write(&self, _r: &OpRegion, _off: u64, _len: usize, _v: u64) -> Result<(), AmlError> {
        panic!("la SSDT sintética no escribe en el EC")
    }
}

fn baterias(ec: [u8; 256], con_ec: bool) -> (Baterias<SinHw>, Ec) {
    let e = Ec(Rc::new(RefCell::new(ec)));
    let aml = sintetico::aml();
    let mut b = Baterias::new(SinHw, 2, &[&aml]).unwrap();
    if con_ec {
        b.conectar_ec(e.clone());
    }
    (b, e)
}

#[test]
fn ssdt_cabecera() {
    let t = sintetico::ssdt();
    assert_eq!(&t[0..4], b"SSDT");
    assert_eq!(u32::from_le_bytes(t[4..8].try_into().unwrap()) as usize, t.len());
    assert_eq!(t.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
}

#[test]
fn encuentra_dispositivos() {
    let (b, _) = baterias([0; 256], true);
    let (bat, car) = b.rutas();
    assert_eq!(bat, vec!["\\_SB_.BAT0".to_string()]);
    assert_eq!(car, vec!["\\_SB_.ADP0".to_string()]);
}

#[test]
fn descargando() {
    // 1 = descargando; 1500 mA, 3000 de 4800 mAh, 16 V.
    let (mut b, _) = baterias(sintetico::ec_con(1, 0, 1500, 3000, 16000, 4800, 5600), true);
    let l = b.leer();
    assert_eq!(b.ultimo_error, None);
    assert_eq!(
        l,
        Lectura {
            presente: true,
            en_red: Some(false),
            cargando: false,
            descargando: true,
            critica: false,
            porcentaje: Some(62),
            minutos: Some(120),
            tasa_mw: Some(24000),
            restante_mwh: Some(48000),
            llena_mwh: Some(76800),
            diseno_mwh: Some(89600),
            voltaje_mv: Some(16000),
        }
    );
}

#[test]
fn cargando_y_cambia() {
    let (mut b, e) = baterias(sintetico::ec_con(2, 1, 2400, 2400, 16000, 4800, 5600), true);
    let l = b.leer();
    assert!(l.cargando && !l.descargando);
    assert_eq!(l.en_red, Some(true));
    assert_eq!(l.porcentaje, Some(50));
    assert_eq!(l.minutos, Some(60));
    // El EC cambia: la siguiente lectura lo ve.
    *e.0.borrow_mut() = sintetico::ec_con(0, 1, 0, 4800, 16000, 4800, 5600);
    let l = b.leer();
    assert_eq!(l.porcentaje, Some(100));
    assert!(!l.cargando && !l.descargando);
    assert_eq!(l.minutos, None);
}

#[test]
fn sin_ec_valores_fijos() {
    // Sin manejador de EC no hay _REG: ECOK sigue a 0 y la SSDT da sus valores
    // fijos (lo que se ve en QEMU). El cargador lee el EC: no se sabe.
    let (mut b, _) = baterias(sintetico::ec_con(2, 1, 9, 9, 9, 9, 9), false);
    let l = b.leer();
    assert!(l.presente && l.descargando);
    assert_eq!(l.porcentaje, Some(62));
    assert_eq!(l.en_red, None);
}
