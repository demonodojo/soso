//! Caché de ficheros **por inodo** (N-001, segunda mitad).
//!
//! Antes de esto cada descriptor se llevaba su copia del contenido al abrir.
//! De ahí salían dos cosas que T33 midió: un lector abierto antes no veía lo
//! que escribía otro descriptor, y de dos escritores ganaba el último en
//! cerrar — que se llevaba por delante lo del otro.
//!
//! La cura es que el contenido viva en **un** sitio, con el inodo como clave, y
//! que los descriptores guarden sólo su posición. Así se ven entre sí por
//! construcción, y una escritura parcial no puede truncar la cola porque la
//! cola está en el búfer compartido.
//!
//! **El volcado sigue siendo una sola transacción.** Lo dice la medida del paso
//! 1 de N-001: escribir en 64 transacciones en vez de una cuesta ~75×, así que
//! lo que no se puede perder es el agrupado. Se vuelca al cerrar el **último**
//! descriptor, o cuando alguien pide `fsync`.
//!
//! **Qué no entra aquí:** los ficheros grandes (`LazyFile`, > 64 KiB) y el
//! camino de crear ficheros (`StreamWrite`, que alimenta `/var/models/` con
//! shards de cientos de MB). La caché cubre lo mismo que ya cubría la primera
//! mitad: ficheros que existen y son pequeños.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

/// Lo que se guarda de un fichero abierto.
struct Entrada {
    data: Vec<u8>,
    /// Cuántos descriptores lo tienen abierto. A cero, se vuelca y se quita.
    refs: usize,
    // Initial load or last close owns this entry until I/O finishes.
    // No new open may attach while the entry is reserved.
    closing: bool,
    /// Si hay cambios sin escribir al disco.
    sucio: bool,
    /// Dónde republicarlo: `create_file` necesita padre y nombre, no el inodo.
    dir: u64,
    name: String,
}

static CACHE: Mutex<BTreeMap<u64, Entrada>> = Mutex::new(BTreeMap::new());

/// Registra un descriptor sobre `ino`. Si es el primero, `cargar` da el
/// contenido inicial.
///
/// El contenido se pide por closure y no por valor para no leer el fichero
/// cuando ya está en la caché — que es justo el caso que hace falta que sea
/// barato, porque es el del segundo descriptor.
pub fn abrir(
    ino: u64,
    dir: u64,
    name: &str,
    cargar: impl FnOnce() -> Result<Vec<u8>, i64>,
) -> Result<(), i64> {
    {
        let mut c = CACHE.lock();
        if let Some(e) = c.get_mut(&ino) {
            if e.closing { return Err(-soso_abi::EAGAIN); }
            e.refs += 1;
            if e.name.is_empty() && !name.is_empty() {
                e.dir = dir;
                e.name = String::from(name);
            }
            return Ok(());
        }
        // Reserve this inode before reading the backing file. An open that
        // raced with the previous final writeback must not install bytes
        // read before that writeback completed. Do not hold CACHE across FS.
        c.insert(ino, Entrada {
            data: Vec::new(),
            refs: 1,
            closing: true,
            sucio: false,
            dir,
            name: String::from(name),
        });
    }
    let data = match cargar() {
        Ok(data) => data,
        Err(e) => {
            let retired = CACHE.lock().remove(&ino);
            drop(retired);
            return Err(e);
        }
    };
    let mut c = CACHE.lock();
    let e = c.get_mut(&ino).expect("reserved cache load disappeared");
    debug_assert!(e.closing && e.refs == 1);
    e.data = data;
    e.closing = false;
    Ok(())
}

/// A dup always starts from a live descriptor and cannot be the final close.
pub fn retener(ino: u64) {
    let mut c = CACHE.lock();
    let e = c.get_mut(&ino).expect("cache reference missing on dup");
    assert!(!e.closing && e.refs > 0);
    e.refs += 1;
}

/// Longitud actual, o `None` si no está.
pub fn largo(ino: u64) -> Option<usize> {
    CACHE.lock().get(&ino).filter(|e| !e.closing).map(|e| e.data.len())
}

/// Copia hasta `dst.len()` bytes desde `pos`. Devuelve cuántos.
pub fn leer(ino: u64, pos: usize, dst: &mut [u8]) -> Option<usize> {
    let c = CACHE.lock();
    let e = c.get(&ino)?;
    if pos >= e.data.len() { return Some(0); }
    let n = dst.len().min(e.data.len() - pos);
    dst[..n].copy_from_slice(&e.data[pos..pos + n]);
    Some(n)
}

/// El fichero `ino` ha cambiado de nombre mientras está abierto (`rename` sobre un
/// descriptor vivo: LLVM escribe `out.a.temp-archive-XXXX.a` y lo renombra a `out.a`
/// antes de cerrar). El volcado al cerrar tiene que ir al nombre **nuevo**; con el
/// viejo recrearía el temporal y el destino se quedaría vacío.
pub fn renombrar(ino: u64, dir: u64, name: &str) {
    if let Some(e) = CACHE.lock().get_mut(&ino) {
        e.dir = dir;
        e.name = String::from(name);
    }
}

/// Escribe en `pos`, extendiendo **sólo** si hace falta.
///
/// Que extienda sólo si hace falta es lo que conserva la cola: escribir cinco
/// bytes al principio de un fichero de sesenta lo deja de sesenta.
pub fn escribir(ino: u64, pos: usize, datos: &[u8]) -> Option<usize> {
    let mut c = CACHE.lock();
    let e = c.get_mut(&ino)?;
    let fin = pos.checked_add(datos.len())?;
    if fin > e.data.len() {
        e.data.try_reserve_exact(fin - e.data.len()).ok()?;
        e.data.resize(fin, 0);
    }
    e.data[pos..fin].copy_from_slice(datos);
    e.sucio = true;
    Some(datos.len())
}

