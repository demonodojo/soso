//! Capas de solo lectura de socker (C2, `docs/PLAN-CONTENEDORES.md`).
//!
//! La raíz escribible del contenedor es `Process.raiz`; debajo hay capas de
//! solo lectura (`Process.capas`, de abajo arriba) compartidas entre
//! contenedores. Esta capa de traducción —nunca `vfs.rs`, que enruta por
//! inodo sin saber de procesos— decide dónde está de verdad un fichero:
//!
//! - **Leer**: gana la primera capa (escritura, luego de arriba abajo) que lo
//!   tenga y no esté oculto por un whiteout.
//! - **Escribir**: todo aterriza en la capa de escritura. La primera escritura
//!   sobre un fichero de una capa inferior hace *copy-up*: se copia a la
//!   escritura (creando los directorios que falten) y la capa compartida no se
//!   toca — así dos contenedores de la misma imagen no se pisan, y el host
//!   tampoco ve las escrituras ajenas.
//! - **Borrar**: si el fichero vive en la capa de escritura se borra de verdad
//!   (y si además existía debajo, se deja whiteout para no revivirlo); si sólo
//!   vive debajo, se anota un whiteout en `.socker-ocultos` dentro de la capa
//!   de escritura y la resolución lo salta.
//! - **Listar (`getdents`)**: se fusionan todas las capas con la de arriba
//!   tapando por nombre; los whiteouts eliminan su entrada.
//!
//! Las rutas que llegan aquí ya son **reales** (llevan la raíz puesta, ver
//! `abs_path_raiz`): `/var/contenedores/demo/rootfs` + `/bin/cat`. La virtual
//! se recupera recortando la raíz. `/models` ni se mira: la excepción de C0
//! (`path::sin_raiz`) lo deja fuera de la raíz y aquí tampoco se apila nada.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use soso_abi as abi;
use sosofs::FsError;

/// Nombre del directorio de whiteouts dentro de la capa de escritura.
pub const DIR_OCULTOS: &str = ".socker-ocultos";
/// Prefijo del fichero de whiteout de un nombre dentro de su directorio.
/// El resto del nombre es el nombre ocultado tal cual (max NAME_MAX bytes).
const PREFIJO_WHITEOUT: &str = ".w-";

/// Ruta real de `virtual_` dentro de la base `base` (raíz escribible o capa).
fn en(base: &str, virtual_: &str) -> String {
    if virtual_ == "/" {
        base.trim_end_matches('/').to_string()
    } else {
        let mut s = String::with_capacity(base.len() + virtual_.len());
        s.push_str(base.trim_end_matches('/'));
        s.push_str(virtual_);
        s
    }
}

/// Ruta virtual recortando la raíz `raiz` de la ruta real `real`.
/// Devuelve `None` si `real` no cuelga de `raiz`.
fn virtual_de(raiz: &str, real: &str) -> Option<String> {
    if raiz.is_empty() {
        return Some(real.to_string());
    }
    let base = raiz.trim_end_matches('/');
    if real == base {
        return Some("/".to_string());
    }
    real.strip_prefix(base).filter(|resto|resto.starts_with('/')).map(|resto| resto.to_string())
}

/// Ruta del whiteout de `virtual_` en la capa de escritura `raiz`:
/// `<raiz>/<dirpadre>/.socker-ocultos/.w-<nombre>`.
fn ruta_whiteout(raiz: &str, virtual_: &str) -> Option<String> {
    let padre = virtual_.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    let nombre = virtual_.rsplit('/').next()?;
    if padre.is_empty() {
        Some(format!("{raiz}/{DIR_OCULTOS}/{PREFIJO_WHITEOUT}{nombre}"))
    } else {
        Some(format!("{raiz}{padre}/{DIR_OCULTOS}/{PREFIJO_WHITEOUT}{nombre}"))
    }
}

