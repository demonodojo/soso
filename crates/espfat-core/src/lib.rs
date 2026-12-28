//! Ficheros 8.3 de la raíz de una ESP (FAT16/FAT32), sin montarla.
//!
//! El kernel de soso no monta la ESP. Sobrescribe por LBA los ficheros 8.3 que
//! ya miden lo justo y son contiguos (`SOSOLOG.TXT`, `SOSOKRN.BIN`, …). Si uno
//! de esos huecos falta, mide otra cosa o está fragmentado, `asegurar_contiguo`
//! lo repone conservando el prefijo: es lo que permite actualizar una máquina
//! ya instalada sin el live. La misma lógica vale sobre el disco de arranque y
//! sobre el destino de una instalación, y se prueba en host.
//!
//! Entrega U2 de `docs/PLAN-ACTUALIZACIONES.md`.

#![cfg_attr(not(feature = "std"), no_std)]

pub const SECTOR: usize = 512;

/// Last cluster that made `sanear` fail with `CadenaRota`. Diagnostic only.
pub static SANEAR_LAST_CLUSTER: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
pub static SANEAR_LAST_DIR: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
pub static mut SANEAR_LAST_NAME: [u8; 11] = [0; 11];
const ENTRADA: usize = 32;
/// Marca de entrada de directorio borrada.
const BORRADA: u8 = 0xE5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatError {
    /// El medio falló al leer o escribir.
    Io,
    /// Sin firma 0x55AA o BPB incoherente.
    SinBpb,
    /// FAT con sector distinto de 512 u otra variante que no manejamos.
    NoSoportado,
    NoEncontrado,
    TamanoDistinto { esperado: u64, real: u64 },
    /// Los clusters no son consecutivos: sobrescribir por LBA destrozaría lo
    /// que haya en medio.
    Fragmentado,
    CadenaRota,
    /// No hay un run libre del tamaño pedido.
    SinEspacio,
    /// La raíz no tiene una entrada libre.
    RaizLlena,
}

/// Acceso por sectores al volumen. El llamante decide si son LBA absolutos o
/// relativos al inicio de la partición; aquí todo es relativo al volumen.
pub trait Sectores {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError>;
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), FatError>;
    /// Lo escrito hasta aquí tiene que sobrevivir a un corte de luz.
    fn vaciar(&mut self) -> Result<(), FatError> { Ok(()) }
}

/// Dónde empiezan los datos de un fichero contiguo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    /// LBA (relativo al volumen) del primer sector de datos.
    pub data_lba: u64,
    pub size: u32,
    pub cluster: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub bytes_per_sector: u16,
    pub sectors_per_cluster: u8,
    pub reserved_sectors: u16,
    pub num_fats: u8,
    pub root_entry_count: u16,
    pub sectors_per_fat: u32,
    pub root_cluster: u32,
    pub is_fat32: bool,
    pub total_sectors: u32,
}

impl Params {
    pub fn parse(sec: &[u8]) -> Result<Self, FatError> {
        if sec.len() < SECTOR || sec[510] != 0x55 || sec[511] != 0xAA {
            return Err(FatError::SinBpb);
        }
        let bytes_per_sector = u16::from_le_bytes([sec[11], sec[12]]);
        if bytes_per_sector as usize != SECTOR {
            return Err(FatError::NoSoportado);
        }
        let sectors_per_cluster = sec[13];
        if sectors_per_cluster == 0 {
            return Err(FatError::SinBpb);
        }
        let reserved_sectors = u16::from_le_bytes([sec[14], sec[15]]);
        let num_fats = sec[16];
        let root_entry_count = u16::from_le_bytes([sec[17], sec[18]]);
        let fat16_sectors = u16::from_le_bytes([sec[22], sec[23]]) as u32;
        let total_16 = u16::from_le_bytes([sec[19], sec[20]]) as u32;
        let total_32 = u32::from_le_bytes([sec[32], sec[33], sec[34], sec[35]]);
        let total = if total_16 != 0 { total_16 } else { total_32 };

        let (sectors_per_fat, root_cluster, is_fat32) = if root_entry_count == 0 {
            let spf = u32::from_le_bytes([sec[36], sec[37], sec[38], sec[39]]);
            let root = u32::from_le_bytes([sec[44], sec[45], sec[46], sec[47]]);
            if spf == 0 || root < 2 {
                return Err(FatError::SinBpb);
            }
            (spf, root, true)
        } else {
            if fat16_sectors == 0 {
                return Err(FatError::SinBpb);
            }
            (fat16_sectors, 0, false)
        };
        if num_fats == 0 || total == 0 || reserved_sectors == 0 {
            return Err(FatError::SinBpb);
        }
        Ok(Self {
            bytes_per_sector,
            sectors_per_cluster,
            reserved_sectors,
            num_fats,
            root_entry_count,
            sectors_per_fat,
            root_cluster,
            is_fat32,
            total_sectors: total,
        })
    }

    fn eoc(&self) -> u32 {
        if self.is_fat32 { 0x0FFF_FFFF } else { 0xFFFF }
    }

    fn bytes_por_cluster(&self) -> u32 {
        self.bytes_per_sector as u32 * self.sectors_per_cluster as u32
    }

    fn clusters_para(&self, size: u32) -> u32 {
        let b = self.bytes_por_cluster();
        if size == 0 || b == 0 { 0 } else { size.div_ceil(b) }
    }

    /// Clusters de datos direccionables. El primero es el 2.
    fn clusters_de_datos(&self) -> u32 {
        let data = self.data_start();
        if self.total_sectors as u64 <= data {
            return 0;
        }
        ((self.total_sectors as u64 - data) / self.sectors_per_cluster as u64) as u32
    }

    fn ultimo_cluster(&self) -> u32 {
        self.clusters_de_datos().saturating_add(1)
    }

    fn fin_de_cadena(&self, entrada: u32) -> bool {
        if self.is_fat32 {
            entrada >= 0x0FFF_FFF8
        } else {
            entrada >= 0xFFF8
        }
    }

    fn data_start(&self) -> u64 {
        let base = self.reserved_sectors as u64 + self.num_fats as u64 * self.sectors_per_fat as u64;
        if self.is_fat32 {
            base
        } else {
            base + (self.root_entry_count as u64 * ENTRADA as u64).div_ceil(SECTOR as u64)
        }
    }

    pub fn cluster_to_lba(&self, cluster: u32) -> Result<u64, FatError> {
        if cluster < 2 {
            SANEAR_LAST_CLUSTER.store(cluster, core::sync::atomic::Ordering::Relaxed);
            return Err(FatError::CadenaRota);
        }
        Ok(self.data_start() + (cluster - 2) as u64 * self.sectors_per_cluster as u64)
    }

    /// LBA y desplazamiento de la entrada de `cluster` en la copia `n` de la FAT.
    fn fat_pos(&self, copia: u8, cluster: u32) -> (u64, usize) {
        let ancho = if self.is_fat32 { 4u64 } else { 2 };
        let base = self.reserved_sectors as u64 + copia as u64 * self.sectors_per_fat as u64;
        let off = cluster as u64 * ancho;
        (base + off / SECTOR as u64, (off % SECTOR as u64) as usize)
    }
}

/// Dónde vive una entrada de directorio, para poder reescribirla.
#[derive(Clone, Copy, Debug)]
struct Entrada {
    lba: u64,
    off: usize,
    cluster: u32,
    size: u32,
}

pub struct Volumen<S: Sectores> {
    s: S,
    p: Params,
}

impl<S: Sectores> Volumen<S> {
    pub fn abrir(mut s: S) -> Result<Self, FatError> {
        let mut sec = [0u8; SECTOR];
        s.leer(0, &mut sec)?;
        let p = Params::parse(&sec)?;
        Ok(Self { s, p })
    }

