//! Batería y cargador a partir de las tablas ACPI.
//!
//! El estado de la batería no está en ningún registro estándar: lo cuentan los
//! métodos AML de la placa (`_BST`, `_BIF`/`_BIX` del dispositivo `PNP0C0A` y
//! `_PSR` del cargador `ACPI0003`), que casi siempre leen el controlador
//! embebido (EC). Este crate ejecuta esos métodos con el intérprete de
//! `crates/acpi-aml` y los resume en una [`Lectura`].
//!
//! No sabe nada del hardware: quien lo usa da el [`Handler`] (memoria física,
//! puertos, PCI) y un [`RegionHandler`] para el espacio `EmbeddedControl`. El
//! kernel le da el EC de verdad; la prueba de host, una foto del EC de Linux.
//!
//! Sólo se ejecuta lo imprescindible: el `_REG` del EC (sin él, muchas placas
//! responden «sin batería» porque su variable `ECON`/`ECOK` sigue a 0) y los
//! métodos de batería y cargador. No se llama a los `_INI` de todo el árbol.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use acpi::Handler;
use acpi::aml::namespace::{AmlName, NamespaceLevelKind};
use acpi::aml::object::{Object, WrappedObject};
use acpi::aml::op_region::{RegionHandler, RegionSpace};
use acpi::aml::{AmlError, Interpreter};
use alloc::string::String;
use alloc::vec::Vec;
use core::str::FromStr;

pub mod sintetico;

/// Valor «desconocido» de los paquetes `_BST`/`_BIF`.
const DESCONOCIDO: u64 = 0xFFFF_FFFF;

/// Resumen de la batería (o de todas sumadas) y del cargador.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lectura {
    /// Hay al menos una batería presente.
    pub presente: bool,
    /// `Some(true)` enchufado, `Some(false)` a batería, `None` si no hay `_PSR`.
    pub en_red: Option<bool>,
    pub cargando: bool,
    pub descargando: bool,
    /// El firmware marca la batería como crítica.
    pub critica: bool,
    /// 0–100, si se conocen la carga y la capacidad.
    pub porcentaje: Option<u8>,
    /// Minutos hasta vacía (descargando) o llena (cargando).
    pub minutos: Option<u32>,
    /// Consumo o carga en mW.
    pub tasa_mw: Option<u32>,
    pub restante_mwh: Option<u32>,
    pub llena_mwh: Option<u32>,
    pub diseno_mwh: Option<u32>,
    pub voltaje_mv: Option<u32>,
}

/// Lo que dice `_BIF`/`_BIX`: cambia poco, se relee de vez en cuando.
#[derive(Clone, Copy, Debug, Default)]
struct Info {
    /// Unidades en mA/mAh (si no, mW/mWh).
    miliamperios: bool,
    diseno: Option<u64>,
    llena: Option<u64>,
    voltaje_diseno: Option<u64>,
}

/// Lo que dice `_BST`, en las unidades de `_BIF`.
#[derive(Clone, Copy, Debug, Default)]
struct Estado {
    bits: u64,
    tasa: Option<u64>,
    restante: Option<u64>,
    voltaje: Option<u64>,
}

pub struct Baterias<H: Handler> {
    interp: Interpreter<H>,
    baterias: Vec<AmlName>,
    cargadores: Vec<AmlName>,
    ecs: Vec<AmlName>,
    info: Vec<Option<Info>>,
    lecturas: u32,
    /// Lo que salió mal la última vez (para el registro del kernel).
    pub ultimo_error: Option<String>,
    /// Lo que costó cargar las tablas y clasificar los dispositivos.
    pub ns_carga: u64,
    pub ns_dispositivos: u64,
    pub n_dispositivos: usize,
}

/// `EISAID("PNP0C0A")` y compañía: tres letras de 5 bits y cuatro cifras hex.
pub const fn eisa_id(id: &[u8; 7]) -> u64 {
    const fn hex(c: u8) -> u32 {
        match c {
            b'0'..=b'9' => (c - b'0') as u32,
            b'A'..=b'F' => (c - b'A' + 10) as u32,
            _ => 0,
        }
    }
    let fab = (((id[0] - 0x40) as u32 & 0x1f) << 10) | (((id[1] - 0x40) as u32 & 0x1f) << 5) | ((id[2] - 0x40) as u32 & 0x1f);
    let prod = (hex(id[3]) << 12) | (hex(id[4]) << 8) | (hex(id[5]) << 4) | hex(id[6]);
    let b = [(fab >> 8) as u8, fab as u8, (prod >> 8) as u8, prod as u8];
    u32::from_le_bytes(b) as u64
}

