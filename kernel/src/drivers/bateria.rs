//! Batería y cargador (`SYS_BATERIA`).
//!
//! No hay registro estándar de batería: lo cuentan los métodos AML de la placa
//! (`_BST`, `_BIF`/`_BIX`, `_PSR`), que leen el controlador embebido (EC). La
//! primera llamada carga la DSDT y las SSDT en el intérprete de
//! `crates/acpi-aml` (vía `soso-bateria`), conecta el EC y llama a su `_REG`;
//! después se reevalúa como mucho cada [`CADA_MS`] y entre medias se devuelve
//! lo último. Nada de esto ocurre en el arranque: sólo si alguien lo pide.
//!
//! El intérprete corre en ring 0 con acceso a memoria física, puertos y PCI,
//! igual que ACPICA en Linux. Lo que no sabe hacer devuelve error (la copia
//! del crate cambia sus `panic!`/`todo!` por errores); el EC tiene plazo.

use crate::arch::tsc;
use acpi::aml::op_region::{OpRegion, RegionHandler};
use acpi::aml::AmlError;
use acpi::{Handle, Handler, PciAddress, PhysicalMapping};
use alloc::vec::Vec;
use core::ptr::NonNull;
use soso_abi as abi;
use soso_bateria::{Baterias, Lectura};
use spin::Mutex;
use x86_64::instructions::port::Port;

/// Cada cuánto se vuelven a ejecutar los métodos AML.
const CADA_MS: u64 = 5000;

// ---- EC (ACPI 6, cap. 12) ----------------------------------------------------

const EC_OBF: u8 = 1;
const EC_IBF: u8 = 2;
const EC_LEER: u8 = 0x80;
const EC_ESCRIBIR: u8 = 0x81;
/// Plazo de cada paso de una transacción. Un EC sano contesta en microsegundos;
/// uno ocupado con el SMM, en pocos milisegundos.
const EC_PLAZO_NS: u64 = 20_000_000;
/// Tras un plazo vencido el EC no se vuelve a esperar en este rato: cada byte
/// de un `_BST` esperaría su plazo y la llamada tardaría segundos.
const EC_REPOSO_NS: u64 = 60_000_000_000;

static EC_MUDO_HASTA: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[derive(Clone, Copy)]
struct Ec {
    datos: u16,
    orden: u16,
}

impl Ec {
    fn estado(&self) -> u8 {
        unsafe { Port::<u8>::new(self.orden).read() }
    }

    fn esperar(&self, listo: impl Fn(u8) -> bool) -> Result<(), AmlError> {
        use core::sync::atomic::Ordering;
        let t0 = tsc::now_ns();
        if t0 < EC_MUDO_HASTA.load(Ordering::Relaxed) {
            return Err(AmlError::LibUnimplemented);
        }
        loop {
            if listo(self.estado()) {
                return Ok(());
            }
            if tsc::now_ns().wrapping_sub(t0) > EC_PLAZO_NS {
                crate::klogln!("bateria: el EC no contesta (estado {:#04x}); en reposo 60 s", self.estado());
                EC_MUDO_HASTA.store(tsc::now_ns() + EC_REPOSO_NS, Ordering::Relaxed);
                return Err(AmlError::LibUnimplemented);
            }
            core::hint::spin_loop();
        }
    }

    fn sin_ibf(&self) -> Result<(), AmlError> {
        self.esperar(|e| e & EC_IBF == 0)
    }

    /// Un byte viejo en el búfer de salida (respuesta que nadie leyó) se
    /// tomaría por la respuesta de esta transacción.
    fn vaciar(&self) {
        for _ in 0..8 {
            if self.estado() & EC_OBF == 0 {
                break;
            }
            unsafe { Port::<u8>::new(self.datos).read() };
        }
    }

    fn orden(&self, o: u8) {
        unsafe { Port::<u8>::new(self.orden).write(o) }
    }

    fn dato(&self, d: u8) {
        unsafe { Port::<u8>::new(self.datos).write(d) }
    }

    fn leer(&self, dir: u8) -> Result<u8, AmlError> {
        self.sin_ibf()?;
        self.vaciar();
        self.orden(EC_LEER);
        self.sin_ibf()?;
        self.dato(dir);
        self.esperar(|e| e & EC_OBF != 0)?;
        Ok(unsafe { Port::<u8>::new(self.datos).read() })
    }

    fn escribir(&self, dir: u8, v: u8) -> Result<(), AmlError> {
        self.sin_ibf()?;
        self.vaciar();
        self.orden(EC_ESCRIBIR);
        self.sin_ibf()?;
        self.dato(dir);
        self.sin_ibf()?;
        self.dato(v);
        self.sin_ibf()
    }
}

