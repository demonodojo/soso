//! `sftp-server` — servidor SFTP (versión 3) sobre stdin/stdout.
//!
//! El servidor SSH del kernel lo lanza para `subsystem sftp`, que es lo que usan `sftp` y, desde OpenSSH 9, también `scp`. Habla el
//! protocolo de draft-ietf-secsh-filexfer-02 (v3), el que implementan todos los clientes.
//!
//! Lo que soso no tiene se resuelve así:
//! - Escribir publica el contenido al cerrar y no admite huecos: las escrituras de un handle deben llegar seguidas (como las manda
//!   `scp`/`sftp put`); una que salte a otro sitio devuelve OP_UNSUPPORTED. Un fichero que ya existe y se abre sin TRUNC (así
//!   sobrescribe `scp`) se abre de verdad en la primera escritura: desde 0 se reescribe entero; desde el final, se añade.
//! - No hay permisos, dueños ni enlaces: los atributos se informan fijos (0644/0755, uid 0). En SosoFS v12 sí hay modos: se aplican los permisos que manda el cliente; en v11 se aceptan sin hacer nada.
//!
//! Nada de esto escribe en stdout salvo las respuestas: stdout es el canal.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};
use libsoso::{abi, sys};

libsoso::entry!(main);

const INIT: u8 = 1;
const VERSION: u8 = 2;
const OPEN: u8 = 3;
const CLOSE: u8 = 4;
const READ: u8 = 5;
const WRITE: u8 = 6;
const LSTAT: u8 = 7;
const FSTAT: u8 = 8;
const SETSTAT: u8 = 9;
const FSETSTAT: u8 = 10;
const OPENDIR: u8 = 11;
const READDIR: u8 = 12;
const REMOVE: u8 = 13;
const MKDIR: u8 = 14;
const RMDIR: u8 = 15;
const REALPATH: u8 = 16;
const STAT: u8 = 17;
const RENAME: u8 = 18;

const R_STATUS: u8 = 101;
const R_HANDLE: u8 = 102;
const R_DATA: u8 = 103;
const R_NAME: u8 = 104;
const R_ATTRS: u8 = 105;

const FX_OK: u32 = 0;
const FX_EOF: u32 = 1;
const FX_NO_SUCH_FILE: u32 = 2;
const FX_PERMISSION_DENIED: u32 = 3;
const FX_FAILURE: u32 = 4;
const FX_BAD_MESSAGE: u32 = 5;
const FX_OP_UNSUPPORTED: u32 = 8;

const PF_READ: u32 = 1;
const PF_WRITE: u32 = 2;
const PF_CREAT: u32 = 8;
const PF_TRUNC: u32 = 0x10;
const PF_EXCL: u32 = 0x20;

const A_SIZE: u32 = 1;
const A_UIDGID: u32 = 2;
const A_PERMISSIONS: u32 = 4;
const A_ACMODTIME: u32 = 8;
const A_EXTENDED: u32 = 0x8000_0000;

/// Tope de un paquete entrante (los clientes mandan como mucho 256 KiB de datos por WRITE).
const PAQUETE_MAX: usize = 1 << 20;
/// Tope de lo que devuelve un READ (OpenSSH pide 32 KiB; si pide más, recibe menos).
const LECTURA_MAX: usize = 64 * 1024;
/// Permisos que no se dan a lo que se crea, aunque los pida el cliente.
const UMASK: u32 = 0o022;

enum Abierto {
    Fichero { fd: u64, pos: u64, escritura: bool, ruta: String },
    /// Abierto para escribir un fichero que existe, sin TRUNC: aún sin abrir (ver la cabecera).
    Pendiente { ruta: String, tam: u64 },
    Dir { entradas: Vec<(String, abi::Stat)>, dado: usize },
}

struct Servidor {
    abiertos: BTreeMap<u32, Abierto>,
    siguiente: u32,
    cwd: String,
    salida: Vec<u8>,
}