/// Deja el fichero en `len` bytes.
pub fn truncar(ino: u64, len: usize) -> Option<()> {
    let mut c = CACHE.lock();
    let e = c.get_mut(&ino)?;
    if len > e.data.len() {
        e.data.try_reserve_exact(len - e.data.len()).ok()?;
    }
    e.data.resize(len, 0);
    e.sucio = true;
    Some(())
}

/// Lo que hace falta para volcar: `(dir, name, data)`, o `None` si no hay nada
/// sucio que escribir.
///
/// Se devuelve una copia en vez de escribir aquí dentro a propósito: publicar
/// toca el VFS, y hacerlo con el candado de la caché cogido es cómo se monta un
/// abrazo mortal con cualquier otro camino que abra un fichero.
pub fn pendiente(ino: u64) -> Option<(u64, String, Vec<u8>)> {
    let c = CACHE.lock();
    let e = c.get(&ino)?;
    if !e.sucio || e.closing {
        return None;
    }
    Some((e.dir, e.name.clone(), e.data.clone()))
}

/// Marca como limpio tras un volcado correcto.
pub fn limpio(ino: u64) {
    if let Some(e) = CACHE.lock().get_mut(&ino) {
        e.sucio = false;
    }
}

/// Suelta un descriptor. Devuelve `true` si era el último.
///
/// **No** vuelca: el llamante ya ha publicado con [`pendiente`] si hacía falta.
/// Separarlo evita tener el candado cogido mientras se escribe en disco.
pub fn cerrar(ino: u64) -> bool {
    let mut c = CACHE.lock();
    let Some(e) = c.get_mut(&ino) else {
        return false;
    };
    if e.closing { return false; }
    e.refs = e.refs.saturating_sub(1);
    if e.refs == 0 {
        c.remove(&ino);
        return true;
    }
    false
}

/// Cuántos descriptores quedan sobre ese inodo. Para diagnóstico.
pub fn refs(ino: u64) -> usize {
    CACHE.lock().get(&ino).map(|e| e.refs).unwrap_or(0)
}


/// Exclusive responsibility for a final close. Keep the inode registered
/// during the I/O, but never retain the CACHE lock during that I/O.
/// Drop releases the final reference on success or on any error.
pub struct UltimoCierre {
    ino: u64,
    pub pendiente: Option<(u64, String, Vec<u8>)>,
}

impl Drop for UltimoCierre {
    fn drop(&mut self) {
        let retired = {
            let mut c = CACHE.lock();
            debug_assert!(c.get(&self.ino).is_some_and(|e| e.closing && e.refs == 1));
            c.remove(&self.ino)
        };
        drop(retired);
    }
}

/// Decrement a non-final reference, or claim the final reference and its
/// dirty data, in one critical section. Two simultaneous closes cannot
/// both decide that the other one will write the file.
pub fn iniciar_cierre(ino: u64) -> Option<UltimoCierre> {
    let mut c = CACHE.lock();
    let e = c.get_mut(&ino)?;
    debug_assert!(!e.closing && e.refs > 0);
    if e.closing || e.refs == 0 { return None; }
    if e.refs > 1 {
        e.refs -= 1;
        return None;
    }
    // A clean final close needs no disk publication or reopen exclusion.
    // Drop its buffer after releasing the cache lock.
    if !e.sucio {
        let retired = c.remove(&ino);
        drop(c);
        drop(retired);
        return None;
    }
    e.closing = true;
    let pendiente = Some((e.dir, core::mem::take(&mut e.name), core::mem::take(&mut e.data)));
    Some(UltimoCierre { ino, pendiente })
}


/// Reserve an exclusive buffered writer during transition to streaming.
/// On error the original data and descriptor remain valid, with no copy
/// of the potentially large buffer and no cache lock held during I/O.
pub struct ReservaConversion {
    ino: u64,
    pub dir: u64,
    pub name: String,
    pub data: Vec<u8>,
    confirmada: bool,
}

impl ReservaConversion {
    pub fn confirmar(mut self) {
        self.confirmada = true;
    }
}

impl Drop for ReservaConversion {
    fn drop(&mut self) {
        let retired = {
            let mut c = CACHE.lock();
            if self.confirmada {
                c.remove(&self.ino)
            } else {
                let e = c.get_mut(&self.ino).expect("reserved conversion disappeared");
                debug_assert!(e.closing && e.refs == 1);
                e.data = core::mem::take(&mut self.data);
                e.closing = false;
                None
            }
        };
        drop(retired);
    }
}

/// A streaming writer cannot represent a hole, a non-final cursor or the
/// shared state of other opens. Refuse conversion without mutating them.
pub fn reservar_conversion(ino: u64, pos: usize) -> Result<ReservaConversion, i64> {
    let mut c = CACHE.lock();
    let e = c.get_mut(&ino).ok_or(-soso_abi::EIO)?;
    if e.closing || e.refs != 1 || e.data.len() != pos || e.name.is_empty() {
        return Err(-soso_abi::ENOMEM);
    }
    let name = e.name.clone();
    e.closing = true;
    Ok(ReservaConversion {
        ino,
        dir: e.dir,
        name,
        data: core::mem::take(&mut e.data),
        confirmada: false,
    })
}
