//! `publicar` y `reservar` con un corte de luz en cada escritura.
//!
//! El disco simulado tiene caché volátil: al cortar, de lo escrito desde el
//! último `vaciar` sobrevive un subconjunto cualquiera de sectores.

use espfat_core::{FatError, Sectores, Volumen, SECTOR};

const RESERVADOS: u64 = 8;
const SPF: u64 = 2;
const RAIZ: u32 = 2;
const EFI: u32 = 3;
const BOOT: u32 = 4;
/// El volumen no empieza en múltiplo de 4 KiB, como en la ROG.
const PARTICION: u64 = 34;

#[derive(Clone)]
struct Disco {
    firme: Vec<u8>,
    visto: Vec<u8>,
    pendientes: Vec<(usize, [u8; SECTOR])>,
    corte: Option<usize>,
    escritos: usize,
    azar: u64,
}

impl Disco {
    fn poner(&mut self, lba: u64, off: usize, datos: &[u8]) {
        let i = lba as usize * SECTOR + off;
        self.firme[i..i + datos.len()].copy_from_slice(datos);
        self.visto[i..i + datos.len()].copy_from_slice(datos);
    }
    fn fat(&mut self, cluster: u32, valor: u32) {
        for copia in 0..2 {
            let off = cluster as usize * 4;
            self.poner(RESERVADOS + copia * SPF + (off / SECTOR) as u64, off % SECTOR, &valor.to_le_bytes());
        }
    }
    fn entrada(&mut self, dir: u32, i: usize, nombre: &[u8; 11], attr: u8, cluster: u32, tam: u32) {
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(nombre);
        e[11] = attr;
        e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        e[28..].copy_from_slice(&tam.to_le_bytes());
        self.poner(lba(dir), i * 32, &e);
    }
    fn siguiente_azar(&mut self) -> u64 {
        self.azar ^= self.azar << 13;
        self.azar ^= self.azar >> 7;
        self.azar ^= self.azar << 17;
        self.azar
    }
    /// Vuelve la luz: queda lo firme y parte de lo que había en la caché.
    fn reencender(mut self) -> Self {
        for (i, sec) in std::mem::take(&mut self.pendientes) {
            if self.siguiente_azar() & 1 == 0 {
                self.firme[i..i + SECTOR].copy_from_slice(&sec);
            }
        }
        self.visto = self.firme.clone();
        self.corte = None;
        self.escritos = 0;
        self
    }
}

impl Sectores for &mut Disco {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FatError> {
        let i = lba as usize * SECTOR;
        buf.copy_from_slice(self.visto.get(i..i + buf.len()).ok_or(FatError::Io)?);
        Ok(())
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> Result<(), FatError> {
        for (n, sec) in buf.chunks_exact(SECTOR).enumerate() {
            if self.corte == Some(self.escritos) {
                return Err(FatError::Io);
            }
            self.escritos += 1;
            let i = (lba as usize + n) * SECTOR;
            self.visto[i..i + SECTOR].copy_from_slice(sec);
            self.pendientes.push((i, sec.try_into().unwrap()));
        }
        Ok(())
    }
    fn vaciar(&mut self) -> Result<(), FatError> {
        for (i, sec) in std::mem::take(&mut self.pendientes) {
            self.firme[i..i + SECTOR].copy_from_slice(&sec);
        }
        Ok(())
    }
}

fn lba(cluster: u32) -> u64 {
    RESERVADOS + 2 * SPF + cluster as u64 - 2
}

fn datos(n: usize, semilla: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(semilla)).collect()
}