/// Lector de un paquete.
struct Lee<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Lee<'a> {
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.i)?;
        self.i += 1;
        Some(v)
    }
    fn u32(&mut self) -> Option<u32> {
        let s = self.b.get(self.i..self.i + 4)?;
        self.i += 4;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(((self.u32()? as u64) << 32) | self.u32()? as u64)
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        let s = self.b.get(self.i..self.i.checked_add(n)?)?;
        self.i += n;
        Some(s)
    }
    fn texto(&mut self) -> Option<String> {
        Some(String::from_utf8_lossy(self.bytes()?).into_owned())
    }
    /// Lee unos atributos y devuelve los permisos, si vienen: el resto se acepta y no se aplica.
    fn attrs(&mut self) -> Option<Option<u32>> {
        let mut permisos = None;
        let f = self.u32()?;
        if f & A_SIZE != 0 {
            self.u64()?;
        }
        if f & A_UIDGID != 0 {
            self.u32()?;
            self.u32()?;
        }
        if f & A_PERMISSIONS != 0 {
            permisos = Some(self.u32()?);
        }
        if f & A_ACMODTIME != 0 {
            self.u32()?;
            self.u32()?;
        }
        if f & A_EXTENDED != 0 {
            for _ in 0..self.u32()? {
                self.bytes()?;
                self.bytes()?;
            }
        }
        Some(permisos)
    }
}

/// Aplica los permisos que manda el cliente. En una raíz v11 no hay modos (`ENOSYS`) y no es un error. Sin setuid ni setgid.
fn fijar_modo(ruta: &str, permisos: Option<u32>, mascara: u32) -> i64 {
    let Some(modo) = permisos else { return 0 };
    let r = sys::chmod(ruta, (modo & 0o777 & !mascara) as u16);
    if r == -abi::ENOSYS { 0 } else { r }
}

/// Escritor de una respuesta.
struct Esc(Vec<u8>);

impl Esc {
    fn nueva(tipo: u8, id: u32) -> Self {
        let mut v = vec![0u8; 4];
        v.push(tipo);
        v.extend_from_slice(&id.to_be_bytes());
        Esc(v)
    }
    fn u32(&mut self, x: u32) -> &mut Self {
        self.0.extend_from_slice(&x.to_be_bytes());
        self
    }
    fn u64(&mut self, x: u64) -> &mut Self {
        self.0.extend_from_slice(&x.to_be_bytes());
        self
    }
    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
        self
    }
    fn attrs(&mut self, st: &abi::Stat) -> &mut Self {
        self.u32(A_SIZE | A_UIDGID | A_PERMISSIONS | A_ACMODTIME);
        self.u64(st.size).u32(0).u32(0).u32(modo(st));
        let t = st.mtime.min(u32::MAX as u64) as u32;
        self.u32(t).u32(t)
    }
    fn terminar(mut self) -> Vec<u8> {
        let n = (self.0.len() - 4) as u32;
        self.0[..4].copy_from_slice(&n.to_be_bytes());
        self.0
    }
}

fn modo(st: &abi::Stat) -> u32 {
    if st.file_type == abi::FT_DIR { 0o040755 } else { 0o100644 }
}

/// La línea de `ls -l` que muestra `sftp`.
fn linea_larga(nombre: &str, st: &abi::Stat) -> String {
    let tipo = if st.file_type == abi::FT_DIR { "drwxr-xr-x" } else { "-rw-r--r--" };
    format!("{tipo}    1 soso     soso     {:>10} {nombre}", st.size)
}

fn estado_de_errno(e: i64) -> u32 {
    match -e {
        abi::ENOENT | abi::ENOTDIR => FX_NO_SUCH_FILE,
        abi::EPERM | abi::EROFS => FX_PERMISSION_DENIED,
        abi::ENOSYS | abi::ENOTSUP => FX_OP_UNSUPPORTED,
        _ => FX_FAILURE,
    }
}

fn mensaje_de(codigo: u32) -> &'static str {
    match codigo {
        FX_OK => "Success",
        FX_EOF => "End of file",
        FX_NO_SUCH_FILE => "No such file",
        FX_PERMISSION_DENIED => "Permission denied",
        FX_BAD_MESSAGE => "Bad message",
        FX_OP_UNSUPPORTED => "Operation unsupported",
        _ => "Failure",
    }
}