const BATERIA: (&str, u64) = ("PNP0C0A", eisa_id(b"PNP0C0A"));
const EC: (&str, u64) = ("PNP0C09", eisa_id(b"PNP0C09"));
const CARGADOR: (&str, u64) = ("ACPI0003", u64::MAX);

fn nombre(s: &str) -> Result<AmlName, AmlError> {
    AmlName::from_str(s)
}

fn hijo(dev: &AmlName, m: &str) -> Result<AmlName, AmlError> {
    nombre(m)?.resolve(dev)
}

fn entero(o: &WrappedObject) -> Option<u64> {
    match **o {
        Object::Integer(v) => Some(v),
        _ => None,
    }
}

fn conocido(v: u64) -> Option<u64> {
    if v == DESCONOCIDO { None } else { Some(v) }
}

impl<H: Handler> Baterias<H> {
    /// `tablas`: el AML de la DSDT y las SSDT, **sin** su cabecera de 36 bytes.
    /// Busca baterías, cargadores y EC, pero todavía no toca el EC: antes hay
    /// que saber sus puertos ([`Self::puertos_ec`] o la ECDT) y conectarlo con
    /// [`Self::conectar_ec`].
    pub fn new(handler: H, revision_dsdt: u8, tablas: &[&[u8]]) -> Result<Self, AmlError> {
        let reloj = handler.clone();
        let t0 = reloj.nanos_since_boot();
        let interp = Interpreter::new(handler, revision_dsdt, None, None);
        for t in tablas {
            // Una SSDT que el intérprete no entiende no invalida las demás.
            if let Err(e) = interp.load_table(t) {
                log::warn!("bateria: tabla AML de {} bytes: {:?}", t.len(), e);
            }
        }
        let t1 = reloj.nanos_since_boot();
        let mut s = Baterias {
            interp,
            baterias: Vec::new(),
            cargadores: Vec::new(),
            ecs: Vec::new(),
            info: Vec::new(),
            lecturas: 0,
            ultimo_error: None,
            ns_carga: t1.wrapping_sub(t0),
            ns_dispositivos: 0,
            n_dispositivos: 0,
        };
        let dispositivos = s.dispositivos()?;
        s.n_dispositivos = dispositivos.len();
        for d in dispositivos {
            if s.es(&d, BATERIA) {
                s.baterias.push(d);
            } else if s.es(&d, CARGADOR) {
                s.cargadores.push(d);
            } else if s.es(&d, EC) {
                s.ecs.push(d);
            }
        }
        s.info = alloc::vec![None; s.baterias.len()];
        s.ns_dispositivos = reloj.nanos_since_boot().wrapping_sub(t1);
        Ok(s)
    }

    /// ¿Hay algo que leer? (Un sobremesa no tiene ni batería ni cargador.)
    pub fn hay_algo(&self) -> bool {
        !self.baterias.is_empty() || !self.cargadores.is_empty()
    }

    /// Puertos `(datos, órdenes)` del primer EC según su `_CRS`: dos descriptores
    /// de E/S, el primero el de datos (0x62) y el segundo el de órdenes (0x66).
    pub fn puertos_ec(&mut self) -> Option<(u16, u16)> {
        let d = self.ecs.first()?.clone();
        let o = self.evaluar(&d, "_CRS")?;
        let Object::Buffer(ref b) = *o else { return None };
        let p = puertos_io(b);
        if p.len() >= 2 { Some((p[0], p[1])) } else { None }
    }

    /// Instala el acceso al EC y llama a su `_REG(EmbeddedControl, 1)`: muchas
    /// placas no tocan el EC (y dicen «sin batería») hasta recibirlo.
    pub fn conectar_ec(&mut self, ec: impl RegionHandler + 'static) {
        self.interp.install_region_handler(RegionSpace::EmbeddedControl, ec);
        for d in self.ecs.clone() {
            let args = alloc::vec![Object::Integer(3).wrap(), Object::Integer(1).wrap()];
            let Ok(ruta) = hijo(&d, "_REG") else { continue };
            if let Err(e) = self.interp.evaluate_if_present(ruta, args) {
                log::warn!("bateria: {}._REG: {:?}", d, e);
            }
        }
    }

    /// Rutas de las baterías y cargadores encontrados (para el registro).
    pub fn rutas(&self) -> (Vec<String>, Vec<String>) {
        (
            self.baterias.iter().map(|n| n.as_string()).collect(),
            self.cargadores.iter().map(|n| n.as_string()).collect(),
        )
    }