/// `EFI/BOOT/BOOTX64.EFI` de 5 clusters, `SOSOTXN.BIN` de 2 y un vecino, con
/// `clusters` clusters de datos en total.
fn volumen(clusters: u32) -> Disco {
    let total = RESERVADOS + 2 * SPF + clusters as u64;
    let vacio = vec![0u8; total as usize * SECTOR];
    let mut d = Disco { firme: vacio.clone(), visto: vacio, pendientes: vec![], corte: None, escritos: 0, azar: 1 };
    let mut b = [0u8; SECTOR];
    b[11..13].copy_from_slice(&512u16.to_le_bytes());
    b[13] = 1;
    b[14..16].copy_from_slice(&(RESERVADOS as u16).to_le_bytes());
    b[16] = 2;
    b[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    b[36..40].copy_from_slice(&(SPF as u32).to_le_bytes());
    b[44..48].copy_from_slice(&RAIZ.to_le_bytes());
    b[510..].copy_from_slice(&[0x55, 0xAA]);
    d.poner(0, 0, &b);
    d.fat(0, 0x0FFF_FFF8);
    for c in [1, RAIZ, EFI, BOOT, 9, 11, 12] {
        d.fat(c, 0x0FFF_FFFF);
    }
    for c in 5..9 {
        d.fat(c, c + 1);
    }
    d.fat(10, 11);
    d.entrada(RAIZ, 0, b"EFI        ", 0x10, EFI, 0);
    d.entrada(EFI, 0, b".          ", 0x10, EFI, 0);
    d.entrada(EFI, 1, b"..         ", 0x10, 0, 0);
    d.entrada(EFI, 2, b"BOOT       ", 0x10, BOOT, 0);
    d.entrada(BOOT, 0, b"BOOTX64 EFI", 0x20, 5, 2300);
    d.entrada(RAIZ, 1, b"SOSOTXN BIN", 0x20, 10, 1024);
    d.entrada(RAIZ, 2, b"VECINO  TXT", 0x20, 12, 512);
    d.poner(lba(5), 0, &datos(2300, 1));
    d.poner(lba(10), 0, &datos(1024, 2));
    d.poner(lba(12), 0, &datos(512, 3));
    d
}

const RUTA: [[u8; 8]; 2] = [*b"EFI     ", *b"BOOT    "];

fn contenido(d: &Disco, dir: u32, nombre: &[u8; 11]) -> Option<Vec<u8>> {
    let base = lba(dir) as usize * SECTOR;
    let e = d.visto[base..base + SECTOR].chunks(32).find(|e| &e[..11] == nombre)?;
    let mut c = u16::from_le_bytes([e[26], e[27]]) as u32;
    let tam = u32::from_le_bytes(e[28..].try_into().unwrap()) as usize;
    let mut out = vec![];
    while out.len() < tam {
        let i = lba(c) as usize * SECTOR;
        out.extend_from_slice(&d.visto[i..i + SECTOR]);
        let f = (RESERVADOS as usize) * SECTOR + c as usize * 4;
        let copia = f + SPF as usize * SECTOR;
        assert_eq!(d.visto[f..f + 4], d.visto[copia..copia + 4], "FAT distintas en {c}");
        c = u32::from_le_bytes(d.visto[f..f + 4].try_into().unwrap()) & 0x0FFF_FFFF;
        assert!(c >= 2, "cadena rota en {:?}", std::str::from_utf8(nombre));
    }
    out.truncate(tam);
    Some(out)
}

fn sanear(d: &mut Disco) -> Result<u32, FatError> {
    let mut v = Volumen::abrir(d)?;
    let mut mapa = vec![0; v.bytes_mapa()];
    v.sanear(&mut mapa)
}

fn libres(d: &Disco) -> u64 {
    Volumen::abrir(&mut d.clone()).unwrap().espacio_libre().unwrap().0
}

/// Corta `accion` en cada escritura, con varias suertes de caché, comprueba el
/// disco al volver la luz y exige que repetirla la complete.
fn cortar(origen: &Disco, accion: impl Fn(&mut Disco) -> Result<(), FatError>, comprobar: impl Fn(&Disco, bool)) {
    let mut entero = origen.clone();
    accion(&mut entero).unwrap();
    comprobar(&entero, true);
    let total = entero.escritos;
    sanear(&mut entero).unwrap();
    comprobar(&entero, true);
    let final_ = libres(&entero);
    assert!(total >= 3);
    for corte in 0..total {
        for suerte in 1..=8u64 {
            let mut d = origen.clone();
            d.corte = Some(corte);
            d.azar = suerte.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ corte as u64;
            assert!(accion(&mut d).is_err(), "corte {corte}");
            let mut d = d.reencender();
            comprobar(&d, false);
            sanear(&mut d).unwrap();
            comprobar(&d, false);
            assert_eq!(sanear(&mut d).unwrap(), 0);
            // Nada se pierde: hay tanto libre como antes o como al acabar.
            let libre = libres(&d);
            assert!(libre == libres(origen) || libre == final_, "corte {corte}: {libre}");
            accion(&mut d).unwrap_or_else(|e| panic!("corte {corte}, suerte {suerte}: {e:?}"));
            comprobar(&d.clone().reencender(), true);
        }
    }
}

fn vecinos_intactos(d: &Disco) {
    assert_eq!(contenido(d, RAIZ, b"VECINO  TXT").unwrap(), datos(512, 3));
}

#[test]
fn el_cargador_queda_entero_viejo_o_nuevo_en_cualquier_corte() {
    // Con 24 clusters, el segundo intento sólo cabe si se recogió lo que el
    // corte dejó reservado.
    for clusters in [24, 60] {
        let (viejo, nuevo) = (datos(2300, 1), datos(3100, 9));
        cortar(&volumen(clusters),
            |d| Volumen::abrir(d)?.publicar(&RUTA, b"BOOTX64 ", b"EFI", &nuevo, None).map(|_| ()),
            |d, hecho| {
                let hay = contenido(d, BOOT, b"BOOTX64 EFI").unwrap();
                assert!(hay == nuevo || (!hecho && hay == viejo));
                assert_eq!(contenido(d, RAIZ, b"SOSOTXN BIN").unwrap(), datos(1024, 2));
                vecinos_intactos(d);
            });
    }
}

#[test]
fn el_registro_crece_alineado_y_nunca_a_medias() {
    let (viejo, nuevo) = (datos(1024, 2), datos(4096, 7));
    cortar(&volumen(60),
        |d| Volumen::abrir(d)?.publicar(&[], b"SOSOTXN ", b"BIN", &nuevo, Some(PARTICION)).map(|_| ()),
        |d, hecho| {
            let hay = contenido(d, RAIZ, b"SOSOTXN BIN").unwrap();
            assert!(hay == nuevo || (!hecho && hay == viejo));
            vecinos_intactos(d);
            if hecho {
                let slot = Volumen::abrir(&mut d.clone()).unwrap()
                    .certificar_exclusivo(b"SOSOTXN ", b"BIN", 4096, 1 << 20).unwrap();
                assert_eq!((PARTICION + slot.data_lba) % 8, 0);
            }
        });
}

#[test]
fn un_hueco_reservado_aparece_entero_o_no_aparece() {
    cortar(&volumen(36),
        |d| Volumen::abrir(d)?.reservar(b"SOSONXT ", b"BIN", 9000).map(|_| ()),
        |d, hecho| {
            match contenido(d, RAIZ, b"SOSONXT BIN") {
                Some(c) => assert_eq!(c.len(), 9000),
                None => assert!(!hecho),
            }
            vecinos_intactos(d);
        });
}

#[test]
fn publicar_lo_mismo_no_escribe_y_libera_lo_anterior() {
    let nuevo = datos(3100, 9);
    let mut d = volumen(60);
    let antes = Volumen::abrir(&mut d).unwrap().espacio_libre().unwrap().0;
    assert!(Volumen::abrir(&mut d).unwrap().publicar(&RUTA, b"BOOTX64 ", b"EFI", &nuevo, None).unwrap());
    // De 5 a 7 clusters: sólo se gasta la diferencia.
    sanear(&mut d).unwrap();
    assert_eq!(Volumen::abrir(&mut d).unwrap().espacio_libre().unwrap().0, antes - 2 * 512);
    let escritos = d.escritos;
    assert!(!Volumen::abrir(&mut d).unwrap().publicar(&RUTA, b"BOOTX64 ", b"EFI", &nuevo, None).unwrap());
    assert_eq!(d.escritos, escritos);
}

#[test]
fn sin_sitio_o_sin_directorio_no_se_toca_nada() {
    let mut d = volumen(16);
    let antes = d.visto.clone();
    let mut v = Volumen::abrir(&mut d).unwrap();
    assert_eq!(v.publicar(&RUTA, b"BOOTX64 ", b"EFI", &datos(3100, 9), None), Err(FatError::SinEspacio));
    assert_eq!(v.publicar(&[*b"NOHAY   "], b"BOOTX64 ", b"EFI", &datos(10, 9), None), Err(FatError::NoEncontrado));
    // Un fichero no es un directorio.
    assert_eq!(v.publicar(&[*b"VECINO  "], b"BOOTX64 ", b"EFI", &datos(10, 9), None), Err(FatError::NoEncontrado));
    assert_eq!(d.visto, antes);
}

#[test]
fn sanear_no_libera_nada_si_dos_ficheros_comparten_clusters() {
    let mut d = volumen(60);
    d.fat(30, 0x0FFF_FFFF);
    d.entrada(RAIZ, 3, b"CRUZADO TXT", 0x20, 6, 512);
    let antes = d.visto.clone();
    assert_eq!(sanear(&mut d), Err(FatError::CadenaRota));
    assert_eq!(d.visto, antes);
    // Sin el cruce, el cluster 30 no es de nadie y vuelve a estar libre.
    d.entrada(RAIZ, 3, b"CRUZADO TXT", 0x20, 0, 0);
    let antes = libres(&d);
    sanear(&mut d).unwrap();
    assert_eq!(libres(&d), antes + 512);
}