    pub fn params(&self) -> &Params {
        &self.p
    }

    pub fn dispositivo(&mut self) -> &mut S {
        &mut self.s
    }

    /// Busca `NOMBRE.EXT` en la raíz y exige tamaño exacto y clusters
    /// consecutivos: se va a sobrescribir por LBA.
    pub fn localizar(
        &mut self,
        nombre: &[u8; 8],
        ext: &[u8; 3],
        tam: usize,
    ) -> Result<Slot, FatError> {
        let e = self.buscar(nombre, ext)?;
        if e.size as u64 != tam as u64 {
            return Err(FatError::TamanoDistinto {
                esperado: tam as u64,
                real: e.size as u64,
            });
        }
        if !self.contiguo(e.cluster, e.size)? {
            return Err(FatError::Fragmentado);
        }
        Ok(Slot {
            data_lba: self.p.cluster_to_lba(e.cluster)?,
            size: e.size,
            cluster: e.cluster,
        })
    }

    /// Read-only certificate for a preallocated root file before granting a
    /// restricted data writer. Unlike localizar, check FAT geometry, every
    /// mirrored FAT, incoming cluster links and directory aliases throughout
    /// the reachable tree. Bounded work/memory: unsupported or suspicious
    /// layouts fail closed rather than granting an approximate certificate.
    pub fn certificar_exclusivo(
        &mut self, nombre: &[u8; 8], ext: &[u8; 3], tam: usize, partition_sectors: u64,
    ) -> Result<Slot, FatError> {
        let p = self.p;
        let last = p.ultimo_cluster();
        let width = if p.is_fat32 { 4u64 } else { 2 };
        if !p.sectors_per_cluster.is_power_of_two()
            || p.sectors_per_cluster > 128 || p.num_fats > 2
            || p.total_sectors as u64 > partition_sectors
            || p.data_start() >= p.total_sectors as u64
            || last < 2 || last > 4_194_304
            || (!p.is_fat32 && last >= 0xfff0)
            || (last as u64 + 1) * width > p.sectors_per_fat as u64 * SECTOR as u64
            || (p.is_fat32 && !(2..=last).contains(&p.root_cluster))
            || tam == 0 || tam > u32::MAX as usize
        {
            return Err(FatError::NoSoportado);
        }
        let entry = self.buscar(nombre, ext)?;
        if entry.size as usize != tam {
            return Err(FatError::TamanoDistinto { esperado: tam as u64, real: entry.size as u64 });
        }
        let count = p.clusters_para(entry.size);
        let end = entry.cluster.checked_add(count).ok_or(FatError::CadenaRota)?;
        if entry.cluster < 2 || end <= entry.cluster || end - 1 > last {
            return Err(FatError::CadenaRota);
        }
        let owns = |cluster| (entry.cluster..end).contains(&cluster);
        // Sequential FAT scan with one cached sector per mirror. Checking
        // incoming references also catches chains beginning outside the slot.
        let mut caches = [FatCache::vacia(), FatCache::vacia()];
        for cluster in 2..=last {
            let value = self.leer_fat_copia_cache(0, &mut caches[0], cluster)?;
            for copy in 1..p.num_fats {
                if self.leer_fat_copia_cache(copy, &mut caches[copy as usize], cluster)? != value {
                    return Err(FatError::CadenaRota);
                }
            }
            if owns(cluster) {
                if cluster + 1 < end {
                    if value != cluster + 1 { return Err(FatError::Fragmentado); }
                } else if !p.fin_de_cadena(value) {
                    return Err(FatError::CadenaRota);
                }
            } else if owns(value) {
                return Err(FatError::CadenaRota);
            }
        }
        // FAT chains do not record directory-entry ownership. Walk every
        // reachable directory, including nested ones, checking start-cluster
        // aliases and duplicate target names. Limit directories and sectors
        // explicitly; the certificate is never issued on a partial scan.
        let mut dirs = [0u32; 128];
        dirs[0] = if p.is_fat32 { p.root_cluster } else { 0 };
        let mut queued = 1usize;
        let mut index = 0usize;
        let mut visited_sectors = 0u32;
        let mut target_seen = false;
        while index < queued {
            let mut cluster = dirs[index];
            let mut remaining = last;
            let mut logical_end = false;
            loop {
                let (lba, sectors) = if cluster == 0 && index == 0 && !p.is_fat32 {
                    (p.reserved_sectors as u64 + p.num_fats as u64 * p.sectors_per_fat as u64,
                     (p.root_entry_count as u64 * ENTRADA as u64).div_ceil(SECTOR as u64))
                } else {
                    if !(2..=last).contains(&cluster) || owns(cluster) || remaining == 0 {
                        return Err(FatError::CadenaRota);
                    }
                    remaining -= 1;
                    (p.cluster_to_lba(cluster)?, p.sectors_per_cluster as u64)
                };
                for sector in lba..lba + sectors {
                    visited_sectors = visited_sectors.checked_add(1).ok_or(FatError::NoSoportado)?;
                    if visited_sectors > 65_536 { return Err(FatError::NoSoportado); }
                    if logical_end { continue; }
                    let mut raw = [0u8; SECTOR];
                    self.s.leer(sector, &mut raw)?;
                    for (i, ent) in raw.chunks_exact(ENTRADA).enumerate() {
                        if ent[0] == 0 { logical_end = true; break; }
                        if ent[0] == BORRADA || ent[11] & 0x0f == 0x0f || ent[11] & 8 != 0 { continue; }
                        let lo = u16::from_le_bytes([ent[26], ent[27]]) as u32;
                        let hi = u16::from_le_bytes([ent[20], ent[21]]) as u32;
                        let first = (hi << 16) | lo;
                        let exact = index == 0 && sector == entry.lba && i * ENTRADA == entry.off;
                        if exact {
                            if target_seen || ent[11] & 0x10 != 0 || first != entry.cluster {
                                return Err(FatError::CadenaRota);
                            }
                            target_seen = true;
                        } else if owns(first) || (index == 0 && &ent[..8] == nombre && &ent[8..11] == ext) {
                            return Err(FatError::CadenaRota);
                        }
                        if ent[11] & 0x10 != 0 {
                            if &ent[..11] == b".          " || &ent[..11] == b"..         " { continue; }
                            if !(2..=last).contains(&first) || dirs[..queued].contains(&first) {
                                return Err(FatError::CadenaRota);
                            }
                            if queued == dirs.len() { return Err(FatError::NoSoportado); }
                            dirs[queued] = first;
                            queued += 1;
                        } else if first != 0 && !(2..=last).contains(&first) {
                            return Err(FatError::CadenaRota);
                        }
                    }
                }
                if cluster == 0 { break; }
                let next = self.leer_fat_copia_cache(0, &mut caches[0], cluster)?;
                if p.fin_de_cadena(next) { break; }
                cluster = next;
            }
            index += 1;
        }
        if !target_seen { return Err(FatError::CadenaRota); }
        Ok(Slot { data_lba: p.cluster_to_lba(entry.cluster)?, size: entry.size, cluster: entry.cluster })
    }