    fn dispositivos(&self) -> Result<Vec<AmlName>, AmlError> {
        // Se recorre una copia: evaluar con el espacio de nombres bloqueado se bloquearía.
        let mut ns = self.interp.namespace.lock().clone();
        let mut v = Vec::new();
        ns.traverse(|ruta, nivel| {
            if nivel.kind == NamespaceLevelKind::Device {
                v.push(ruta.clone());
            }
            Ok(true)
        })?;
        Ok(v)
    }

    /// ¿`_HID` o `_CID` de `d` es `id`?
    fn es(&self, d: &AmlName, id: (&str, u64)) -> bool {
        for m in ["_HID", "_CID"] {
            let Ok(ruta) = hijo(d, m) else { continue };
            let Ok(Some(o)) = self.interp.evaluate_if_present(ruta, alloc::vec![]) else { continue };
            if coincide(&o, id) {
                return true;
            }
            if let Object::Package(ref ids) = *o {
                if ids.iter().any(|x| coincide(x, id)) {
                    return true;
                }
            }
        }
        false
    }

    fn evaluar(&mut self, d: &AmlName, m: &str) -> Option<WrappedObject> {
        let ruta = hijo(d, m).ok()?;
        match self.interp.evaluate_if_present(ruta, alloc::vec![]) {
            Ok(o) => o,
            Err(e) => {
                // Sin `log::warn!`: se repetiría en cada lectura. Quien llama
                // decide cuándo anotarlo.
                self.ultimo_error = Some(alloc::format!("{}.{}: {:?}", d, m, e));
                None
            }
        }
    }

    /// `_STA`: bit 4 = batería presente. Sin `_STA`, presente.
    fn presente(&mut self, d: &AmlName) -> bool {
        match self.evaluar(d, "_STA").as_ref().and_then(entero) {
            Some(sta) => sta & 0x10 != 0,
            None => true,
        }
    }

    fn leer_info(&mut self, d: &AmlName) -> Option<Info> {
        // _BIX (ACPI 4) lleva un campo de revisión delante; _BIF es el de siempre.
        if let Some(o) = self.evaluar(d, "_BIX") {
            if let Object::Package(ref p) = *o {
                let n = |i: usize| p.get(i).and_then(entero);
                if p.len() >= 6 {
                    return Some(Info {
                        miliamperios: n(1)? == 1,
                        diseno: n(2).and_then(conocido),
                        llena: n(3).and_then(conocido),
                        voltaje_diseno: n(5).and_then(conocido),
                    });
                }
            }
        }
        let o = self.evaluar(d, "_BIF")?;
        let Object::Package(ref p) = *o else { return None };
        let n = |i: usize| p.get(i).and_then(entero);
        Some(Info {
            miliamperios: n(0)? == 1,
            diseno: n(1).and_then(conocido),
            llena: n(2).and_then(conocido),
            voltaje_diseno: n(4).and_then(conocido),
        })
    }

    fn leer_estado(&mut self, d: &AmlName) -> Option<Estado> {
        let o = self.evaluar(d, "_BST")?;
        let Object::Package(ref p) = *o else { return None };
        let n = |i: usize| p.get(i).and_then(entero);
        Some(Estado {
            bits: n(0)?,
            tasa: n(1).and_then(conocido),
            restante: n(2).and_then(conocido),
            voltaje: n(3).and_then(conocido),
        })
    }

    /// Lee el estado actual. Cuesta unos milisegundos con EC (cada byte es una
    /// transacción con el controlador): no llamarlo más de una vez por segundo.
    pub fn leer(&mut self) -> Lectura {
        self.lecturas = self.lecturas.wrapping_add(1);
        self.ultimo_error = None;
        let mut l = Lectura::default();
        let mut tot = Totales::default();
        for k in 0..self.baterias.len() {
            let d = self.baterias[k].clone();
            if !self.presente(&d) {
                self.info[k] = None;
                continue;
            }
            l.presente = true;
            // La capacidad «llena» baja con el desgaste y cambia al cambiar de batería.
            if self.info[k].is_none() || self.lecturas % 60 == 1 {
                if let Some(i) = self.leer_info(&d) {
                    self.info[k] = Some(i);
                }
            }
            let Some(info) = self.info[k] else { continue };
            let Some(e) = self.leer_estado(&d) else { continue };
            l.descargando |= e.bits & 1 != 0;
            l.cargando |= e.bits & 2 != 0;
            l.critica |= e.bits & 4 != 0;
            tot.sumar(&info, &e);
        }
        for k in 0..self.cargadores.len() {
            let d = self.cargadores[k].clone();
            if let Some(v) = self.evaluar(&d, "_PSR").as_ref().and_then(entero) {
                l.en_red = Some(l.en_red.unwrap_or(false) || v != 0);
            }
        }
        tot.resumir(&mut l);
        l
    }
}