/// Ruta absoluta y sin `.`/`..` de `p` (relativa a `cwd`).
fn normalizar(cwd: &str, p: &str) -> String {
    let mut partes: Vec<&str> = Vec::new();
    let completa = if p.starts_with('/') { String::from(p) } else { format!("{cwd}/{p}") };
    for c in completa.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                partes.pop();
            }
            c => partes.push(c),
        }
    }
    let mut r = String::new();
    for c in &partes {
        r.push('/');
        r.push_str(c);
    }
    if r.is_empty() {
        r.push('/');
    }
    r
}

impl Servidor {
    fn ruta(&self, p: &str) -> String {
        normalizar(&self.cwd, p)
    }

    fn estado(&mut self, id: u32, codigo: u32) {
        let mut e = Esc::nueva(R_STATUS, id);
        e.u32(codigo).bytes(mensaje_de(codigo).as_bytes()).bytes(b"");
        self.salida.extend_from_slice(&e.terminar());
    }

    fn handle(&mut self, id: u32, a: Abierto) {
        let h = self.siguiente;
        self.siguiente = self.siguiente.wrapping_add(1);
        self.abiertos.insert(h, a);
        let mut e = Esc::nueva(R_HANDLE, id);
        e.bytes(&h.to_be_bytes());
        self.salida.extend_from_slice(&e.terminar());
    }

    fn atributos(&mut self, id: u32, ruta: &str) {
        let mut st = abi::Stat::default();
        let r = sys::stat(ruta, &mut st);
        if r < 0 {
            return self.estado(id, estado_de_errno(r));
        }
        let mut e = Esc::nueva(R_ATTRS, id);
        e.attrs(&st);
        self.salida.extend_from_slice(&e.terminar());
    }

    fn cerrar(&mut self, h: u32) -> u32 {
        match self.abiertos.remove(&h) {
            Some(Abierto::Fichero { fd, .. }) => {
                // Al cerrar una escritura se publica el contenido: aquí es donde puede fallar.
                if sys::close(fd) < 0 { FX_FAILURE } else { FX_OK }
            }
            Some(Abierto::Dir { .. }) | Some(Abierto::Pendiente { .. }) => FX_OK,
            None => FX_FAILURE,
        }
    }

    /// Atiende un paquete (sin la longitud). `false` = mal formado.
    fn atender(&mut self, p: &[u8]) -> bool {
        let mut l = Lee { b: p, i: 0 };
        let Some(tipo) = l.u8() else { return false };
        if tipo == INIT {
            let mut e = Esc(vec![0u8; 4]);
            e.0.push(VERSION);
            e.u32(3);
            self.salida.extend_from_slice(&e.terminar());
            return true;
        }
        let Some(id) = l.u32() else { return false };
        if self.peticion(tipo, id, &mut l).is_none() {
            self.estado(id, FX_BAD_MESSAGE);
        }
        true
    }

    fn manejador(l: &mut Lee) -> Option<u32> {
        let h = l.bytes()?;
        Some(u32::from_be_bytes(h.try_into().ok()?))
    }