    /// Replace an existing certified file with an aligned, disjoint
    /// allocation on a disposable offline image. Host-only: this is NOT
    /// a crash-atomic FAT operation or an installed-disk write capability.
    /// On any error the entire output image must be discarded.
    #[cfg(feature = "std")]
    pub fn replace_aligned_offline(
        &mut self, nombre: &[u8; 8], ext: &[u8; 3], old_size: usize,
        data: &[u8], partition_first: u64, partition_sectors: u64,
        alignment_sectors: u64,
    ) -> Result<Slot, FatError> {
        if alignment_sectors == 0 || !alignment_sectors.is_power_of_two()
            || data.is_empty() || data.len() > u32::MAX as usize
            || data.len() % SECTOR != 0
            || (data.len() / SECTOR) as u64 % alignment_sectors != 0
            || partition_first.checked_add(partition_sectors).is_none()
        { return Err(FatError::NoSoportado); }
        let old = self.certificar_exclusivo(nombre, ext, old_size, partition_sectors)?;
        let entry = self.buscar(nombre, ext)?;
        let count = self.p.clusters_para(data.len() as u32);
        let last = self.p.ultimo_cluster();
        if count == 0 || count > last - 1 { return Err(FatError::SinEspacio); }
        let mut cache = FatCache::vacia();
        let mut run = 0u32;
        let mut start = 0u32;
        let mut found = None;
        for cluster in 2..=last {
            if self.leer_fat_cache(&mut cache, cluster)? != 0 {
                run = 0;
                continue;
            }
            if run == 0 {
                let absolute = partition_first.checked_add(self.p.cluster_to_lba(cluster)?)
                    .ok_or(FatError::NoSoportado)?;
                if absolute % alignment_sectors != 0 { continue; }
                start = cluster;
            }
            run += 1;
            if run == count { found = Some(start); break; }
        }
        let start = found.ok_or(FatError::SinEspacio)?;
        // Keep the old allocation until the new directory reference is
        // certified. Detect aliases into the new allocation before touching
        // its data; any intermediate failure invalidates the disposable copy.
        self.marcar_cadena(start, count)?;
        self.fijar_entrada(&entry, start, data.len() as u32)?;
        let slot = self.certificar_exclusivo(nombre, ext, data.len(), partition_sectors)?;
        if slot.cluster != start || (partition_first + slot.data_lba) % alignment_sectors != 0 {
            return Err(FatError::CadenaRota);
        }
        self.escribir_en_run(start, 0, data)?;
        let mut sector = [0u8; SECTOR];
        for (i, expected) in data.chunks_exact(SECTOR).enumerate() {
            self.s.leer(slot.data_lba + i as u64, &mut sector)?;
            if sector != expected { return Err(FatError::Io); }
        }
        self.liberar_cadena(old.cluster)?;
        self.certificar_exclusivo(nombre, ext, data.len(), partition_sectors)
    }

    /// Directory size only, even when the first cluster is invalid.
    /// A damaged newer allocation must not look absent to a legacy
    /// provisioning path. This grants no authority to read or write data.
    pub fn tamano_declarado(&mut self, nombre: &[u8;8], ext: &[u8;3])
        -> Result<u32, FatError>
    {
        self.buscar(nombre, ext).map(|e| e.size)
    }

    /// Igual, pero sin exigir un tamaño concreto.
    pub fn localizar_cualquiera(
        &mut self,
        nombre: &[u8; 8],
        ext: &[u8; 3],
    ) -> Result<Slot, FatError> {
        let e = self.buscar(nombre, ext)?;
        Ok(Slot {
            data_lba: self.p.cluster_to_lba(e.cluster)?,
            size: e.size,
            cluster: e.cluster,
        })
    }

    pub fn existe(&mut self, nombre: &[u8; 8], ext: &[u8; 3]) -> bool {
        self.buscar(nombre, ext).is_ok()
    }

    /// Deja `NOMBRE.EXT` en la raíz con tamaño exacto y clusters consecutivos.
    ///
    /// Si ya está así, no lo toca. Si existe, conserva el prefijo (la copia del
    /// kernel, cuando el hueco se había recortado) y crece in situ si los
    /// clusters siguientes están libres; si no, lo reubica a un run contiguo.
    /// Si no existe, lo crea a ceros. El resto del hueco nuevo queda a ceros,
    /// para que una restauración que mire el último byte distinto no se lleve
    /// basura de detrás.
    pub fn asegurar_contiguo(
        &mut self,
        nombre: &[u8; 8],
        ext: &[u8; 3],
        tam: u32,
    ) -> Result<Slot, FatError> {
        if tam == 0 {
            return Err(FatError::NoSoportado);
        }
        let necesarios = self.p.clusters_para(tam);
        if necesarios == 0 || self.p.ultimo_cluster() < 2 + necesarios - 1 {
            return Err(FatError::SinEspacio);
        }

        if let Ok(e) = self.buscar(nombre, ext) {
            let (n, contiguo) = self.resumen_cadena(e.cluster)?;
            if e.size == tam && contiguo && n == necesarios {
                return self.localizar(nombre, ext, tam as usize);
            }
            if contiguo && n >= necesarios {
                if n > necesarios {
                    self.cortar_cadena(e.cluster, necesarios)?;
                }
                if e.size < tam {
                    self.rellenar(e.cluster, e.size, tam)?;
                }
                self.fijar_entrada(&e, e.cluster, tam)?;
                return self.localizar(nombre, ext, tam as usize);
            }
            if contiguo && n < necesarios && self.siguientes_libres(e.cluster + n, necesarios - n)? {
                self.marcar_cadena(e.cluster, necesarios)?;
                self.rellenar(e.cluster, e.size, tam)?;
                self.fijar_entrada(&e, e.cluster, tam)?;
                return self.localizar(nombre, ext, tam as usize);
            }
            let destino = self.buscar_run(necesarios)?.ok_or(FatError::SinEspacio)?;
            self.marcar_cadena(destino, necesarios)?;
            let copiar = e.size.min(tam);
            if copiar > 0 && e.cluster >= 2 {
                self.copiar(e.cluster, destino, copiar)?;
            }
            if copiar < tam {
                self.rellenar(destino, copiar, tam)?;
            }
            if e.cluster >= 2 {
                self.liberar_cadena(e.cluster)?;
            }
            self.fijar_entrada(&e, destino, tam)?;
            return self.localizar(nombre, ext, tam as usize);
        }

        /* El hueco de directorio va **antes** de elegir el run de datos:
         * ampliar la raíz consume un clúster, y si se elige primero el del
         * fichero ambos acaban apuntando al mismo sitio (fichero enlazado con
         * el directorio). */
        let (lba, off) = self.hueco_directorio()?;
        let destino = self.buscar_run(necesarios)?.ok_or(FatError::SinEspacio)?;
        self.marcar_cadena(destino, necesarios)?;
        self.rellenar(destino, 0, tam)?;
        self.crear_entrada(lba, off, nombre, ext, destino, tam)?;
        self.localizar(nombre, ext, tam as usize)
    }

    /// `existe` bajando por subdirectorios.
    pub fn existe_en(&mut self, dir: &[[u8; 8]], nombre: &[u8; 8], ext: &[u8; 3]) -> bool {
        self.buscar_en(dir, nombre, ext).is_ok()
    }

    /// Bytes libres: en total y en el mayor tramo seguido.
    pub fn espacio_libre(&mut self) -> Result<(u64, u64), FatError> {
        let mut cache = FatCache::vacia();
        let (mut total, mut tramo, mut mayor) = (0u64, 0u64, 0u64);
        for c in 2..=self.p.ultimo_cluster() {
            if self.leer_fat_cache(&mut cache, c)? == 0 {
                total += 1;
                tramo += 1;
                mayor = mayor.max(tramo);
            } else {
                tramo = 0;
            }
        }
        let b = self.p.bytes_por_cluster() as u64;
        Ok((total * b, mayor * b))
    }