/// El whiteout de `virtual_` en la capa de escritura `raiz`.
fn oculto(raiz: &str, capas: &[String], virtual_: &str) -> bool {
    if capas.is_empty() || raiz.is_empty() {
        return false;
    }
    match ruta_whiteout(raiz, virtual_) {
        Some(w) => crate::vfs::resolve(&w).is_ok(),
        None => false,
    }
}

/// Busca `virtual_` por capas, de arriba abajo.
///
/// Devuelve la ruta **real** ganadora y en qué capa vive (`None` = la de
/// escritura, `Some(i)` = la i-ésima de `capas` contando desde abajo).
/// `Err(ENOENT)` si nadie la tiene o está oculta por un whiteout.
pub fn buscar(raiz: &str, capas: &[String], virtual_: &str) -> Result<(String, Option<usize>), i64> {
    // La escritura manda sobre su propio whiteout: recrear un fichero borrado
    // lo vuelve a hacer visible sin esperar a que nadie limpie la marca.
    let real = en(raiz, virtual_);
    if crate::vfs::resolve(&real).is_ok() {
        return Ok((real, None));
    }
    if oculto(raiz, capas, virtual_) {
        return Err(-abi::ENOENT);
    }
    for (i, capa) in capas.iter().enumerate().rev() {
        let real = en(capa, virtual_);
        if crate::vfs::resolve(&real).is_ok() {
            return Ok((real, Some(i)));
        }
    }
    Err(-abi::ENOENT)
}

/// ¿Existe `virtual_` en alguna capa de solo lectura (ignore la escritura)?
/// Para `rename`: mover un fichero que también vive abajo exige dejar
/// whiteout en el origen aunque el ganador fuera la capa de escritura.
pub fn existe_en_alguna_capa(capas: &[String], virtual_: &str) -> bool {
    capas.iter().any(|c| crate::vfs::resolve(&en(c, virtual_)).is_ok())
}

/// ¿Existe `virtual_` visible (sin contar la escritura por separado)?
pub fn existe_visible(raiz: &str, capas: &[String], virtual_: &str) -> bool {
    buscar(raiz, capas, virtual_).is_ok()
}

/// Normaliza una ruta real que cuelga de la raíz a su forma virtual y
/// viceversa: atajo para los llamantes de syscall que ya prefijaron.
pub fn a_virtual(raiz: &str, real: &str) -> Option<String> {
    virtual_de(raiz, real)
}

/// Crea los directorios de `destino_padre` que no existan en la capa de
/// escritura, desde la raíz hacia abajo. `destino_padre` es una ruta real
/// dentro de `raiz`.
fn asegurar_padre(raiz: &str, destino_padre: &str) -> Result<(), i64> {
    let mtime = crate::time::wall_secs();
    let mut ruta = raiz.trim_end_matches('/').to_string();
    let mut en_padre = false;
    for comp in destino_padre.strip_prefix(raiz).unwrap_or("").split('/') {
        if comp.is_empty() {
            continue;
        }
        ruta.push('/');
        ruta.push_str(comp);
        if ruta == destino_padre {
            en_padre = true;
        }
        match crate::vfs::resolve(&ruta) {
            Ok(ino) => {
                let st = crate::vfs::stat_inode(ino).map_err(|e| fs_a_errno(e))?;
                if st.file_type != sosofs::layout::FT_DIR {
                    return Err(-abi::ENOTDIR);
                }
            }
            Err(_) => {
                let padre_ruta = ruta.rfind('/').map(|i| &ruta[..i]).unwrap_or("/");
                let pino = crate::vfs::resolve(padre_ruta).map_err(fs_a_errno)?;
                crate::vfs::mkdir(pino, comp, mtime).map_err(fs_a_errno)?;
            }
        }
        if en_padre {
            break;
        }
    }
    Ok(())
}

fn fs_a_errno(e: FsError) -> i64 {
    super::syscall::fs_errno(e)
}

/// `vfs::mkdir` por ruta: el padre ya existe (la raíz o la cadena creada).