    fn peticion(&mut self, tipo: u8, id: u32, l: &mut Lee) -> Option<()> {
        match tipo {
            OPEN => {
                let ruta = self.ruta(&l.texto()?);
                let pf = l.u32()?;
                let permisos = l.attrs()?;
                if pf & PF_WRITE != 0 {
                    let mut st = abi::Stat::default();
                    let existe = sys::stat(&ruta, &mut st) >= 0;
                    if existe && pf & PF_EXCL != 0 && pf & PF_CREAT != 0 {
                        self.estado(id, FX_FAILURE);
                        return Some(());
                    }
                    if !existe && pf & PF_CREAT == 0 {
                        self.estado(id, FX_NO_SUCH_FILE);
                        return Some(());
                    }
                    if existe && pf & PF_TRUNC == 0 && st.size > 0 {
                        if st.file_type == abi::FT_DIR {
                            self.estado(id, FX_FAILURE);
                            return Some(());
                        }
                        // Sin TRUNC sobre algo con contenido: se abre en la primera escritura, cuando se sepa por dónde empieza.
                        self.handle(id, Abierto::Pendiente { ruta, tam: st.size });
                        return Some(());
                    }
                    let fd = sys::open(&ruta, abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC);
                    if fd < 0 {
                        self.estado(id, estado_de_errno(fd));
                        return Some(());
                    }
                    // Como `open(ruta, O_CREAT, modo)`: sólo cuenta para un fichero nuevo.
                    if !existe {
                        let _ = fijar_modo(&ruta, permisos, UMASK);
                    }
                    self.handle(id, Abierto::Fichero { fd: fd as u64, pos: 0, escritura: true, ruta });
                } else if pf & PF_READ != 0 {
                    let mut st = abi::Stat::default();
                    let r = sys::stat(&ruta, &mut st);
                    if r < 0 || st.file_type == abi::FT_DIR {
                        self.estado(id, if r < 0 { estado_de_errno(r) } else { FX_FAILURE });
                        return Some(());
                    }
                    let fd = sys::open(&ruta, abi::O_RDONLY);
                    if fd < 0 {
                        self.estado(id, estado_de_errno(fd));
                        return Some(());
                    }
                    self.handle(id, Abierto::Fichero { fd: fd as u64, pos: 0, escritura: false, ruta });
                } else {
                    self.estado(id, FX_OP_UNSUPPORTED);
                }
            }
            CLOSE => {
                let h = Self::manejador(l)?;
                let c = self.cerrar(h);
                self.estado(id, c);
            }
            READ => {
                let h = Self::manejador(l)?;
                let off = l.u64()?;
                let n = (l.u32()? as usize).min(LECTURA_MAX);
                let Some(Abierto::Fichero { fd, pos, escritura: false, .. }) = self.abiertos.get_mut(&h) else {
                    self.estado(id, FX_FAILURE);
                    return Some(());
                };
                let fd = *fd;
                if off != *pos {
                    if sys::seek(fd, off as i64, abi::SEEK_SET) < 0 {
                        self.estado(id, FX_FAILURE);
                        return Some(());
                    }
                    *pos = off;
                }
                let mut buf = vec![0u8; n];
                let mut hecho = 0usize;
                while hecho < n {
                    let r = sys::read(fd, &mut buf[hecho..]);
                    if r <= 0 {
                        break;
                    }
                    hecho += r as usize;
                }
                *pos += hecho as u64;
                if hecho == 0 {
                    self.estado(id, FX_EOF);
                } else {
                    let mut e = Esc::nueva(R_DATA, id);
                    e.bytes(&buf[..hecho]);
                    self.salida.extend_from_slice(&e.terminar());
                }
            }
            WRITE => {
                let h = Self::manejador(l)?;
                let off = l.u64()?;
                let datos = l.bytes()?;
                if let Some(Abierto::Pendiente { ruta, tam }) = self.abiertos.get(&h) {
                    // Desde 0 se reescribe; desde el final, se añade; por en medio, soso no sabe.
                    let (fl, pos) = if off == 0 {
                        (abi::O_WRONLY | abi::O_CREAT | abi::O_TRUNC, 0)
                    } else if off == *tam {
                        (abi::O_WRONLY | abi::O_APPEND, *tam)
                    } else {
                        self.estado(id, FX_OP_UNSUPPORTED);
                        return Some(());
                    };
                    let fd = sys::open(ruta, fl);
                    if fd < 0 {
                        self.estado(id, estado_de_errno(fd));
                        return Some(());
                    }
                    let ruta = ruta.clone();
                    self.abiertos.insert(h, Abierto::Fichero { fd: fd as u64, pos, escritura: true, ruta });
                }
                let Some(Abierto::Fichero { fd, pos, escritura: true, .. }) = self.abiertos.get_mut(&h) else {
                    self.estado(id, FX_FAILURE);
                    return Some(());
                };
                // Sin huecos ni vuelta atrás: ver la cabecera.
                if off != *pos {
                    self.estado(id, FX_OP_UNSUPPORTED);
                    return Some(());
                }
                let fd = *fd;
                let c = if sys::write_all(fd, datos).is_ok() {
                    *pos += datos.len() as u64;
                    FX_OK
                } else {
                    FX_FAILURE
                };
                self.estado(id, c);
            }
            STAT | LSTAT => {
                let ruta = self.ruta(&l.texto()?);
                self.atributos(id, &ruta);
            }
            FSTAT => {
                let h = Self::manejador(l)?;
                match self.abiertos.get(&h) {
                    Some(Abierto::Fichero { fd, pos, escritura, .. }) => {
                        let mut st = abi::Stat::default();
                        if *escritura {
                            // Lo escrito aún no está publicado: el tamaño es lo que va.
                            st.file_type = abi::FT_FILE;
                            st.size = *pos;
                        } else if sys::fstat(*fd, &mut st) < 0 {
                            self.estado(id, FX_FAILURE);
                            return Some(());
                        }
                        let mut e = Esc::nueva(R_ATTRS, id);
                        e.attrs(&st);
                        self.salida.extend_from_slice(&e.terminar());
                    }
                    Some(Abierto::Pendiente { tam, .. }) => {
                        let st = abi::Stat { size: *tam, file_type: abi::FT_FILE, ..Default::default() };
                        let mut e = Esc::nueva(R_ATTRS, id);
                        e.attrs(&st);
                        self.salida.extend_from_slice(&e.terminar());
                    }
                    _ => self.estado(id, FX_FAILURE),
                }
            }
            SETSTAT | FSETSTAT => {
                // Las fechas se aceptan sin aplicarlas, para que `scp -p` y `put` no fallen.
                let ruta = if tipo == SETSTAT {
                    Some(self.ruta(&l.texto()?))
                } else {
                    match self.abiertos.get(&Self::manejador(l)?) {
                        Some(Abierto::Fichero { ruta, .. } | Abierto::Pendiente { ruta, .. }) => Some(ruta.clone()),
                        _ => None,
                    }
                };
                let permisos = l.attrs()?;
                let r = ruta.map_or(0, |ruta| fijar_modo(&ruta, permisos, 0));
                self.estado(id, if r < 0 { estado_de_errno(r) } else { FX_OK });
            }
            OPENDIR => {
                let ruta = self.ruta(&l.texto()?);
                let mut st = abi::Stat::default();
                let r = sys::stat(&ruta, &mut st);
                if r < 0 || st.file_type != abi::FT_DIR {
                    self.estado(id, if r < 0 { estado_de_errno(r) } else { FX_NO_SUCH_FILE });
                    return Some(());
                }
                let fd = sys::open(&ruta, abi::O_RDONLY);
                if fd < 0 {
                    self.estado(id, estado_de_errno(fd));
                    return Some(());
                }
                let mut nombres = Vec::new();
                let mut ents = [abi::Dirent::default(); 16];
                loop {
                    let n = sys::getdents(fd as u64, &mut ents);
                    if n <= 0 {
                        break;
                    }
                    // `getdents` devuelve bytes, no entradas.
                    for d in &ents[..n as usize / abi::DIRENT_SIZE] {
                        nombres.push(String::from_utf8_lossy(d.name_bytes()).into_owned());
                    }
                }
                sys::close(fd as u64);
                let mut entradas = Vec::with_capacity(nombres.len() + 2);
                for punto in [".", ".."] {
                    let mut s = abi::Stat::default();
                    s.file_type = abi::FT_DIR;
                    entradas.push((String::from(punto), s));
                }
                for n in nombres {
                    let mut s = abi::Stat::default();
                    let _ = sys::stat(&normalizar(&ruta, &n), &mut s);
                    entradas.push((n, s));
                }
                self.handle(id, Abierto::Dir { entradas, dado: 0 });
            }
            READDIR => {
                let h = Self::manejador(l)?;
                let Some(Abierto::Dir { entradas, dado }) = self.abiertos.get_mut(&h) else {
                    self.estado(id, FX_FAILURE);
                    return Some(());
                };
                if *dado >= entradas.len() {
                    self.estado(id, FX_EOF);
                    return Some(());
                }
                let fin = (*dado + 64).min(entradas.len());
                let mut e = Esc::nueva(R_NAME, id);
                e.u32((fin - *dado) as u32);
                for (n, st) in &entradas[*dado..fin] {
                    e.bytes(n.as_bytes()).bytes(linea_larga(n, st).as_bytes()).attrs(st);
                }
                *dado = fin;
                self.salida.extend_from_slice(&e.terminar());
            }
            REMOVE | RMDIR => {
                let ruta = self.ruta(&l.texto()?);
                let r = sys::unlink(&ruta);
                self.estado(id, if r < 0 { estado_de_errno(r) } else { FX_OK });
            }
            MKDIR => {
                let ruta = self.ruta(&l.texto()?);
                let permisos = l.attrs()?;
                let r = sys::mkdir(&ruta);
                if r >= 0 {
                    // Quien lo crea tiene que poder llenarlo, aunque el original fuera de sólo lectura.
                    let _ = fijar_modo(&ruta, permisos.map(|m| m | 0o700), UMASK);
                }
                self.estado(id, if r < 0 { estado_de_errno(r) } else { FX_OK });
            }
            REALPATH => {
                let ruta = self.ruta(&l.texto()?);
                let mut st = abi::Stat::default();
                let _ = sys::stat(&ruta, &mut st);
                let mut e = Esc::nueva(R_NAME, id);
                e.u32(1).bytes(ruta.as_bytes()).bytes(ruta.as_bytes()).attrs(&st);
                self.salida.extend_from_slice(&e.terminar());
            }
            RENAME => {
                let de = self.ruta(&l.texto()?);
                let a = self.ruta(&l.texto()?);
                let mut st = abi::Stat::default();
                // v3: falla si el destino existe (el cliente borra antes si quiere sobrescribir).
                let r = if sys::stat(&a, &mut st) >= 0 { -abi::EEXIST } else { sys::rename(&de, &a) };
                self.estado(id, if r < 0 { estado_de_errno(r) } else { FX_OK });
            }
            _ => self.estado(id, FX_OP_UNSUPPORTED),
        }
        Some(())
    }
}