impl RegionHandler for Ec {
    fn read(&self, r: &OpRegion, off: u64, len: usize) -> Result<u64, AmlError> {
        let mut v = 0u64;
        for i in 0..len {
            let dir = r.base + off + i as u64;
            if dir > 0xFF {
                return Err(AmlError::IndexOutOfBounds);
            }
            v |= (self.leer(dir as u8)? as u64) << (8 * i);
        }
        Ok(v)
    }

    fn write(&self, r: &OpRegion, off: u64, len: usize, v: u64) -> Result<(), AmlError> {
        for i in 0..len {
            let dir = r.base + off + i as u64;
            if dir > 0xFF {
                return Err(AmlError::IndexOutOfBounds);
            }
            self.escribir(dir as u8, (v >> (8 * i)) as u8)?;
        }
        Ok(())
    }
}

// ---- lo que el intérprete necesita del kernel ----------------------------------

#[derive(Clone, Copy)]
struct Kernel;

fn ptr<T>(fisica: usize) -> *mut T {
    crate::mm::ensure_mmio_mapped(fisica as u64, core::mem::size_of::<T>() as u64);
    crate::mm::phys_to_virt(fisica as u64).as_mut_ptr::<T>()
}

fn pci_ok(a: &PciAddress, off: u16) -> bool {
    a.segment() == 0 && off < 256
}

impl Handler for Kernel {
    unsafe fn map_physical_region<T>(&self, fisica: usize, len: usize) -> PhysicalMapping<Self, T> {
        crate::mm::ensure_mmio_mapped(fisica as u64, len as u64);
        let v = crate::mm::phys_to_virt(fisica as u64).as_mut_ptr::<T>();
        PhysicalMapping {
            physical_start: fisica,
            virtual_start: NonNull::new(v).expect("phys_to_virt nulo"),
            region_length: len,
            mapped_length: len,
            handler: *self,
        }
    }
    fn unmap_physical_region<T>(_r: &PhysicalMapping<Self, T>) {}

    fn read_u8(&self, a: usize) -> u8 {
        unsafe { ptr::<u8>(a).read_volatile() }
    }
    fn read_u16(&self, a: usize) -> u16 {
        unsafe { ptr::<u16>(a).read_unaligned() }
    }
    fn read_u32(&self, a: usize) -> u32 {
        unsafe { ptr::<u32>(a).read_unaligned() }
    }
    fn read_u64(&self, a: usize) -> u64 {
        unsafe { ptr::<u64>(a).read_unaligned() }
    }
    fn write_u8(&self, a: usize, v: u8) {
        unsafe { ptr::<u8>(a).write_volatile(v) }
    }
    fn write_u16(&self, a: usize, v: u16) {
        unsafe { ptr::<u16>(a).write_unaligned(v) }
    }
    fn write_u32(&self, a: usize, v: u32) {
        unsafe { ptr::<u32>(a).write_unaligned(v) }
    }
    fn write_u64(&self, a: usize, v: u64) {
        unsafe { ptr::<u64>(a).write_unaligned(v) }
    }

    fn read_io_u8(&self, p: u16) -> u8 {
        unsafe { Port::<u8>::new(p).read() }
    }
    fn read_io_u16(&self, p: u16) -> u16 {
        unsafe { Port::<u16>::new(p).read() }
    }
    fn read_io_u32(&self, p: u16) -> u32 {
        unsafe { Port::<u32>::new(p).read() }
    }
    fn write_io_u8(&self, p: u16, v: u8) {
        unsafe { Port::<u8>::new(p).write(v) }
    }
    fn write_io_u16(&self, p: u16, v: u16) {
        unsafe { Port::<u16>::new(p).write(v) }
    }
    fn write_io_u32(&self, p: u16, v: u32) {
        unsafe { Port::<u32>::new(p).write(v) }
    }

    fn read_pci_u8(&self, a: PciAddress, off: u16) -> u8 {
        if !pci_ok(&a, off) {
            return 0xFF;
        }
        super::pci::read8(a.bus(), a.device(), a.function(), off as u8)
    }
    fn read_pci_u16(&self, a: PciAddress, off: u16) -> u16 {
        if !pci_ok(&a, off) {
            return 0xFFFF;
        }
        super::pci::read16(a.bus(), a.device(), a.function(), off as u8)
    }
    fn read_pci_u32(&self, a: PciAddress, off: u16) -> u32 {
        if !pci_ok(&a, off) {
            return 0xFFFF_FFFF;
        }
        super::pci::read32(a.bus(), a.device(), a.function(), off as u8)
    }
    fn write_pci_u8(&self, a: PciAddress, off: u16, v: u8) {
        // Lectura-modificación-escritura sobre la palabra alineada.
        if pci_ok(&a, off) {
            let al = (off & !3) as u8;
            let sh = (off & 3) * 8;
            let w = super::pci::read32(a.bus(), a.device(), a.function(), al);
            let w = (w & !(0xFF << sh)) | ((v as u32) << sh);
            super::pci::write32(a.bus(), a.device(), a.function(), al, w);
        }
    }
    fn write_pci_u16(&self, a: PciAddress, off: u16, v: u16) {
        if pci_ok(&a, off) {
            super::pci::write16(a.bus(), a.device(), a.function(), off as u8, v);
        }
    }
    fn write_pci_u32(&self, a: PciAddress, off: u16, v: u32) {
        if pci_ok(&a, off) {
            super::pci::write32(a.bus(), a.device(), a.function(), off as u8, v);
        }
    }

