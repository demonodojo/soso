//! Syscalls de import atómico en sosomfs (`/models/`).

use sosomfs::{ImportError, ImportSession};
use spin::Mutex;

use crate::fs::MODELS;

struct ActiveImport {
    session: ImportSession,
    owner_as: u64,
    /// En una raíz v12, el único camino de escritura a la partición de modelos.
    /// `None` en v11, que escribe por el volumen montado.
    #[cfg(feature = "v12-installed-root")]
    disco: Option<crate::drivers::live_disk::CandidateModelsWriter>,
}

/// Evalúa `$body` con el dispositivo de modelos que toque en `$dev`.
macro_rules! con_disco {
    ($active:expr, |$dev:ident| $body:expr) => {{
        #[cfg(feature = "v12-installed-root")]
        if let Some($dev) = $active.disco.as_mut() {
            return $body;
        }
        let mfs = MODELS.get().ok_or(-soso_abi::ENOSYS)?;
        let mut guard = mfs.lock();
        let $dev = guard.cache.volume_mut().inner_mut();
        $body
    }};
}

fn require_import_owner(active: &ActiveImport) -> Result<(), i64> {
    let want = crate::task::current_space_id().ok_or(-soso_abi::EINVAL)?;
    if active.owner_as != want {
        return Err(-soso_abi::EBUSY);
    }
    Ok(())
}

static IMPORT: Mutex<Option<ActiveImport>> = Mutex::new(None);

/// Hay una importación atómica de modelos en curso (bloquea redimensionado).
pub fn import_active() -> bool {
    IMPORT.lock().is_some()
}

fn import_err(e: ImportError) -> i64 {
    e.to_errno()
}

pub fn begin(name_ptr: u64, name_len: u64) -> Result<(), i64> {
    let name = crate::task::syscall::user_str(name_ptr, name_len)?;
    let owner_as = crate::task::current_space_id().ok_or(-soso_abi::EINVAL)?;
    let mut imp = IMPORT.lock();
    liberar_abandonada(&mut imp);
    if imp.is_some() {
        return Err(-soso_abi::EBUSY);
    }
    #[cfg(feature = "v12-installed-root")]
    if crate::task::v12_io::root_candidate() {
        let (disco, sb, catalogo) = crate::fs::candidate_models_writer()?;
        let session = ImportSession::begin(sb, catalogo, &name).map_err(import_err)?;
        *imp = Some(ActiveImport { session, owner_as, disco: Some(disco) });
        return Ok(());
    }
    let mfs = MODELS.get().ok_or(-soso_abi::ENOSYS)?;
    let guard = mfs.lock();
    let session = ImportSession::begin(
        *guard.superblock(),
        guard.catalog_ref().clone(),
        &name,
    )
    .map_err(import_err)?;
    *imp = Some(ActiveImport {
        session,
        owner_as,
        #[cfg(feature = "v12-installed-root")]
        disco: None,
    });
    Ok(())
}

/// Quien murió a media importación no la canceló: lo escrito no figura en el
/// catálogo, así que basta con olvidarla.
fn liberar_abandonada(imp: &mut Option<ActiveImport>) {
    if imp.as_ref().is_some_and(|a| !crate::task::space_alive(a.owner_as)) {
        *imp = None;
    }
}

/// Borra un modelo de `/models` en una raíz v12.
pub fn remove(name_ptr: u64, name_len: u64) -> Result<(), i64> {
    let name = crate::task::syscall::user_str(name_ptr, name_len)?;
    // El candado se mantiene hasta el final: un import que empezara a la vez
    // partiría del catálogo de antes.
    let mut imp = IMPORT.lock();
    liberar_abandonada(&mut imp);
    if imp.is_some() {
        return Err(-soso_abi::EBUSY);
    }
    #[cfg(feature = "v12-installed-root")]
    if crate::task::v12_io::root_candidate() {
        return crate::fs::candidate_model_remove(&name);
    }
    let _ = name;
    Err(-soso_abi::ENOSYS)
}