/// Lee de stdin hasta tener `n` bytes en `buf`. `false` = fin de la entrada.
fn rellenar(buf: &mut Vec<u8>, n: usize, tmp: &mut [u8]) -> bool {
    while buf.len() < n {
        let r = sys::read(0, tmp);
        if r <= 0 {
            return false;
        }
        buf.extend_from_slice(&tmp[..r as usize]);
    }
    true
}

fn main(_args: &[String]) -> u8 {
    let mut cwd = [0u8; 512];
    // `getcwd` deja la ruta terminada en NUL (su valor de vuelta no es la longitud).
    let cwd = if sys::getcwd(&mut cwd) >= 0 {
        let n = cwd.iter().position(|&b| b == 0).unwrap_or(0);
        String::from_utf8_lossy(&cwd[..n]).into_owned()
    } else {
        String::new()
    };
    let cwd = if cwd.starts_with('/') { cwd } else { String::from("/") };
    let mut s = Servidor { abiertos: BTreeMap::new(), siguiente: 0, cwd, salida: Vec::new() };
    let mut entrada: Vec<u8> = Vec::new();
    let mut tmp = vec![0u8; 64 * 1024];
    loop {
        if !rellenar(&mut entrada, 4, &mut tmp) {
            break;
        }
        let len = u32::from_be_bytes([entrada[0], entrada[1], entrada[2], entrada[3]]) as usize;
        if len == 0 || len > PAQUETE_MAX || !rellenar(&mut entrada, 4 + len, &mut tmp) {
            break;
        }
        let paquete: Vec<u8> = entrada.drain(..4 + len).skip(4).collect();
        if !s.atender(&paquete) {
            break;
        }
        // Las respuestas se mandan cuando no queda petición entera por atender: varias en una escritura.
        let completo = entrada.len() >= 4
            && entrada.len() >= 4 + u32::from_be_bytes([entrada[0], entrada[1], entrada[2], entrada[3]]) as usize;
        if !completo && !s.salida.is_empty() {
            if sys::write_all(1, &s.salida).is_err() {
                break;
            }
            s.salida.clear();
        }
    }
    // Lo que quede abierto (el cliente cortó): las escrituras se publican igualmente.
    let hs: Vec<u32> = s.abiertos.keys().copied().collect();
    for h in hs {
        s.cerrar(h);
    }
    0
}