/// Copy-up de `virtual_` a la capa de escritura, si aún no está allí.
///
/// Lee el contenido de la capa ganadora (si es un fichero regular) y lo crea
/// en la escritura con los directorios intermedios. Si ya está en la
/// escritura, no hace nada. Si no existe en ningún sitio, `ENOENT`. Si es un
/// directorio, sólo garantiza la cadena de directorios en la escritura (el
/// contenido sigue viniendo de las capas al listar).
///
/// Devuelve la ruta **real** en la capa de escritura.
pub fn copy_up(raiz: &str, capas: &[String], virtual_: &str) -> Result<String, i64> {
    let destino = en(raiz, virtual_);
    if crate::vfs::resolve(&destino).is_ok() {
        // Ya está arriba: cualquier whiteout que hubiera quedado de un
        // borrado anterior deja de valer (el fichero vuelve a existir).
        quitar_whiteout(raiz, virtual_);
        return Ok(destino);
    }
    let (origen, _capa) = buscar(raiz, capas, virtual_)?;
    let ino = crate::vfs::resolve(&origen).map_err(fs_a_errno)?;
    let st = crate::vfs::stat_inode(ino).map_err(fs_a_errno)?;
    let padre = destino.rsplit_once('/').map(|(p, _)| p).unwrap_or(raiz);
    asegurar_padre(raiz, padre)?;
    if st.file_type == sosofs::layout::FT_DIR {
        // Crear la cadena ya basta: `buscar` lo encontrará arriba.
    } else {
        let (_, nombre) = destino.rsplit_once('/')
            .unwrap_or((raiz, virtual_.rsplit('/').next().unwrap_or("")));
        let dir_ino = crate::vfs::resolve(padre).map_err(fs_a_errno)?;
        let mtime = crate::time::wall_secs();
        if st.file_type==sosofs::layout::FT_SYMLINK {
            let target=crate::vfs::readlink(ino).map_err(fs_a_errno)?;
            crate::vfs::symlink(dir_ino,nombre,&target,mtime).map_err(fs_a_errno)?;
        }else{
            let datos=crate::vfs::read_file(ino).map_err(fs_a_errno)?;
            crate::vfs::create_file(dir_ino,nombre,&datos,mtime).map_err(fs_a_errno)?;
        }
    }
    quitar_whiteout(raiz, virtual_);
    Ok(destino)
}

/// Pone el whiteout de `virtual_` en la capa de escritura.
pub fn poner_whiteout(raiz: &str, virtual_: &str) -> Result<(), i64> {
    let Some(w) = ruta_whiteout(raiz, virtual_) else {
        return Err(-abi::EINVAL);
    };
    if crate::vfs::resolve(&w).is_ok() {
        return Ok(());
    }
    let padre_w = w.rsplit_once('/').map(|(p, _)| p).unwrap_or(raiz);
    asegurar_padre(raiz, padre_w)?;
    let (_, nombre) = w.rsplit_once('/').unwrap_or((raiz, "w"));
    let dir_ino = crate::vfs::resolve(padre_w).map_err(fs_a_errno)?;
    let mtime = crate::time::wall_secs();
    crate::vfs::create_file(dir_ino, nombre, &[], mtime).map_err(fs_a_errno)?;
    Ok(())
}

/// Quita el whiteout de `virtual_` si lo hay.
pub fn quitar_whiteout(raiz: &str, virtual_: &str) {
    if let Some(w) = ruta_whiteout(raiz, virtual_) {
        if let Some((padre, nombre)) = w.rsplit_once('/') {
            if let Ok(dir) = crate::vfs::resolve(padre) {
                let _ = crate::vfs::unlink(dir, nombre);
            }
        }
    }
}