    /// Deja `NOMBRE.EXT` con exactamente `data`, de modo que un corte en
    /// cualquier punto conserve el contenido anterior entero o el nuevo entero.
    ///
    /// Lo nuevo se escribe en clusters libres y se relee; sólo entonces un
    /// único sector de directorio pasa a señalarlo. `dir` baja por
    /// subdirectorios, donde el fichero tiene que existir ya. `alinear` es el
    /// primer sector absoluto de la partición: pide datos alineados a 4 KiB.
    /// Devuelve si hubo que escribir. Los clusters de antes quedan marcados y
    /// sin dueño: nada se escribe tras publicar, y los recoge `sanear`, que
    /// hay que llamar también antes por si un intento anterior se cortó.
    pub fn publicar(
        &mut self,
        dir: &[[u8; 8]],
        nombre: &[u8; 8],
        ext: &[u8; 3],
        data: &[u8],
        alinear: Option<u64>,
    ) -> Result<bool, FatError> {
        let tam = u32::try_from(data.len()).map_err(|_| FatError::NoSoportado)?;
        let n = self.p.clusters_para(tam);
        if n == 0 {
            return Err(FatError::NoSoportado);
        }
        let anterior = match self.buscar_en(dir, nombre, ext) {
            Ok(e) => Some(e),
            Err(FatError::NoEncontrado) if dir.is_empty() => None,
            Err(e) => return Err(e),
        };
        if let Some(e) = anterior {
            let sitio = e.cluster >= 2 && self.contiguo(e.cluster, e.size)?
                && alinear.is_none_or(|p| self.p.cluster_to_lba(e.cluster).is_ok_and(|l| (p + l) % 8 == 0));
            if e.size == tam && sitio && self.iguales(e.cluster, data)? {
                return Ok(false);
            }
        }
        // El hueco de directorio, antes que los datos: puede gastar un cluster.
        let nueva = match anterior {
            None => Some(self.hueco_directorio()?),
            Some(_) => None,
        };
        let destino = self.buscar_tramo(n, alinear)?.ok_or(FatError::SinEspacio)?;
        self.marcar_cadena(destino, n)?;
        let base = self.p.cluster_to_lba(destino)?;
        let enteros = data.len() / SECTOR * SECTOR;
        if enteros > 0 {
            self.s.escribir(base, &data[..enteros])?;
        }
        if enteros < data.len() {
            let mut sec = [0u8; SECTOR];
            sec[..data.len() - enteros].copy_from_slice(&data[enteros..]);
            self.s.escribir(base + (enteros / SECTOR) as u64, &sec)?;
        }
        self.s.vaciar()?;
        if !self.iguales(destino, data)? {
            return Err(FatError::Io);
        }
        match (anterior, nueva) {
            (Some(e), _) => self.fijar_entrada(&e, destino, tam)?,
            (None, Some((lba, off))) => self.crear_entrada(lba, off, nombre, ext, destino, tam)?,
            (None, None) => return Err(FatError::NoSoportado),
        }
        self.s.vaciar()?;
        Ok(true)
    }

    /// Reserva `NOMBRE.EXT` en la raíz, seguido y con el contenido sin definir.
    /// Un corte lo deja sin crear, con clusters perdidos para `sanear`.
    pub fn reservar(&mut self, nombre: &[u8; 8], ext: &[u8; 3], tam: u32) -> Result<Slot, FatError> {
        match self.localizar(nombre, ext, tam as usize) {
            Err(FatError::NoEncontrado) => {}
            otro => return otro,
        }
        let (lba, off) = self.hueco_directorio()?;
        let n = self.p.clusters_para(tam);
        let destino = self.buscar_run(n)?.ok_or(FatError::SinEspacio)?;
        self.marcar_cadena(destino, n)?;
        self.s.vaciar()?;
        self.crear_entrada(lba, off, nombre, ext, destino, tam)?;
        self.s.vaciar()?;
        self.localizar(nombre, ext, tam as usize)
    }

