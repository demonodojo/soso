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
/// No global mounts are implicitly visible inside a container.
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
    Ok(out)
}

/// Reserved global mount path, used to reject host mount/layer declarations.
/// It is not an exception to the confined path resolver.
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

/// Mount admission metadata is inherited with the namespace, never inferred
/// from userland at write time.
#[derive(Clone, Debug)]
pub struct Montaje {
    pub destino: String,
    pub origen: String,
    pub solo_lectura: bool,
    /// `origen` is one regular file, not a directory (Compose configs).
    pub fichero: bool,
    pub(crate) _export: Option<alloc::sync::Arc<crate::vfs::Export>>,
}

impl Montaje {
    pub fn contiene_real(&self, ruta: &str) -> bool {
        ruta.strip_prefix(self.origen.as_str())
            .is_some_and(|s| s.is_empty() || s.starts_with('/'))
    }
}

/// Traduce una ruta virtual ya normalizada. Un prefijo parcial de componente
/// (por ejemplo /datos2 frente a /datos) no pertenece al volumen.
pub fn en_volumen(montajes: &[Montaje], ruta: &str) -> Option<String> {
    montajes.iter().find_map(|m| {
        let sufijo = ruta.strip_prefix(m.destino.as_str())?;
        (sufijo.is_empty() || sufijo.starts_with('/')).then(|| alloc::format!("{}{sufijo}", m.origen))
    })
}

 /// Walk the virtual namespace, following each visible link in context.
 /// Returns a canonical virtual path; a missing final component is allowed
 /// for creation. Mounts and layers are selected anew after each expansion.
pub fn follow_links(raiz:&str,capas:&[String],montajes:&[Montaje],cwd:&str,raw:&str,follow_final:bool,allow_missing:bool)->Result<String,i64>{
    use alloc::collections::VecDeque;
    use alloc::vec::Vec;
    // Preserve the native path-length contract (N-012) before traversal:
    // oversized input is ENAMETOOLONG, including a relative path plus cwd.
    let raw_len = if raw.starts_with('/') {
        raw.len()
    } else {
        raw.len().saturating_add(if cwd == "/" { 1 } else { cwd.len().saturating_add(1) })
    };
    if raw_len > PATH_MAX { return Err(-abi::ENAMETOOLONG); }
    if raw.is_empty() || raw.as_bytes().contains(&0) { return Err(-abi::EINVAL); }
    let mut pending:VecDeque<String>=if raw.starts_with('/') {VecDeque::new()} else {
        cwd.split('/').filter(|c|!c.is_empty()).map(String::from).collect()
    };
    pending.extend(raw.split('/').filter(|c|!c.is_empty()).map(String::from));
    let mut done:Vec<String>=Vec::new();
    let mut links=0;
    while let Some(comp)=pending.pop_front(){
        if comp=="."{continue}
        if comp==".."{done.pop();continue}
        if comp==".socker-ocultos" && !raiz.is_empty(){return Err(-abi::ENOENT)}
        done.push(comp);
        let v=alloc::format!("/{}",done.join("/"));
        if v.len()>PATH_MAX{return Err(-abi::ENAMETOOLONG)}
        let real=if let Some(real)=en_volumen(montajes,&v){Ok(real)}
            else if raiz.is_empty(){Ok(v.clone())}
            else if capas.is_empty(){abs_path_raiz(raiz,"/",&v)}
            else {super::capas::buscar(raiz,capas,&v).map(|(r,_)|r)};
        let follow = follow_final || !pending.is_empty() || raw.ends_with('/');
        let probe = real.and_then(|r| crate::vfs::probe_component(&r, follow).map_err(super::syscall::fs_errno));
        let (kind, target) = match probe {
            Ok(value) => value,
            Err(e) if e == -abi::ENOENT && pending.is_empty() && allow_missing => return Ok(v),
            Err(e) => return Err(e),
        };
        if let Some(target) = target {
            links+=1;if links>40{return Err(-40)}
            if target.is_empty() { return Err(-abi::ENOENT); }
            if target.as_bytes().contains(&0) { return Err(-abi::EINVAL); }
            done.pop();
            if target.starts_with('/'){done.clear()}
            if target.len()+pending.iter().map(|s|s.len()+1).sum::<usize>()>4096{return Err(-abi::ENAMETOOLONG)}
            for part in target.split('/').rev().filter(|s|!s.is_empty()){pending.push_front(String::from(part))}
        } else if (!pending.is_empty() || raw.ends_with('/')) && kind!=sosofs::layout::FT_DIR {
            return Err(-abi::ENOTDIR)
        }
    }
    Ok(alloc::format!("/{}",done.join("/")))
}
