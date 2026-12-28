//! Una ESP FAT32 desde cero: formatear, crear directorios y ficheros.
//!
//! Lo usa el instalador, que escribe la partición entera antes de que nadie
//! arranque de ella. A diferencia de `publicar`, nada de esto resiste un corte
//! a mitad: si se corta, se vuelve a formatear.
//!
//! Los clusters son de 4 KiB y el área de datos empieza en múltiplo de 4 KiB,
//! así que todo fichero queda alineado a la página del NVMe si lo está la
//! partición. La disposición nativa de actualizaciones lo exige.
use crate::{FatCache, FatError, Params, Sectores, Slot, Volumen, ENTRADA, SECTOR};

const SPC: u32 = 8;
const CLUSTER: usize = SPC as usize * SECTOR;
/// Por debajo, el firmware lo leería como FAT16.
const MIN_CLUSTERS: u32 = 65_525;
const DIRECTORIO: u8 = 0x10;

impl<S: Sectores> Volumen<S> {
    /// Formatea `sectores` sectores. `ocultos` es la LBA de la partición.
    pub fn formatear(mut s: S, sectores: u32, ocultos: u32, serie: u32) -> Result<Self, FatError> {
        // Cota superior de clusters: la FAT puede sobrar, nunca faltar.
        let spf = (sectores / SPC + 2).div_ceil((SECTOR / 4) as u32);
        let reservados = 32 + (SPC - (32 + 2 * spf) % SPC) % SPC;
        let datos = reservados + 2 * spf;
        if sectores <= datos || (sectores - datos) / SPC < MIN_CLUSTERS {
            return Err(FatError::SinEspacio);
        }
        let mut b = [0u8; SECTOR];
        b[..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        b[3..11].copy_from_slice(b"SOSO    ");
        b[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
        b[13] = SPC as u8;
        b[14..16].copy_from_slice(&(reservados as u16).to_le_bytes());
        b[16] = 2; // copias de la FAT
        b[21] = 0xF8; // disco fijo
        b[24..26].copy_from_slice(&63u16.to_le_bytes());
        b[26..28].copy_from_slice(&255u16.to_le_bytes());
        b[28..32].copy_from_slice(&ocultos.to_le_bytes());
        b[32..36].copy_from_slice(&sectores.to_le_bytes());
        b[36..40].copy_from_slice(&spf.to_le_bytes());
        b[44..48].copy_from_slice(&2u32.to_le_bytes()); // cluster de la raíz
        b[48..50].copy_from_slice(&1u16.to_le_bytes()); // FSInfo
        b[50..52].copy_from_slice(&6u16.to_le_bytes()); // copia del sector 0
        b[64] = 0x80;
        b[66] = 0x29;
        b[67..71].copy_from_slice(&serie.to_le_bytes());
        // Sin etiqueta: con otro nombre haría falta también su entrada en la raíz.
        b[71..82].copy_from_slice(b"NO NAME    ");
        b[82..90].copy_from_slice(b"FAT32   ");
        b[510..].copy_from_slice(&[0x55, 0xAA]);
        let p = Params::parse(&b)?;

        // Primero deja de ser un volumen; el sector 0 se escribe el último.
        let cero = [0u8; CLUSTER];
        let mut lba = 0;
        while lba < (datos + SPC) as u64 {
            let n = ((datos + SPC) as u64 - lba).min(SPC as u64) as usize;
            s.escribir(lba, &cero[..n * SECTOR])?;
            lba += n as u64;
        }
        let mut info = [0u8; SECTOR];
        info[..4].copy_from_slice(b"RRaA");
        info[484..488].copy_from_slice(b"rrAa");
        // Sin cuenta de libres ni pista: que la calcule quien la quiera.
        info[488..496].fill(0xFF);
        info[510..].copy_from_slice(&[0x55, 0xAA]);
        let mut fat = [0u8; SECTOR];
        for (i, v) in [0x0FFF_FFF8u32, 0x0FFF_FFFF, 0x0FFF_FFFF].iter().enumerate() {
            fat[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for copia in 0..2 {
            s.escribir((reservados + copia * spf) as u64, &fat)?;
        }
        s.escribir(1, &info)?;
        s.escribir(7, &info)?;
        s.escribir(6, &b)?;
        s.vaciar()?;
        s.escribir(0, &b)?;
        Ok(Self { s, p })
    }

    /// Cluster de la raíz, para `crear` y `crear_directorio`.
    pub fn raiz(&self) -> u32 {
        self.p.root_cluster
    }

    pub fn crear_directorio(&mut self, padre: u32, nombre: &[u8; 11]) -> Result<u32, FatError> {
        let nuevo = self.reservar_tramo(1)?;
        let mut sec = [0u8; CLUSTER];
        let padre_o_raiz = if padre == self.p.root_cluster { 0 } else { padre };
        sec[..ENTRADA].copy_from_slice(&entrada(b".          ", DIRECTORIO, nuevo, 0));
        sec[ENTRADA..2 * ENTRADA].copy_from_slice(&entrada(b"..         ", DIRECTORIO, padre_o_raiz, 0));
        let lba = self.p.cluster_to_lba(nuevo)?;
        self.s.escribir(lba, &sec)?;
        self.anotar(padre, nombre, None, DIRECTORIO, nuevo, 0)?;
        Ok(nuevo)
    }

    /// Fichero contiguo de `tam` bytes, con su nombre largo si hace falta. Los
    /// datos los escribe el llamante en el hueco que se le devuelve.
    pub fn crear(&mut self, dir: u32, nombre: &[u8; 11], largo: Option<&str>, tam: u32) -> Result<Slot, FatError> {
        let n = self.p.clusters_para(tam);
        if n == 0 {
            return Err(FatError::NoSoportado);
        }
        let cluster = self.reservar_tramo(n)?;
        self.anotar(dir, nombre, largo, 0x20, cluster, tam)?;
        Ok(Slot { data_lba: self.p.cluster_to_lba(cluster)?, size: tam, cluster })
    }

    fn reservar_tramo(&mut self, n: u32) -> Result<u32, FatError> {
        if !self.p.is_fat32 || self.p.sectors_per_cluster as u32 != SPC {
            return Err(FatError::NoSoportado);
        }
        let c = self.buscar_run(n)?.ok_or(FatError::SinEspacio)?;
        self.marcar_cadena(c, n)?;
        Ok(c)
    }

    /// Los directorios que crea el instalador caben en su primer cluster.
    fn anotar(&mut self, dir: u32, nombre: &[u8; 11], largo: Option<&str>, attr: u8, cluster: u32, tam: u32)
        -> Result<(), FatError> {
        let lba = self.p.cluster_to_lba(dir)?;
        let mut d = [0u8; CLUSTER];
        self.s.leer(lba, &mut d)?;
        let libre = d.chunks_exact(ENTRADA).position(|e| e[0] == 0).ok_or(FatError::RaizLlena)?;
        let largo = largo.unwrap_or("").as_bytes();
        if !largo.is_ascii() {
            return Err(FatError::NoSoportado);
        }
        let trozos = largo.len().div_ceil(13);
        if (libre + trozos + 1) * ENTRADA > CLUSTER || trozos > 20 {
            return Err(FatError::RaizLlena);
        }
        let suma = nombre.iter().fold(0u8, |s, &c| s.rotate_right(1).wrapping_add(c));
        for i in 0..trozos {
            // En disco van del último al primero.
            let orden = trozos - i;
            let e = &mut d[(libre + i) * ENTRADA..][..ENTRADA];
            e[0] = orden as u8 | if i == 0 { 0x40 } else { 0 };
            e[11] = 0x0F;
            e[13] = suma;
            let donde = (1..11).step_by(2).chain((14..26).step_by(2)).chain((28..32).step_by(2));
            for (k, off) in donde.enumerate() {
                let at = (orden - 1) * 13 + k;
                let c = match largo.get(at) {
                    Some(&c) => c as u16,
                    None if at == largo.len() => 0,
                    None => 0xFFFF,
                };
                e[off..off + 2].copy_from_slice(&c.to_le_bytes());
            }
        }
        d[(libre + trozos) * ENTRADA..][..ENTRADA].copy_from_slice(&entrada(nombre, attr, cluster, tam));
        self.s.escribir(lba, &d)
    }

    pub fn tamano_en(&mut self, dir: &[[u8; 8]], nombre: &[u8; 8], ext: &[u8; 3]) -> Result<u32, FatError> {
        Ok(self.buscar_en(dir, nombre, ext)?.size)
    }

    /// Lee un fichero de cualquier directorio, troceado en `buf`. Devuelve su
    /// tamaño. No exige que sea contiguo.
    pub fn leer_en(
        &mut self,
        dir: &[[u8; 8]],
        nombre: &[u8; 8],
        ext: &[u8; 3],
        buf: &mut [u8],
        usar: &mut dyn FnMut(u32, &[u8]) -> Result<(), FatError>,
    ) -> Result<u32, FatError> {
        let e = self.buscar_en(dir, nombre, ext)?;
        let bpc = self.p.bytes_por_cluster();
        let caben = (buf.len() as u32 / bpc).max(1);
        if buf.len() < bpc as usize {
            return Err(FatError::NoSoportado);
        }
        let mut fat = FatCache::vacia();
        let mut cluster = e.cluster;
        let mut hecho = 0u32;
        while hecho < e.size {
            let faltan = (e.size - hecho).div_ceil(bpc);
            let mut n = 1;
            let mut siguiente = self.leer_fat_cache(&mut fat, cluster)?;
            while n < caben.min(faltan) && siguiente == cluster + n {
                siguiente = self.leer_fat_cache(&mut fat, cluster + n)?;
                n += 1;
            }
            if cluster < 2 || cluster + n - 1 > self.p.ultimo_cluster() {
                return Err(FatError::CadenaRota);
            }
            let lba = self.p.cluster_to_lba(cluster)?;
            let bytes = (n * bpc) as usize;
            self.s.leer(lba, &mut buf[..bytes])?;
            let util = bytes.min((e.size - hecho) as usize);
            usar(hecho, &buf[..util])?;
            hecho += util as u32;
            cluster = siguiente;
        }
        Ok(e.size)
    }
}

fn entrada(nombre: &[u8; 11], attr: u8, cluster: u32, tam: u32) -> [u8; ENTRADA] {
    let mut e = [0u8; ENTRADA];
    e[..11].copy_from_slice(nombre);
    e[11] = attr;
    // 1980-01-01: una fecha a cero es inválida y algún fsck protesta.
    e[16] = 0x21;
    e[18] = 0x21;
    e[24] = 0x21;
    e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    e[28..32].copy_from_slice(&tam.to_le_bytes());
    e
}
