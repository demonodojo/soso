//! Resolución de rutas relativas al cwd del proceso.

use alloc::string::String;
use soso_abi as abi;

pub const PATH_MAX: usize = 256;

/// Une `cwd` con `path` (si es relativa) y normaliza `.` / `..`.
///
/// **Una sola reserva.** La versión anterior hacía cinco —el `cwd.clone()` del
/// llamante, la concatenación intermedia, el `Vec` de componentes, el `join` y
/// la cadena final—, y en soso eso no es un detalle: el asignador del kernel
/// audita su tabla de bloques vivos en cada reserva, así que **cada `alloc`
/// cuesta ~243 000 ciclos**
/// ([N-013](../../../../docs/self-improvement/native/N-013.md)). Esto lo paga
/// **todas** las llamadas al sistema que llevan una ruta, no sólo `stat`.
///
/// La semántica no cambia, incluido el detalle de que una ruta cuya forma
/// **sin normalizar** pasa de `PATH_MAX` se rechaza aunque al normalizarla
/// quedara corta: por eso el largo se comprueba contra la longitud que
/// *tendría* la concatenación, que se calcula sin construirla.
pub fn abs_path(cwd: &str, path: &str) -> Result<String, i64> {
    abs_path_raiz("", cwd, path)
}

/// Como [`abs_path`], pero devuelve la ruta **real** de un proceso encerrado
/// en `raiz` (socker, `docs/PLAN-CONTENEDORES.md`). `raiz` vacía = sin raíz.
///
/// `cwd` y `path` son rutas **virtuales** (las que ve el proceso). La raíz se
/// pone delante y luego se normaliza con un suelo en su longitud: `..` nunca
/// baja de ahí, igual que en `/` sin raíz. Normalizar después de concatenar
/// sin ese suelo sería el agujero: `../../..` saldría del contenedor.
///
/// La misma reserva única de siempre: la raíz entra en la capacidad inicial.
/// `PATH_MAX` se mide sobre la parte virtual, que es la que escribe el usuario.
///
/// Excepción: `/models` (sosomfs, otro montaje, varios GiB de pesos) no se
/// prefija; ver [`sin_raiz`].
pub fn abs_path_raiz(raiz: &str, cwd: &str, path: &str) -> Result<String, i64> {
    if path.len() > PATH_MAX {
        return Err(-abi::ENAMETOOLONG);
    }
    let absoluta = path.starts_with('/');
    // Lo que habría medido la concatenación intermedia de antes.
    let largo_crudo = if absoluta {
        path.len()
    } else if cwd == "/" {
        1 + path.len()
    } else {
        cwd.len() + 1 + path.len()
    };
    if largo_crudo > PATH_MAX {
        return Err(-abi::ENAMETOOLONG);
    }

    let suelo = raiz.len();
    let mut out = String::with_capacity(suelo + largo_crudo + 1);
    out.push_str(raiz);
    if !absoluta {
        for comp in cwd.split('/') {
            empujar(&mut out, comp, suelo);
        }
    }
    for comp in path.split('/') {
        empujar(&mut out, comp, suelo);
    }
    // Con raíz, la raíz misma ya es una ruta real válida: «/» virtual = ella.
    if out.is_empty() {
        out.push('/');
    }
    if out.len() - suelo > PATH_MAX {
        return Err(-abi::ENAMETOOLONG);
    }
    if suelo > 0 && sin_raiz(&out[suelo..]) {
        out.replace_range(..suelo, "");
    }
    Ok(out)
}

/// Rutas virtuales que **no** se encierran en la raíz del contenedor.
///
/// `/models` vive en sosomfs y `vfs.rs` lo enruta por el prefijo de la ruta:
/// prefijado acabaría en sosofs, dentro del árbol del contenedor, y no
/// encontraría los pesos. La tabla de excepciones está aquí y sólo aquí.
pub fn sin_raiz(virtual_: &str) -> bool {
    virtual_ == "/models" || virtual_.starts_with("/models/")
}

/// Añade un componente ya separado, aplicando `.` y `..`.
///
/// `out` está siempre o vacío o en forma `/a/b`: nunca acaba en `/`. Así
/// `..` es quitar desde la última barra, y subir desde la raíz **no hace
/// nada** — que es la contención que impide salirse de `/` con `../..`.
///
/// `suelo` es la longitud de la raíz del contenedor (0 sin raíz): `..` no
/// recorta por debajo, así que tampoco se sale de ella.
fn empujar(out: &mut String, comp: &str, suelo: usize) {
    match comp {
        "" | "." => {}
        ".." => {
            if let Some(i) = out.rfind('/') {
                if i >= suelo {
                    out.truncate(i);
                }
            }
        }
        name => {
            out.push('/');
            out.push_str(name);
        }
    }
}

/// Traduce una ruta virtual ya normalizada. Un prefijo parcial de componente
/// (por ejemplo /datos2 frente a /datos) no pertenece al volumen.
pub fn en_volumen(montajes: &[(String, String)], ruta: &str) -> Option<String> {
    montajes.iter().find_map(|(destino, origen)| {
        let sufijo = ruta.strip_prefix(destino.as_str())?;
        (sufijo.is_empty() || sufijo.starts_with('/')).then(|| alloc::format!("{origen}{sufijo}"))
    })
}