    fn iguales(&mut self, cluster: u32, data: &[u8]) -> Result<bool, FatError> {
        let base = self.p.cluster_to_lba(cluster)?;
        let mut sec = [0u8; SECTOR];
        for (i, trozo) in data.chunks(SECTOR).enumerate() {
            self.s.leer(base + i as u64, &mut sec)?;
            if &sec[..trozo.len()] != trozo {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn buscar_tramo(&mut self, n: u32, alinear: Option<u64>) -> Result<Option<u32>, FatError> {
        let Some(particion) = alinear else { return self.buscar_run(n) };
        let mut cache = FatCache::vacia();
        let (mut inicio, mut run) = (0, 0);
        for c in 2..=self.p.ultimo_cluster() {
            if self.leer_fat_cache(&mut cache, c)? != 0 {
                run = 0;
                continue;
            }
            if run == 0 {
                if (particion + self.p.cluster_to_lba(c)?) % 8 != 0 { continue; }
                inicio = c;
            }
            run += 1;
            if run == n { return Ok(Some(inicio)); }
        }
        Ok(None)
    }

    /// Bytes de mapa que necesita `sanear` en este volumen.
    pub fn bytes_mapa(&self) -> usize {
        self.p.ultimo_cluster() as usize / 8 + 1
    }

    /// Repara lo que deja un corte: copias de la FAT distintas (manda la
    /// primera, que es la que se lee) y clusters reservados a los que no llega
    /// ningún fichero. `mapa` es memoria de trabajo. Si el árbol no se puede
    /// recorrer entero, o dos ficheros comparten clusters, no escribe nada.
    /// Devuelve cuántos sectores de FAT cambió.
    pub fn sanear(&mut self, mapa: &mut [u8]) -> Result<u32, FatError> {
        if mapa.len() < self.bytes_mapa() {
            return Err(FatError::NoSoportado);
        }
        mapa.fill(0);
        let mut dirs = [0u32; 128];
        let (mut nd, mut i) = (1usize, 0usize);
        if self.p.is_fat32 {
            dirs[0] = self.p.root_cluster;
            self.marcar_usados(self.p.root_cluster, mapa)?;
        }
        while i < nd {
            let mut cluster = dirs[i];
            'dir: loop {
                let (lba, sectores) = if cluster == 0 {
                    (self.p.reserved_sectors as u64 + self.p.num_fats as u64 * self.p.sectors_per_fat as u64,
                        (self.p.root_entry_count as u64 * ENTRADA as u64).div_ceil(SECTOR as u64))
                } else {
                    match self.p.cluster_to_lba(cluster) {
                        Ok(l) => (l, self.p.sectors_per_cluster as u64),
                        Err(_) => break 'dir,
                    }
                };
                for s in 0..sectores {
                    let mut sec = [0u8; SECTOR];
                    self.s.leer(lba + s, &mut sec)?;
                    for ent in sec.chunks(ENTRADA) {
                        if ent[0] == 0 { break 'dir; }
                        if ent[0] == BORRADA || ent[0] == b'.' || ent[11] & 0x08 != 0 { continue; }
                        let c = (u16::from_le_bytes([ent[20], ent[21]]) as u32) << 16
                            | u16::from_le_bytes([ent[26], ent[27]]) as u32;
                        let es_dir = ent[11] & 0x10 != 0;
                        if c == 0 && !es_dir { continue; }
                        // Ignore directory entries that point outside the data
                        // region: a classic ESP may carry stale or corrupt
                        // entries. They do not own any cluster.
                        if c < 2 || c > self.p.ultimo_cluster() {
                            continue;
                        }
                        SANEAR_LAST_CLUSTER.store(c, core::sync::atomic::Ordering::Relaxed);
                        SANEAR_LAST_DIR.store(cluster, core::sync::atomic::Ordering::Relaxed);
                        unsafe { SANEAR_LAST_NAME.copy_from_slice(&ent[0..11]); }
                        self.marcar_usados(c, mapa)?;
                        if es_dir {
                            *dirs.get_mut(nd).ok_or(FatError::NoSoportado)? = c;
                            nd += 1;
                        }
                    }
                }
                if cluster == 0 { break; }
                // `marcar_usados` ya recorrió la cadena: acaba bien.
                let sig = self.leer_fat(cluster)?;
                if self.p.fin_de_cadena(sig) { break; }
                if sig < 2 || sig > self.p.ultimo_cluster() { break; }
                cluster = sig;
            }
            i += 1;
        }
        let ancho = if self.p.is_fat32 { 4 } else { 2 };
        let por_sector = (SECTOR / ancho) as u32;
        let ultimo = self.p.ultimo_cluster();
        let mut cambiados = 0;
        for n in 0..=ultimo / por_sector {
            let mut sec = [0u8; SECTOR];
            self.s.leer(self.p.fat_pos(0, n * por_sector).0, &mut sec)?;
            let leido = sec;
            for c in (n * por_sector).max(2)..=((n + 1) * por_sector - 1).min(ultimo) {
                if mapa[c as usize / 8] & (1 << (c % 8)) != 0 { continue; }
                let off = self.p.fat_pos(0, c).1;
                if self.p.is_fat32 {
                    let v = u32::from_le_bytes([sec[off], sec[off + 1], sec[off + 2], sec[off + 3]]);
                    if v & 0x0FFF_FFFF != 0x0FFF_FFF7 {
                        sec[off..off + 4].copy_from_slice(&(v & 0xF000_0000).to_le_bytes());
                    }
                } else if sec[off..off + 2] != 0xFFF7u16.to_le_bytes() {
                    sec[off..off + 2].fill(0);
                }
            }
            for copia in 0..self.p.num_fats {
                let lba = self.p.fat_pos(copia, n * por_sector).0;
                let mut hay = leido;
                if copia > 0 { self.s.leer(lba, &mut hay)?; }
                if hay != sec {
                    self.s.escribir(lba, &sec)?;
                    cambiados += 1;
                }
            }
        }
        if cambiados > 0 { self.s.vaciar()?; }
        Ok(cambiados)
    }

    fn marcar_usados(&mut self, inicio: u32, mapa: &mut [u8]) -> Result<(), FatError> {
        if inicio < 2 || inicio > self.p.ultimo_cluster() { return Ok(()); }
        let mut cache = FatCache::vacia();
        let mut c = inicio;
        loop {
            // Fuera de rango, o ya de otro (o de un ciclo).
            if c < 2 || c > self.p.ultimo_cluster() || mapa[c as usize / 8] & (1 << (c % 8)) != 0 {
                SANEAR_LAST_CLUSTER.store(c, core::sync::atomic::Ordering::Relaxed);
                return Err(FatError::CadenaRota);
            }
            mapa[c as usize / 8] |= 1 << (c % 8);
            let sig = self.leer_fat_cache(&mut cache, c)?;
            if self.p.fin_de_cadena(sig) { return Ok(()); }
            c = sig;
        }
    }

    /// Borra `NOMBRE.EXT` de verdad: marca la entrada de directorio y libera su
    /// cadena en **todas** las copias de la FAT.
    ///
    /// El orden importa y no es el intuitivo. Se marca primero la entrada y
    /// después se libera la cadena: si el corte llega en medio quedan clusters
    /// perdidos, que es un desperdicio que cualquier `fsck` recoge. Al revés
    /// —liberar antes— quedaría una entrada viva apuntando a clusters ya
    /// libres, y la siguiente escritura del firmware los reutilizaría dejando
    /// dos ficheros enlazados sobre los mismos datos.
    ///
    /// Poner ceros en el contenido **no** es borrar: la entrada seguiría ahí y
    /// `SOSOLOG.TXT` seguiría existiendo en la instalación.
    pub fn borrar(&mut self, nombre: &[u8; 8], ext: &[u8; 3]) -> Result<(), FatError> {
        let e = self.buscar(nombre, ext)?;

        let mut sec = [0u8; SECTOR];
        self.s.leer(e.lba, &mut sec)?;
        sec[e.off] = BORRADA;
        self.s.escribir(e.lba, &sec)?;

        if e.cluster >= 2 {
            self.liberar_cadena(e.cluster)?;
        }
        Ok(())
    }

    fn liberar_cadena(&mut self, inicio: u32) -> Result<(), FatError> {
        let mut cluster = inicio;
        // Cota dura: un FAT corrupto con un ciclo no puede dejarnos girando.
        let max = self.p.sectors_per_fat as u64 * SECTOR as u64 / 2;
        let mut vueltas = 0u64;
        loop {
            let siguiente = self.leer_fat(cluster)?;
            self.escribir_fat(cluster, 0)?;
            if self.p.fin_de_cadena(siguiente) || siguiente < 2 {
                return Ok(());
            }
            cluster = siguiente;
            vueltas += 1;
            if vueltas > max {
                return Err(FatError::CadenaRota);
            }
        }
    }

    fn leer_fat(&mut self, cluster: u32) -> Result<u32, FatError> {
        let (lba, off) = self.p.fat_pos(0, cluster);
        let mut sec = [0u8; SECTOR];
        self.s.leer(lba, &mut sec)?;
        Ok(if self.p.is_fat32 {
            u32::from_le_bytes([sec[off], sec[off + 1], sec[off + 2], sec[off + 3]]) & 0x0FFF_FFFF
        } else {
            u16::from_le_bytes([sec[off], sec[off + 1]]) as u32
        })
    }

    /// Escribe la entrada en **todas** las copias de la FAT: el firmware UEFI
    /// puede leer cualquiera de ellas, y dejarlas discordantes es pedirle a la
    /// siguiente máquina que elija cuál se cree.
    fn escribir_fat(&mut self, cluster: u32, valor: u32) -> Result<(), FatError> {
        for copia in 0..self.p.num_fats {
            let (lba, off) = self.p.fat_pos(copia, cluster);
            let mut sec = [0u8; SECTOR];
            self.s.leer(lba, &mut sec)?;
            if self.p.is_fat32 {
                // Los 4 bits altos son reservados: se conservan.
                let previo =
                    u32::from_le_bytes([sec[off], sec[off + 1], sec[off + 2], sec[off + 3]]);
                let nuevo = (previo & 0xF000_0000) | (valor & 0x0FFF_FFFF);
                sec[off..off + 4].copy_from_slice(&nuevo.to_le_bytes());
            } else {
                sec[off..off + 2].copy_from_slice(&(valor as u16).to_le_bytes());
            }
            self.s.escribir(lba, &sec)?;
        }
        Ok(())
    }

    fn contiguo(&mut self, inicio: u32, size: u32) -> Result<bool, FatError> {
        let por_cluster = self.p.bytes_per_sector as u64 * self.p.sectors_per_cluster as u64;
        let necesarios = (size as u64).div_ceil(por_cluster) as u32;
        if necesarios == 0 {
            return Ok(false);
        }
        let mut cluster = inicio;
        // Un hueco de 64 MiB son 131072 clusters: sin caché, otras tantas
        // lecturas de USB en cada arranque.
        let mut cache = FatCache::vacia();
        for i in 0..necesarios {
            let siguiente = self.leer_fat_cache(&mut cache, cluster)?;
            if i + 1 < necesarios {
                if siguiente != cluster + 1 {
                    return Ok(false);
                }
                cluster = siguiente;
            } else if !self.p.fin_de_cadena(siguiente) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn resumen_cadena(&mut self, inicio: u32) -> Result<(u32, bool), FatError> {
        if inicio < 2 {
            return Err(FatError::CadenaRota);
        }
        let mut c = inicio;
        let mut n = 0u32;
        let mut contiguo = true;
        let tope = self.p.clusters_de_datos().saturating_add(2);
        let mut cache = FatCache::vacia();
        loop {
            n += 1;
            if n > tope {
                return Err(FatError::CadenaRota);
            }
            let sig = self.leer_fat_cache(&mut cache, c)?;
            if self.p.fin_de_cadena(sig) {
                return Ok((n, contiguo));
            }
            if sig != c + 1 {
                contiguo = false;
            }
            if sig < 2 {
                return Err(FatError::CadenaRota);
            }
            c = sig;
        }
    }

    fn siguientes_libres(&mut self, inicio: u32, n: u32) -> Result<bool, FatError> {
        if n == 0 {
            return Ok(true);
        }
        let mut cache = FatCache::vacia();
        for i in 0..n {
            let c = inicio + i;
            if c < 2 || c > self.p.ultimo_cluster() {
                return Ok(false);
            }
            if self.leer_fat_cache(&mut cache, c)? != 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn buscar_run(&mut self, n: u32) -> Result<Option<u32>, FatError> {
        if n == 0 {
            return Ok(None);
        }
        let ultimo = self.p.ultimo_cluster();
        if ultimo < 2 || n > ultimo - 1 {
            return Ok(None);
        }
        let mut cache = FatCache::vacia();
        let mut c = 2u32;
        loop {
            if c > ultimo || ultimo - c + 1 < n {
                return Ok(None);
            }
            let mut libre = true;
            for i in 0..n {
                if self.leer_fat_cache(&mut cache, c + i)? != 0 {
                    libre = false;
                    c = c.saturating_add(i + 1);
                    break;
                }
            }
            if libre {
                return Ok(Some(c));
            }
        }
    }

    /// Enlaza `n` clusters seguidos. De atrás hacia delante, para que un corte
    /// deje una cadena bien terminada, y con una escritura por sector de FAT:
    /// un hueco de 64 MiB son más de cien mil clusters.
    fn marcar_cadena(&mut self, inicio: u32, n: u32) -> Result<(), FatError> {
        if n == 0 {
            return Err(FatError::CadenaRota);
        }
        let ancho = if self.p.is_fat32 { 4 } else { 2 };
        let por_sector = (SECTOR / ancho) as u32;
        let ultimo = inicio + n - 1;
        for copia in 0..self.p.num_fats {
            let mut hasta = ultimo;
            loop {
                let desde = inicio.max(hasta / por_sector * por_sector);
                let (lba, _) = self.p.fat_pos(copia, desde);
                let mut sec = [0u8; SECTOR];
                self.s.leer(lba, &mut sec)?;
                for c in desde..=hasta {
                    let off = self.p.fat_pos(copia, c).1;
                    let sig = if c == ultimo { self.p.eoc() } else { c + 1 };
                    if self.p.is_fat32 {
                        // Los 4 bits altos son reservados: se conservan.
                        let previo = u32::from_le_bytes([sec[off], sec[off + 1], sec[off + 2], sec[off + 3]]);
                        let nuevo = (previo & 0xF000_0000) | (sig & 0x0FFF_FFFF);
                        sec[off..off + 4].copy_from_slice(&nuevo.to_le_bytes());
                    } else {
                        sec[off..off + 2].copy_from_slice(&(sig as u16).to_le_bytes());
                    }
                }
                self.s.escribir(lba, &sec)?;
                if desde == inicio {
                    break;
                }
                hasta = desde - 1;
            }
        }
        Ok(())
    }

    fn cortar_cadena(&mut self, inicio: u32, quedar: u32) -> Result<(), FatError> {
        if quedar == 0 {
            return Err(FatError::CadenaRota);
        }
        let mut c = inicio;
        for i in 0..quedar {
            let sig = self.leer_fat(c)?;
            if i + 1 == quedar {
                self.escribir_fat(c, self.p.eoc())?;
                if sig >= 2 && !self.p.fin_de_cadena(sig) {
                    self.liberar_cadena(sig)?;
                }
                return Ok(());
            }
            if sig < 2 || self.p.fin_de_cadena(sig) {
                return Err(FatError::CadenaRota);
            }
            c = sig;
        }
        Ok(())
    }

    /// Ceros en un run contiguo que empieza en `cluster`, del byte `desde` al
    /// `hasta` (exclusivo). Los tramos alineados van en lotes: un sector por
    /// llamada haría del hueco de 64 MiB cien mil escrituras en el arranque.
    fn rellenar(&mut self, cluster: u32, desde: u32, hasta: u32) -> Result<(), FatError> {
        if desde >= hasta {
            return Ok(());
        }
        const LOTE: usize = 16 * 1024;
        let ceros = [0u8; LOTE];
        let base = self.p.cluster_to_lba(cluster)?;
        let mut off = desde;
        if off % SECTOR as u32 != 0 {
            let sec_off = (off as usize) % SECTOR;
            let lba = base + off as u64 / SECTOR as u64;
            let n = ((hasta - off) as usize).min(SECTOR - sec_off);
            let mut sec = [0u8; SECTOR];
            self.s.leer(lba, &mut sec)?;
            sec[sec_off..sec_off + n].fill(0);
            self.s.escribir(lba, &sec)?;
            off += n as u32;
        }
        while hasta.saturating_sub(off) >= SECTOR as u32 {
            let n = ((hasta - off) as usize).min(LOTE) / SECTOR * SECTOR;
            self.s.escribir(base + off as u64 / SECTOR as u64, &ceros[..n])?;
            off += n as u32;
        }
        if off < hasta {
            let lba = base + off as u64 / SECTOR as u64;
            let n = (hasta - off) as usize;
            let mut sec = [0u8; SECTOR];
            self.s.leer(lba, &mut sec)?;
            sec[..n].fill(0);
            self.s.escribir(lba, &sec)?;
        }
        Ok(())
    }

    fn copiar(&mut self, origen: u32, destino: u32, nbytes: u32) -> Result<(), FatError> {
        let mut quedan = nbytes;
        let mut src = origen;
        let mut dst_off = 0u32;
        let nsec = self.p.sectors_per_cluster as u64;
        while quedan > 0 {
            let lba = self.p.cluster_to_lba(src)?;
            for s in 0..nsec {
                if quedan == 0 {
                    break;
                }
                let mut sec = [0u8; SECTOR];
                self.s.leer(lba + s, &mut sec)?;
                let n = quedan.min(SECTOR as u32);
                self.escribir_en_run(destino, dst_off, &sec[..n as usize])?;
                dst_off += n;
                quedan -= n;
            }
            if quedan == 0 {
                break;
            }
            let sig = self.leer_fat(src)?;
            if sig < 2 || self.p.fin_de_cadena(sig) {
                return Err(FatError::CadenaRota);
            }
            src = sig;
        }
        Ok(())
    }

    fn escribir_en_run(&mut self, cluster: u32, offset: u32, data: &[u8]) -> Result<(), FatError> {
        let bpc = self.p.bytes_por_cluster();
        let mut escrito = 0usize;
        while escrito < data.len() {
            let pos = offset + escrito as u32;
            let cual = cluster + pos / bpc;
            let dentro = pos % bpc;
            let lba = self.p.cluster_to_lba(cual)? + (dentro / SECTOR as u32) as u64;
            let sec_off = (dentro % SECTOR as u32) as usize;
            let n = (data.len() - escrito).min(SECTOR - sec_off);
            let mut sec = [0u8; SECTOR];
            if sec_off != 0 || n < SECTOR {
                self.s.leer(lba, &mut sec)?;
            }
            sec[sec_off..sec_off + n].copy_from_slice(&data[escrito..escrito + n]);
            self.s.escribir(lba, &sec)?;
            escrito += n;
        }
        Ok(())
    }

    fn fijar_entrada(&mut self, e: &Entrada, cluster: u32, size: u32) -> Result<(), FatError> {
        let mut sec = [0u8; SECTOR];
        self.s.leer(e.lba, &mut sec)?;
        let ent = &mut sec[e.off..e.off + ENTRADA];
        ent[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        ent[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        ent[28..32].copy_from_slice(&size.to_le_bytes());
        self.s.escribir(e.lba, &sec)
    }

    fn crear_entrada(
        &mut self,
        lba: u64,
        off: usize,
        nombre: &[u8; 8],
        ext: &[u8; 3],
        cluster: u32,
        size: u32,
    ) -> Result<(), FatError> {
        let mut sec = [0u8; SECTOR];
        self.s.leer(lba, &mut sec)?;
        let ent = &mut sec[off..off + ENTRADA];
        ent.fill(0);
        ent[0..8].copy_from_slice(nombre);
        ent[8..11].copy_from_slice(ext);
        ent[11] = 0x20;
        ent[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        ent[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        ent[28..32].copy_from_slice(&size.to_le_bytes());
        self.s.escribir(lba, &sec)
    }

    fn hueco_directorio(&mut self) -> Result<(u64, usize), FatError> {
        if self.p.is_fat32 {
            let mut cluster = self.p.root_cluster;
            let mut vueltas = 0u32;
            loop {
                let lba = self.p.cluster_to_lba(cluster)?;
                for c in 0..self.p.sectors_per_cluster as u64 {
                    if let Some(off) = self.entrada_libre(lba + c)? {
                        return Ok((lba + c, off));
                    }
                }
                let siguiente = self.leer_fat(cluster)?;
                if self.p.fin_de_cadena(siguiente) || siguiente < 2 {
                    /* Linux `fat_add_cluster` (fs/fat/inode.c): un directorio
                     * lleno se amplía con un clúster más, no se da por
                     * perdido. Rendirse aquí dejaba una ESP con la raíz llena
                     * —aunque fuera de entradas inservibles— sin poder reponer
                     * `SOSOKRN.MET` ni ningún otro hueco de la transacción. */
                    let nuevo = self.buscar_run(1)?.ok_or(FatError::SinEspacio)?;
                    /* A ceros primero, luego la cadena y por último el enlace:
                     * un corte en cualquier punto deja como mucho un clúster
                     * perdido (lo recoge `fsck`), nunca un directorio con
                     * entradas basura ni un enlace a un clúster libre. */
                    self.rellenar(nuevo, 0, self.p.bytes_por_cluster())?;
                    self.marcar_cadena(nuevo, 1)?;
                    self.s.vaciar()?;
                    self.escribir_fat(cluster, nuevo)?;
                    return Ok((self.p.cluster_to_lba(nuevo)?, 0));
                }
                cluster = siguiente;
                vueltas += 1;
                if vueltas > 1 << 16 {
                    return Err(FatError::CadenaRota);
                }
            }
        } else {
            let sectores = (self.p.root_entry_count as u64 * ENTRADA as u64).div_ceil(SECTOR as u64);
            let root_lba = self.p.reserved_sectors as u64
                + self.p.num_fats as u64 * self.p.sectors_per_fat as u64;
            for s in 0..sectores {
                if let Some(off) = self.entrada_libre(root_lba + s)? {
                    return Ok((root_lba + s, off));
                }
            }
            Err(FatError::RaizLlena)
        }
    }

    /// Primera entrada borrada o el fin del directorio (`0x00`) en este sector.
    /// `None` si el sector está lleno de entradas vivas y hay que seguir.
    fn entrada_libre(&mut self, lba: u64) -> Result<Option<usize>, FatError> {
        let mut sec = [0u8; SECTOR];
        self.s.leer(lba, &mut sec)?;
        for (i, ent) in sec.chunks(ENTRADA).enumerate() {
            if ent[0] == 0x00 || ent[0] == BORRADA {
                return Ok(Some(i * ENTRADA));
            }
        }
        Ok(None)
    }

    fn leer_fat_cache(&mut self, cache: &mut FatCache, cluster: u32) -> Result<u32, FatError> {
        self.leer_fat_copia_cache(0, cache, cluster)
    }

    fn leer_fat_copia_cache(&mut self, copy: u8, cache: &mut FatCache, cluster: u32) -> Result<u32, FatError> {
        let (lba, off) = self.p.fat_pos(copy, cluster);
        if !cache.valida || cache.lba != lba {
            self.s.leer(lba, &mut cache.sec)?;
            cache.lba = lba;
            cache.valida = true;
        }
        Ok(if self.p.is_fat32 {
            u32::from_le_bytes([
                cache.sec[off],
                cache.sec[off + 1],
                cache.sec[off + 2],
                cache.sec[off + 3],
            ]) & 0x0FFF_FFFF
        } else {
            u16::from_le_bytes([cache.sec[off], cache.sec[off + 1]]) as u32
        })
    }

    /// Busca en un directorio que ocupa clusters: un subdirectorio, o la raíz
    /// de FAT32.
    fn buscar_desde(&mut self, inicio: u32, nombre: &[u8; 8], ext: &[u8; 3]) -> Result<Entrada, FatError> {
        let mut cluster = inicio;
        let mut vueltas = 0u32;
        loop {
            let lba = self.p.cluster_to_lba(cluster)?;
            for c in 0..self.p.sectors_per_cluster as u64 {
                match self.escanear(lba + c, nombre, ext)? {
                    Escaneo::Encontrada(e) => return Ok(e),
                    Escaneo::Fin => return Err(FatError::NoEncontrado),
                    Escaneo::Sigue => {}
                }
            }
            let siguiente = self.leer_fat(cluster)?;
            if self.p.fin_de_cadena(siguiente) || siguiente < 2 {
                return Err(FatError::NoEncontrado);
            }
            cluster = siguiente;
            vueltas += 1;
            if vueltas > 1 << 16 {
                return Err(FatError::CadenaRota);
            }
        }
    }

    fn buscar_en(&mut self, dir: &[[u8; 8]], nombre: &[u8; 8], ext: &[u8; 3]) -> Result<Entrada, FatError> {
        let mut cluster = None;
        for d in dir {
            let e = match cluster {
                None => self.buscar(d, b"   ")?,
                Some(c) => self.buscar_desde(c, d, b"   ")?,
            };
            let mut sec = [0u8; SECTOR];
            self.s.leer(e.lba, &mut sec)?;
            if sec[e.off + 11] & 0x10 == 0 {
                return Err(FatError::NoEncontrado);
            }
            cluster = Some(e.cluster);
        }
        match cluster {
            None => self.buscar(nombre, ext),
            Some(c) => self.buscar_desde(c, nombre, ext),
        }
    }

    fn buscar(&mut self, nombre: &[u8; 8], ext: &[u8; 3]) -> Result<Entrada, FatError> {
        if self.p.is_fat32 {
            self.buscar_desde(self.p.root_cluster, nombre, ext)
        } else {
            let sectores = (self.p.root_entry_count as u64 * ENTRADA as u64).div_ceil(SECTOR as u64);
            let root_lba = self.p.reserved_sectors as u64
                + self.p.num_fats as u64 * self.p.sectors_per_fat as u64;
            for s in 0..sectores {
                match self.escanear(root_lba + s, nombre, ext)? {
                    Escaneo::Encontrada(e) => return Ok(e),
                    Escaneo::Fin => return Err(FatError::NoEncontrado),
                    Escaneo::Sigue => {}
                }
            }
            Err(FatError::NoEncontrado)
        }
    }

    fn escanear(
        &mut self,
        lba: u64,
        nombre: &[u8; 8],
        ext: &[u8; 3],
    ) -> Result<Escaneo, FatError> {
        let mut sec = [0u8; SECTOR];
        self.s.leer(lba, &mut sec)?;
        for (i, ent) in sec.chunks(ENTRADA).enumerate() {
            if ent[0] == 0x00 {
                return Ok(Escaneo::Fin);
            }
            // 0x0F = entrada de nombre largo; se salta, igual que las borradas.
            if ent[0] == BORRADA || ent[11] & 0x0F == 0x0F || ent[11] & 0x08 != 0 {
                continue;
            }
            if &ent[0..8] != nombre || &ent[8..11] != ext {
                continue;
            }
            let lo = u16::from_le_bytes([ent[26], ent[27]]) as u32;
            let hi = u16::from_le_bytes([ent[20], ent[21]]) as u32;
            return Ok(Escaneo::Encontrada(Entrada {
                lba,
                off: i * ENTRADA,
                cluster: (hi << 16) | lo,
                size: u32::from_le_bytes([ent[28], ent[29], ent[30], ent[31]]),
            }));
        }
        Ok(Escaneo::Sigue)
    }
}

struct FatCache {
    lba: u64,
    sec: [u8; SECTOR],
    valida: bool,
}

impl FatCache {
    fn vacia() -> Self {
        Self { lba: 0, sec: [0u8; SECTOR], valida: false }
    }
}

enum Escaneo {
    Encontrada(Entrada),
    Sigue,
    Fin,
}

#[cfg(test)]
mod exclusive_slot_tests {
    use super::*;

    struct Image([[u8; SECTOR]; 32]);
    impl Sectores for Image {
        fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
            let sec = self.0.get(lba as usize).ok_or(FatError::Io)?;
            if buf.len() != SECTOR { return Err(FatError::Io); }
            buf.copy_from_slice(sec);
            Ok(())
        }
        fn escribir(&mut self, _: u64, _: &[u8]) -> Result<(), FatError> {
            panic!("exclusive certification must not write")
        }
    }

    fn set_fat(img: &mut Image, copy: usize, cluster: usize, next: u16) {
        img.0[1 + copy][cluster * 2..cluster * 2 + 2].copy_from_slice(&next.to_le_bytes());
    }

    fn dirent(img: &mut Image, sector: usize, index: usize, name: &[u8; 11],
              attr: u8, cluster: u16, size: u32) {
        let e = &mut img.0[sector][index * 32..index * 32 + 32];
        e[..11].copy_from_slice(name);
        e[11] = attr;
        e[26..28].copy_from_slice(&cluster.to_le_bytes());
        e[28..32].copy_from_slice(&size.to_le_bytes());
    }

    fn fixture() -> Image {
        let mut img = Image([[0; SECTOR]; 32]);
        let b = &mut img.0[0];
        b[510..512].copy_from_slice(&[0x55, 0xaa]);
        b[11..13].copy_from_slice(&512u16.to_le_bytes());
        b[13] = 1;
        b[14..16].copy_from_slice(&1u16.to_le_bytes());
        b[16] = 2;
        b[17..19].copy_from_slice(&16u16.to_le_bytes());
        b[19..21].copy_from_slice(&32u16.to_le_bytes());
        b[22..24].copy_from_slice(&1u16.to_le_bytes());
        for copy in 0..2 {
            set_fat(&mut img, copy, 2, 3);
            set_fat(&mut img, copy, 3, 0xffff);
            set_fat(&mut img, copy, 4, 0xffff);
        }
        dirent(&mut img, 3, 0, b"SOSOTXN BIN", 0x20, 2, 1024);
        dirent(&mut img, 3, 1, b"EFI        ", 0x10, 4, 0);
        img
    }

    fn certify(img: Image) -> Result<Slot, FatError> {
        Volumen::abrir(img)?.certificar_exclusivo(b"SOSOTXN ", b"BIN", 1024, 32)
    }

    #[test]
    fn declared_size_survives_invalid_cluster_without_granting_location() {
        let mut img=fixture();
        dirent(&mut img,3,0,b"SOSOTXN BIN",0x20,0,16384);
        let mut vol=Volumen::abrir(img).unwrap();
        assert_eq!(vol.tamano_declarado(b"SOSOTXN ",b"BIN"),Ok(16384));
        assert!(vol.localizar_cualquiera(b"SOSOTXN ",b"BIN").is_err());
    }

    #[test]
    fn exclusive_slot_checks_mirrors_and_incoming_links() {
        assert_eq!(certify(fixture()).unwrap(), Slot { data_lba: 4, size: 1024, cluster: 2 });
        let mut img = fixture();
        set_fat(&mut img, 1, 2, 0xffff);
        assert!(certify(img).is_err());
        let mut img = fixture();
        for copy in 0..2 { set_fat(&mut img, copy, 5, 3); }
        assert!(certify(img).is_err());
    }

    #[test]
    fn exclusive_slot_rejects_root_and_nested_aliases() {
        let mut img = fixture();
        dirent(&mut img, 3, 2, b"OTHER   BIN", 0x20, 3, 512);
        assert!(certify(img).is_err());
        let mut img = fixture();
        dirent(&mut img, 6, 0, b"OTHER   BIN", 0x20, 2, 1024);
        assert!(certify(img).is_err());
        let mut img = fixture();
        dirent(&mut img, 3, 2, b"SOSOTXN BIN", 0x20, 4, 512);
        assert!(certify(img).is_err());
        let mut img = fixture();
        dirent(&mut img, 6, 0, b"LOOP       ", 0x10, 4, 0);
        assert!(certify(img).is_err());
    }

    #[cfg(feature = "std")]
    struct WritableImage(Image);
    #[cfg(feature = "std")]
    impl Sectores for WritableImage {
        fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
            self.0.leer(lba, buf)
        }
        fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), FatError> {
            let sec = self.0.0.get_mut(lba as usize).ok_or(FatError::Io)?;
            if buf.len() != SECTOR { return Err(FatError::Io); }
            sec.copy_from_slice(buf);
            Ok(())
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn offline_replacement_is_aligned_disjoint_and_releases_old_chain() {
        let mut vol = Volumen::abrir(WritableImage(fixture())).unwrap();
        let data = [0x42; 4096];
        let slot = vol.replace_aligned_offline(b"SOSOTXN ", b"BIN", 1024, &data, 0, 32, 8).unwrap();
        assert_eq!(slot.data_lba, 8);
        assert_eq!(slot.size, 4096);
        assert_eq!(vol.leer_fat(2).unwrap(), 0);
        assert_eq!(vol.leer_fat(3).unwrap(), 0);
        for i in 0..8 {
            assert_eq!(vol.dispositivo().0.0[8+i], [0x42; SECTOR]);
        }
        assert_eq!(vol.certificar_exclusivo(b"SOSOTXN ", b"BIN", 4096, 32).unwrap(), slot);
    }

    #[cfg(feature = "std")]
    #[test]
    fn offline_replacement_refuses_no_aligned_space_and_aliases() {
        let mut img = fixture();
        for copy in 0..2 {
            for cluster in [6, 14, 22] { set_fat(&mut img, copy, cluster, 0xffff); }
        }
        let mut vol = Volumen::abrir(WritableImage(img)).unwrap();
        assert_eq!(vol.replace_aligned_offline(b"SOSOTXN ", b"BIN", 1024,
            &[0; 4096], 0, 32, 8), Err(FatError::SinEspacio));
        assert_eq!(vol.localizar(b"SOSOTXN ", b"BIN", 1024).unwrap().cluster, 2);
        let mut img = fixture();
        // Corrupt directory entry refers to an apparently free cluster.
        dirent(&mut img, 6, 0, b"OTHER   BIN", 0x20, 6, 512);
        let mut vol = Volumen::abrir(WritableImage(img)).unwrap();
        assert!(vol.replace_aligned_offline(b"SOSOTXN ", b"BIN", 1024,
            &[0; 4096], 0, 32, 8).is_err());
        assert_eq!(vol.dispositivo().0.0[8], [0; SECTOR]);
    }

    #[test]
    fn exclusive_slot_rejects_geometry_outside_partition() {
        let mut vol = Volumen::abrir(fixture()).unwrap();
        assert!(vol.certificar_exclusivo(b"SOSOTXN ", b"BIN", 1024, 31).is_err());
        let mut img = fixture();
        img.0[0][13] = 3;
        assert!(certify(img).is_err());
    }
}