/// Borra `virtual_` según las reglas de capas y devuelve `Ok` si ha quedado
/// invisibile:
///
/// - en la escritura: se borra de verdad; si además existía debajo, se deja
///   whiteout para que no resucite;
/// - sólo debajo: whiteout;
/// - en ninguna: `ENOENT`.
///
/// `es_dir` lo dice el llamante (ya statió la ruta ganadora): los directorios
/// se borran con la misma regla, sin recursión (eso lo hace quien llama con
/// `getdents`/`unlink` de los hijos, como en C0).
pub fn borrar(raiz: &str, capas: &[String], virtual_: &str) -> Result<(), i64> {
    let en_escritura = en(raiz, virtual_);
    let hay_escritura = crate::vfs::resolve(&en_escritura).is_ok();
    let hay_debajo = capas.iter().any(|c| crate::vfs::resolve(&en(c, virtual_)).is_ok());
    if hay_escritura {
        let (padre, nombre) = en_escritura.rsplit_once('/')
            .ok_or(-abi::EINVAL)?;
        let dir = crate::vfs::resolve(padre).map_err(fs_a_errno)?;
        crate::vfs::unlink(dir, nombre).map_err(fs_a_errno)?;
        if hay_debajo {
            poner_whiteout(raiz, virtual_)?;
        }
        return Ok(());
    }
    if hay_debajo {
        if oculto(raiz, capas, virtual_) {
            return Err(-abi::ENOENT);
        }
        poner_whiteout(raiz, virtual_)?;
        return Ok(());
    }
    Err(-abi::ENOENT)
}

/// Listado fusionado de `virtual_` (un directorio visible) por capas.
///
/// De arriba abajo: la escritura tapa por nombre; los whiteouts de la
/// escritura eliminan la entrada inferior. El directorio `.socker-ocultos`
/// no se enseña (es infraestructura, no contenido del contenedor).
///
/// Devuelve `(nombre, inodo, tipo)` con el inodo y el tipo de la capa
/// ganadora.
pub fn entradas(
    raiz: &str,
    capas: &[String],
    virtual_: &str,
) -> Result<Vec<(String, u64, u8)>, i64> {
    use alloc::collections::BTreeMap;
    let mut vistos: BTreeMap<String, (u64, u8)> = BTreeMap::new();

    let mut fusionar = |base: &str, es_escritura: bool| -> Result<(), i64> {
        let real = en(base, virtual_);
        let Ok(dir_ino) = crate::vfs::resolve(&real) else {
            return Ok(());
        };
        let lista = crate::vfs::read_dir(dir_ino).map_err(fs_a_errno)?;
        for (nombre, ino) in lista {
            if es_escritura && nombre == DIR_OCULTOS {
                continue;
            }
            if vistos.contains_key(&nombre) {
                continue; // tapa la de arriba
            }
            if es_escritura {
                // En la escritura no hay whiteouts que filtrar aquí: los de
                // las capas inferiores se aplican al fusionar ésas.
            } else {
                let hijo = if virtual_ == "/" {
                    format!("/{nombre}")
                } else {
                    format!("{virtual_}/{nombre}")
                };
                if oculto(raiz, capas, &hijo) {
                    continue;
                }
            }
            let ft = crate::vfs::stat_inode(ino).map(|s| s.file_type).unwrap_or(0);
            vistos.insert(nombre, (ino, ft));
        }
        Ok(())
    };

    fusionar(raiz, true)?;
    for capa in capas.iter().rev() {
        fusionar(capa, false)?;
    }
    Ok(vistos.into_iter().map(|(n, (i, t))| (n, i, t)).collect())
}