    fn nanos_since_boot(&self) -> u64 {
        tsc::now_ns()
    }
    fn stall(&self, us: u64) {
        tsc::delay_us(us.min(100_000));
    }
    fn sleep(&self, ms: u64) {
        // En el kernel no se cede la CPU a media evaluación: espera activa, acotada.
        tsc::delay_us(ms.min(100) * 1000);
    }

    // Todo el intérprete va bajo el candado de `ESTADO`: los mutex de AML no
    // tienen con quién competir.
    fn create_mutex(&self) -> Handle {
        Handle(0)
    }
    fn acquire(&self, _m: Handle, _t: u16) -> Result<(), AmlError> {
        Ok(())
    }
    fn release(&self, _m: Handle) {}

    fn handle_fatal_error(&self, tipo: u8, codigo: u32, arg: u64) {
        crate::klogln!("bateria: el AML pidió Fatal ({tipo}, {codigo:#x}, {arg:#x}); se ignora");
    }
}

// ---- estado ----------------------------------------------------------------------

struct Estado {
    bat: Option<Baterias<Kernel>>,
    iniciado: bool,
    ultima: abi::Bateria,
    t_ms: u64,
    /// El último error anotado: uno que se repite cada 5 s no llena el registro.
    error: Option<alloc::string::String>,
}

// El intérprete usa `Arc<UnsafeCell<…>>` y no es `Send`; sólo se toca con el
// candado cogido.
unsafe impl Send for Estado {}

static ESTADO: Mutex<Estado> = Mutex::new(Estado {
    bat: None,
    iniciado: false,
    ultima: abi::Bateria {
        flags: 0,
        porcentaje: abi::BAT_DESCONOCIDO,
        minutos: abi::BAT_DESCONOCIDO,
        tasa_mw: abi::BAT_DESCONOCIDO,
        restante_mwh: abi::BAT_DESCONOCIDO,
        llena_mwh: abi::BAT_DESCONOCIDO,
        diseno_mwh: abi::BAT_DESCONOCIDO,
        voltaje_mv: abi::BAT_DESCONOCIDO,
    },
    t_ms: 0,
    error: None,
});

/// Puertos del EC según la ECDT (`EC_CONTROL` en +36, `EC_DATA` en +48; GAS de
/// E/S con la dirección en +4). La ECDT existe para poder usar el EC antes de
/// recorrer la DSDT; si no está, se pregunta a su `_CRS`.
fn puertos_ecdt() -> Option<(u16, u16)> {
    let t = crate::arch::acpi::tabla_bytes(b"ECDT")?;
    if t.len() < 60 || t[36] != 1 || t[48] != 1 {
        return None;
    }
    let orden = u64::from_le_bytes(t[40..48].try_into().ok()?) as u16;
    let datos = u64::from_le_bytes(t[52..60].try_into().ok()?) as u16;
    if orden == 0 || datos == 0 { None } else { Some((datos, orden)) }
}

/// Los `warn!` del intérprete al registro del kernel (si nadie puso otro antes).
struct Registro;

impl log::Log for Registro {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Warn
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            crate::klogln!("{}", r.args());
        }
    }
    fn flush(&self) {}
}

static REGISTRO: Registro = Registro;