/// Bases de los descriptores de E/S de un búfer de recursos (`_CRS`), en orden.
pub fn puertos_io(b: &[u8]) -> Vec<u16> {
    let mut v = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let tag = b[i];
        if tag & 0x80 != 0 {
            // Descriptor grande: 3 bytes de cabecera y longitud de 16 bits.
            if i + 3 > b.len() {
                break;
            }
            i += 3 + u16::from_le_bytes([b[i + 1], b[i + 2]]) as usize;
            continue;
        }
        let tipo = (tag >> 3) & 0x0F;
        let len = (tag & 7) as usize;
        if tipo == 0x0F {
            break; // End Tag
        }
        if i + 1 + len > b.len() {
            break;
        }
        match tipo {
            0x08 if len >= 7 => v.push(u16::from_le_bytes([b[i + 2], b[i + 3]])), // I/O Port
            0x09 if len >= 3 => v.push(u16::from_le_bytes([b[i + 1], b[i + 2]]) & 0x3FF), // Fixed I/O
            _ => {}
        }
        i += 1 + len;
    }
    v
}

fn coincide(o: &WrappedObject, (texto, eisa): (&str, u64)) -> bool {
    match **o {
        Object::Integer(v) => v == eisa,
        Object::String(ref s) => s == texto,
        _ => false,
    }
}

/// Suma de varias baterías, ya en mW/mWh/mV.
#[derive(Default)]
struct Totales {
    restante: Option<u64>,
    llena: Option<u64>,
    diseno: Option<u64>,
    tasa: Option<u64>,
    voltaje: Option<u64>,
}

fn sumar(a: &mut Option<u64>, b: Option<u64>) {
    if let Some(b) = b {
        *a = Some(a.unwrap_or(0) + b);
    }
}

impl Totales {
    fn sumar(&mut self, info: &Info, e: &Estado) {
        // mA/mAh → mW/mWh con el voltaje actual o, si no, el de diseño.
        let v = e.voltaje.or(info.voltaje_diseno);
        let a_mw = |x: Option<u64>| -> Option<u64> {
            if info.miliamperios { Some(x? * v? / 1000) } else { x }
        };
        sumar(&mut self.restante, a_mw(e.restante));
        sumar(&mut self.llena, a_mw(info.llena));
        sumar(&mut self.diseno, a_mw(info.diseno));
        sumar(&mut self.tasa, a_mw(e.tasa));
        if self.voltaje.is_none() {
            self.voltaje = e.voltaje;
        }
    }

    fn resumir(&self, l: &mut Lectura) {
        let u32_ = |x: Option<u64>| x.map(|v| v.min(u32::MAX as u64 - 1) as u32);
        l.restante_mwh = u32_(self.restante);
        l.llena_mwh = u32_(self.llena.or(self.diseno));
        l.diseno_mwh = u32_(self.diseno);
        l.tasa_mw = u32_(self.tasa);
        l.voltaje_mv = u32_(self.voltaje);
        if let (Some(r), Some(f)) = (self.restante, self.llena.or(self.diseno)) {
            if f > 0 {
                l.porcentaje = Some((r * 100 / f).min(100) as u8);
            }
        }
        // Tiempo: a vacía si descarga, a llena si carga. Con tasa 0 no se sabe.
        if let (Some(r), Some(t)) = (self.restante, self.tasa) {
            if t > 0 {
                if l.descargando {
                    l.minutos = Some((r * 60 / t).min(u32::MAX as u64 - 1) as u32);
                } else if l.cargando {
                    if let Some(f) = self.llena.or(self.diseno) {
                        l.minutos = Some((f.saturating_sub(r) * 60 / t).min(u32::MAX as u64 - 1) as u32);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn crs_ec() {
        // IO(Decode16, 0x62, 0x62, 0, 1), IO(Decode16, 0x66, 0x66, 0, 1), EndTag.
        let b = [0x47, 1, 0x62, 0, 0x62, 0, 0, 1, 0x47, 1, 0x66, 0, 0x66, 0, 0, 1, 0x79, 0];
        assert_eq!(puertos_io(&b), vec![0x62, 0x66]);
        // Con un descriptor grande delante (Memory32Fixed) y Fixed I/O.
        let b = [0x86, 9, 0, 1, 0, 0, 0xD0, 0xFE, 0, 0x10, 0, 0, 0x4B, 0x62, 0, 1, 0x79, 0];
        assert_eq!(puertos_io(&b), vec![0x62]);
    }

    #[test]
    fn eisa() {
        assert_eq!(eisa_id(b"PNP0C0A"), 0x0A0C_D041);
        assert_eq!(eisa_id(b"PNP0C09"), 0x090C_D041);
    }
}