/// Bytes que ocupa el árbol escribible `raiz` en disco (cuota C4).
///
/// Suma el `size` de cada fichero regular bajo `raiz`, recursivo. Los
/// directorios no cuentan (su metadata es despreciable frente al contenido)
/// y los whiteouts tampoco: son ficheros vacíos de la infraestructura.
/// `salto` permite plantar el recorrido si ya se ha superado el tope.
///
/// Esto es un recorrido completo bajo demanda: cuesta en proporción al
/// número de ficheros del contenedor. Por eso el kernel lo llama sólo en el
/// momento de publicar una escritura que crece el árbol —nunca en cada
/// `write`—, y con `salto` para parar en cuanto el total ya no cabe.
/// Si un `resolve`/`stat` falla a mitad, se suma lo que haya: contar de más
/// (negando una escritura legítima) sería peor que contar de menos aquí,
/// porque el siguiente volcado vuelve a contar desde cero.
pub fn ocupado(raiz: &str) -> Result<u64, i64> {
    fn recorrer(ruta: &str, total: &mut u64, salto: Option<u64>) -> Result<(), i64> {
        let ino = crate::vfs::resolve(ruta).map_err(fs_a_errno)?;
        let st = crate::vfs::stat_inode(ino).map_err(fs_a_errno)?;
        if st.file_type == sosofs::layout::FT_DIR {
            let entradas = crate::vfs::read_dir(ino).map_err(fs_a_errno)?;
            for (nombre, _hijo) in entradas {
                if nombre == DIR_OCULTOS {
                    continue;
                }
                let hija = if ruta == "/" {
                    format!("/{nombre}")
                } else {
                    format!("{ruta}/{nombre}")
                };
                recorrer(&hija, total, salto)?;
                if let Some(tope) = salto {
                    if *total > tope {
                        return Ok(());
                    }
                }
            }
        } else if st.file_type == sosofs::layout::FT_FILE {
            *total = total.saturating_add(st.size.get());
        }
        Ok(())
    }
    if raiz.is_empty() {
        return Ok(0);
    }
    let mut total = 0u64;
    recorrer(raiz, &mut total, None)?;
    Ok(total)
}

/// Como [`ocupado`], pero para un padre ya resuelto a inodo: el tamaño de dos
/// ficheros cualesquiera se conoce sin recorrer. Aquí `salto` transporta el
/// tope y el recorrido se detiene en cuanto el total lo supera: la cuota es
/// un booleano «cabe/no cabe» y el total exacto no hace falta.
fn ocupado_hasta(raiz: &str, tope: u64) -> Result<u64, i64> {
    fn recorrer(ruta: &str, total: &mut u64, tope: u64) -> Result<(), i64> {
        if *total > tope {
            return Ok(());
        }
        let ino = crate::vfs::resolve(ruta).map_err(fs_a_errno)?;
        let st = crate::vfs::stat_inode(ino).map_err(fs_a_errno)?;
        if st.file_type == sosofs::layout::FT_DIR {
            let entradas = crate::vfs::read_dir(ino).map_err(fs_a_errno)?;
            for (nombre, _hijo) in entradas {
                if nombre == DIR_OCULTOS {
                    continue;
                }
                let hija = if ruta == "/" {
                    format!("/{nombre}")
                } else {
                    format!("{ruta}/{nombre}")
                };
                recorrer(&hija, total, tope)?;
            }
        } else if st.file_type == sosofs::layout::FT_FILE {
            *total = total.saturating_add(st.size.get());
        }
        Ok(())
    }
    if raiz.is_empty() {
        return Ok(0);
    }
    let mut total = 0u64;
    recorrer(raiz, &mut total, tope)?;
    Ok(total)
}

/// El padre real (en la capa de escritura) de `virtual_`, garantizando la
/// cadena de directorios. Para `mkdir`/`create` dentro de un directorio que
/// sólo existe en capas inferiores: la escritura recibe la cadena.
pub fn padre_escritura(raiz: &str, capas: &[String], virtual_: &str) -> Result<(u64, String), i64> {
    let _ = capas;
    let (padre, nombre) = virtual_.rsplit_once('/')
        .ok_or(-abi::EINVAL)?;
    let padre_real = if padre.is_empty() { raiz.to_string() } else { en(raiz, padre) };
    asegurar_padre(raiz, &padre_real)?;
    let dir = crate::vfs::resolve(&padre_real).map_err(fs_a_errno)?;
    Ok((dir, nombre.to_string()))
}