fn iniciar() -> Option<Baterias<Kernel>> {
    if log::set_logger(&REGISTRO).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
    let t0 = tsc::now_ns();
    let mut tablas: Vec<Vec<u8>> = Vec::new();
    crate::arch::acpi::each_table(b"DSDT", |t| tablas.push(t.to_vec()));
    if tablas.is_empty() {
        crate::klogln!("bateria: no hay DSDT");
        return None;
    }
    crate::arch::acpi::each_table(b"SSDT", |t| tablas.push(t.to_vec()));
    let revision = tablas[0][8];
    let cuerpos: Vec<&[u8]> = tablas.iter().map(|t| &t[36..]).collect();
    crate::klogln!("bateria: cargando {} tablas AML ({} KiB)", cuerpos.len(), cuerpos.iter().map(|c| c.len()).sum::<usize>() / 1024);
    let mut b = match Baterias::new(Kernel, revision, &cuerpos) {
        Ok(b) => b,
        Err(e) => {
            crate::klogln!("bateria: el intérprete AML falló: {:?}", e);
            return None;
        }
    };
    crate::klogln!(
        "bateria: tablas cargadas en {} ms; {} dispositivos clasificados en {} ms",
        b.ns_carga / 1_000_000,
        b.n_dispositivos,
        b.ns_dispositivos / 1_000_000
    );
    let (bat, car) = b.rutas();
    if !b.hay_algo() {
        crate::klogln!("bateria: ni batería ni cargador en ACPI ({} ms)", (tsc::now_ns() - t0) / 1_000_000);
        return None;
    }
    let ec = puertos_ecdt().map(|p| (p, "ECDT")).or_else(|| b.puertos_ec().map(|p| (p, "_CRS")));
    match ec {
        Some(((datos, orden), de)) => {
            crate::klogln!("bateria: EC datos={datos:#x} órdenes={orden:#x} ({de})");
            b.conectar_ec(Ec { datos, orden });
        }
        None => crate::klogln!("bateria: sin EC (o sin puertos): sólo lo que no dependa de él"),
    }
    crate::klogln!(
        "bateria: {:?} {:?}, listo en {} ms",
        bat,
        car,
        (tsc::now_ns() - t0) / 1_000_000
    );
    Some(b)
}

fn a_abi(l: &Lectura) -> abi::Bateria {
    let n = |x: Option<u32>| x.unwrap_or(abi::BAT_DESCONOCIDO);
    let mut f = 0;
    if l.presente {
        f |= abi::BAT_PRESENTE;
    }
    if let Some(r) = l.en_red {
        f |= abi::BAT_RED_CONOCIDA;
        if r {
            f |= abi::BAT_EN_RED;
        }
    }
    if l.cargando {
        f |= abi::BAT_CARGANDO;
    }
    if l.descargando {
        f |= abi::BAT_DESCARGANDO;
    }
    if l.critica {
        f |= abi::BAT_CRITICA;
    }
    abi::Bateria {
        flags: f,
        porcentaje: n(l.porcentaje.map(|p| p as u32)),
        minutos: n(l.minutos),
        tasa_mw: n(l.tasa_mw),
        restante_mwh: n(l.restante_mwh),
        llena_mwh: n(l.llena_mwh),
        diseno_mwh: n(l.diseno_mwh),
        voltaje_mv: n(l.voltaje_mv),
    }
}

/// La última lectura, aparte de `ESTADO`: quien no quiere esperar la toma de
/// aquí mientras otro núcleo evalúa (o carga las tablas por primera vez).
static ULTIMA: Mutex<Option<abi::Bateria>> = Mutex::new(None);

/// Estado actual de batería y cargador.
///
/// `sin_esperar`: no cargar las tablas ni esperar a otro núcleo; si todavía no
/// hay ninguna lectura, `Err(EAGAIN)`. Es lo que usa el escritorio, que no
/// puede quedarse parado los segundos que puede costar la primera carga.
pub fn leer(sin_esperar: bool) -> Result<abi::Bateria, i64> {
    let cache = || ULTIMA.lock().ok_or(-abi::EAGAIN);
    let mut e = if sin_esperar {
        match ESTADO.try_lock() {
            Some(e) if e.iniciado => e,
            _ => return cache(),
        }
    } else {
        ESTADO.lock()
    };
    let ahora = tsc::uptime_ms();
    if !e.iniciado {
        e.iniciado = true;
        e.bat = iniciar();
        e.t_ms = 0;
    } else if ahora.wrapping_sub(e.t_ms) < CADA_MS {
        return Ok(e.ultima);
    }
    e.t_ms = ahora;
    let nueva = match e.bat.as_mut() {
        Some(b) => {
            let l = b.leer();
            let err = b.ultimo_error.take();
            if err.is_some() && err != e.error {
                crate::klogln!("bateria: {}", err.as_deref().unwrap_or(""));
            }
            e.error = err;
            a_abi(&l)
        }
        None => abi::Bateria { flags: 0, ..e.ultima },
    };
    if nueva.flags != e.ultima.flags || nueva.porcentaje != e.ultima.porcentaje {
        crate::klogln!(
            "bateria: flags={:#x} {}% {} min",
            nueva.flags,
            nueva.porcentaje as i64,
            nueva.minutos as i64
        );
    }
    e.ultima = nueva;
    *ULTIMA.lock() = Some(nueva);
    Ok(nueva)
}
