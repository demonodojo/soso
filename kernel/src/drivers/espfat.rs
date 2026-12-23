//! Ficheros pre-creados en la ESP (FAT16/FAT32) del **disco de arranque**.
//!
//! La lógica FAT vive en `crates/espfat-core`, que es no_std y se prueba en
//! host; aquí sólo está el acceso a sectores del disco live. `soso-install`
//! usa la misma lógica contra el disco **destino**, que es otro volumen y no
//! está montado: por eso el parser está fuera y no duplicado.
//!
//! Sobrescribe por LBA un fichero 8.3 de la raíz que ya es contiguo. Si un
//! hueco de actualización falta, mide otra cosa o está fragmentado,
//! `asegurar` lo repone al tamaño exacto conservando el prefijo.
//!
//! Lo usan `fatlog` (log de consola), `drvlog` (informe hwscan), `bootreq`
//! (petición de entrada de arranque), `updslot` (huecos OTA) y `modo` (la
//! identidad live/instalado de U0).

use block_dev::BlockError;
use espfat_core::{FatError, Sectores, Volumen};

pub use espfat_core::{Slot, SECTOR};

/// Acceso por sectores a la ESP del disco desde el que arrancamos.
pub(crate) struct EspArranque;

impl Sectores for EspArranque {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
        read(lba, buf).map_err(|_| FatError::Io)
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), FatError> {
        write(lba, buf).map_err(|_| FatError::Io)
    }
}

pub fn read(lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
    crate::drivers::live_disk::esp_read_sectors(lba, buf)
}

pub fn write(lba: u64, buf: &[u8]) -> Result<(), BlockError> {
    crate::drivers::live_disk::esp_write_sectors(lba, buf)
}

pub(crate) fn volumen() -> Option<Volumen<EspArranque>> {
    Volumen::abrir(EspArranque).ok()
}

/// Busca `NAME.EXT` en la raíz de la ESP y exige que mida exactamente
/// `expect_size` y que sus clusters sean consecutivos: se va a sobrescribir por
/// LBA, así que un fichero fragmentado destrozaría lo que hubiera en medio.
pub fn locate(name: &[u8; 8], ext: &[u8; 3], expect_size: usize) -> Option<Slot> {
    volumen()?.localizar(name, ext, expect_size).ok()
}

/// Read the declared size without claiming the chain is contiguous or safe
/// to write. Used to keep a damaged expanded record from legacy repair.
pub(crate) fn declared_size(name: &[u8; 8], ext: &[u8; 3]) -> Result<Option<usize>,FatError> {
    match volumen().ok_or(FatError::Io)?.tamano_declarado(name,ext) {
        Ok(n)=>Ok(Some(n as usize)),
        Err(FatError::NoEncontrado)=>Ok(None),
        Err(e)=>Err(e),
    }
}

/// ¿Existe el fichero, mida lo que mida?
pub fn existe(name: &[u8; 8], ext: &[u8; 3]) -> bool {
    volumen().is_some_and(|mut v| v.existe(name, ext))
}

/// Deja el hueco a `size` bytes, contiguo, conservando el prefijo si ya había
/// algo. Lo usa el arranque para que una instalación pueda volver a actualizar
/// el kernel sin el live.
pub fn asegurar(name: &[u8; 8], ext: &[u8; 3], size: usize) -> Result<Slot, FatError> {
    let mut v = volumen().ok_or(FatError::Io)?;
    let tam = u32::try_from(size).map_err(|_| FatError::NoSoportado)?;
    v.asegurar_contiguo(name, ext, tam)
}

/// Borra un fichero de la raíz de la ESP. Lo usa la retirada del log FAT (U6)
/// cuando `/var/log` ya funciona: es la única escritura que **quita** algo de
/// la ESP, y por eso va aparte y con nombre propio.
pub fn borrar(name: &[u8; 8], ext: &[u8; 3]) -> Result<(), FatError> {
    let mut v = volumen().ok_or(FatError::Io)?;
    v.borrar(name, ext)
}