pub fn put(rel_ptr: u64, rel_len: u64, buf_ptr: u64, buf_len: u64) -> Result<(), i64> {
    let rel = crate::task::syscall::user_str(rel_ptr, rel_len)?;
    let data = crate::task::syscall::user_slice(buf_ptr, buf_len)?;
    let mut imp = IMPORT.lock();
    let active = imp.as_mut().ok_or(-soso_abi::EINVAL)?;
    require_import_owner(active)?;
    con_disco!(active, |dev| active.session.put_file(dev, &rel, &data).map_err(import_err))
}

pub fn commit() -> Result<(), i64> {
    let mut imp = IMPORT.lock();
    require_import_owner(imp.as_ref().ok_or(-soso_abi::EINVAL)?)?;
    let active = imp.take().ok_or(-soso_abi::EINVAL)?;
    #[cfg(feature = "v12-installed-root")]
    if let Some(mut disco) = active.disco {
        return crate::fs::candidate_model_commit(active.session, &mut disco);
    }
    let mfs = MODELS.get().ok_or(-soso_abi::ENOSYS)?;
    let mut guard = mfs.lock();
    let (_sb, _cat) = active
        .session
        .commit(guard.cache.volume_mut().inner_mut())
        .map_err(import_err)?;
    guard.reload_from_disk().map_err(|_| -soso_abi::EIO)?;
    Ok(())
}

pub fn abort() -> Result<(), i64> {
    let mut imp = IMPORT.lock();
    if let Some(active) = imp.as_ref() {
        require_import_owner(active)?;
        *imp = None;
    }
    Ok(())
}

pub fn scratch_alloc(size: u64) -> Result<u64, i64> {
    let mut imp = IMPORT.lock();
    let active = imp.as_mut().ok_or(-soso_abi::EINVAL)?;
    require_import_owner(active)?;
    let region = active.session.scratch_alloc(size).map_err(import_err)?;
    Ok(region.start_lba)
}

pub fn scratch_write(start_lba: u64, offset: u64, buf_ptr: u64, buf_len: u64) -> Result<(), i64> {
    let data = crate::task::syscall::user_slice(buf_ptr, buf_len)?;
    let mut imp = IMPORT.lock();
    let active = imp.as_mut().ok_or(-soso_abi::EINVAL)?;
    require_import_owner(active)?;
    let region = active.session.scratch_region().ok_or(-soso_abi::EINVAL)?;
    if region.start_lba != start_lba {
        return Err(-soso_abi::EINVAL);
    }
    con_disco!(active, |dev| sosomfs::import::scratch_write(dev, region, offset, &data)
        .map_err(import_err))
}

pub fn scratch_read(start_lba: u64, offset: u64, buf_ptr: u64, buf_len: u64) -> Result<(), i64> {
    if buf_len == 0 {
        return Ok(());
    }
    let mut imp = IMPORT.lock();
    let active = imp.as_mut().ok_or(-soso_abi::EINVAL)?;
    require_import_owner(active)?;
    let region = active.session.scratch_region().ok_or(-soso_abi::EINVAL)?;
    if region.start_lba != start_lba {
        return Err(-soso_abi::EINVAL);
    }
    let mut tmp = alloc::vec![0; buf_len as usize];
    leer_scratch(active, region, offset, &mut tmp)?;
    crate::task::uaccess::copy_to_user(buf_ptr, &tmp)
}

fn leer_scratch(
    active: &mut ActiveImport,
    region: sosomfs::ScratchRegion,
    offset: u64,
    out: &mut [u8],
) -> Result<(), i64> {
    con_disco!(active, |dev| sosomfs::import::scratch_read(dev, region, offset, out)
        .map_err(import_err))
}

pub fn scratch_free() -> Result<(), i64> {
    let mut imp = IMPORT.lock();
    let active = imp.as_mut().ok_or(-soso_abi::EINVAL)?;
    active.session.scratch_free();
    Ok(())
}
