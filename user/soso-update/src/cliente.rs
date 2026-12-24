//! ¿Hay un `soso-update` más nuevo que éste? Llega por el catálogo de paquetes
//! y no con la release, así que nadie más lo diría a tiempo: actualizar con un
//! cliente viejo es justo lo que suele fallar.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use libsoso::{print, println, sys};
use soso_pkg_core::conf::Conf;
use soso_pkg_core::{Indice, Manifest};
use soso_update_core::semver::SemVer;

use crate::{net, read_file, read_file_bytes};

const NOMBRE: &str = "soso-update";
const RUTA: &str = "/bin/soso-update";
const MAX_TXT: usize = 256 * 1024;

pub enum Paso {
    /// Seguir con este mismo programa.
    Seguir,
    /// Ya lo hizo la versión nueva; éste es su código de salida.
    Hecho(u8),
}

/// Opciones que son de aquí, retiradas de `parts` para que nadie más las vea.
struct Opciones { catalogo: Option<String>, si: bool, omitir: bool }

fn separar(parts: &mut Vec<String>) -> Opciones {
    let mut o = Opciones { catalogo: None, si: false, omitir: false };
    let mut i = 0;
    while i < parts.len() {
        match parts[i].as_str() {
            "--catalogo" if i + 1 < parts.len() => { parts.remove(i); o.catalogo = Some(parts.remove(i)); }
            "--cliente-nuevo" => { parts.remove(i); o.si = true; }
            "--mismo-cliente" => { parts.remove(i); o.omitir = true; }
            // Un origen local es para trabajar sin red.
            "--local" => { o.omitir |= o.catalogo.is_none() && !parts.iter().any(|p| p == "--catalogo"); i += 1; }
            _ => i += 1,
        }
    }
    o
}

/// La versión publicada, si es posterior a la que está en marcha. `None` en la
/// instalada es «no se sabe»: entonces cualquiera publicada se ofrece.
fn ofrecer<'a>(publicada: &'a str, instalada: Option<&SemVer>) -> Option<&'a str> {
    let nueva = soso_pkg_core::parse_version(publicada)?;
    let orden = |v: &SemVer| (v.major, v.minor, v.patch);
    instalada.is_none_or(|v| orden(&nueva) > orden(v)).then_some(publicada)
}

/// Versión del ejecutable de `/bin`: la del paquete registrado si es el suyo,
/// y si no la que trae el sistema.
fn instalada() -> Option<SemVer> {
    let registrada = read_file(&format!("/var/paquetes/{NOMBRE}/paquete.txt"), MAX_TXT)
        .and_then(|t| Manifest::parse(&t).ok());
    if let Some(man) = registrada {
        let hash = read_file_bytes(RUTA, 32 << 20).map(|b| soso_update_core::hash::hex_sha256(&b));
        if man.files.iter().any(|f| f.path == "bin/soso-update" && Some(&f.hash_hex) == hash.as_ref()) {
            return Some(man.version);
        }
    }
    let sistema = read_file("/share/paquetes/indice.txt", MAX_TXT)?;
    let version = Indice::parse(&sistema).ok()?.mejor(NOMBRE)?.version_raw.clone();
    soso_pkg_core::parse_version(&version)
}

fn publicada(catalogo: Option<&str>) -> Option<String> {
    let texto = match catalogo {
        Some(dir) => read_file(&format!("{}/indice.txt", dir.trim_end_matches('/')), MAX_TXT)?,
        None => {
            // Sólo el origen principal: `soso-update` no lo publica nadie más.
            let conf = Conf::parse(&read_file("/etc/paquetes.conf", 4096).unwrap_or_default());
            let base = conf.origenes_efectivos().into_iter().next()?;
            let bytes = net::https_get_bytes(&soso_pkg_core::urls::indice_url(&base), None).ok()?;
            String::from_utf8(bytes).ok()?
        }
    };
    Some(Indice::parse(&texto).ok()?.mejor(NOMBRE)?.version_raw.clone())
}

fn lanzar(ruta: &str, argv: &[&str]) -> Option<u8> {
    let pid = sys::spawn_io_full(ruta, argv, &[], [0, 1, 2, soso_abi::FD_KERNEL_LOG]);
    if pid < 0 { return None; }
    loop {
        match sys::waitpid(pid, 0) {
            Ok(Some((_, tipo, codigo))) if tipo == soso_abi::WAIT_EXIT => return Some(codigo),
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

/// Antes de `comprobar` y `aplicar`. Sin red o sin respuesta se sigue: esto
/// avisa, no decide si la máquina se puede actualizar.
pub fn comprobar(parts: &mut Vec<String>, elevado: bool) -> Paso {
    let o = separar(parts);
    if o.omitir { return Paso::Seguir; }
    let Some(version) = publicada(o.catalogo.as_deref()) else { return Paso::Seguir };
    if ofrecer(&version, instalada().as_ref()).is_none() { return Paso::Seguir; }
    println!("Hay una versión nueva de soso-update: {version}");
    if !o.si {
        if !sys::isatty(0) {
            println!("  para instalarla: soso-pkg actualizar soso-update");
            return Paso::Seguir;
        }
        print!("¿Instalarla antes de seguir? [S/n] ");
        let r = match libsoso::linea::Lector::new().siguiente() { Ok(Some(t)) => t.trim().to_string(), _ => "n".into() };
        if matches!(r.chars().next(), Some('n' | 'N')) { return Paso::Seguir; }
    }
    let mut orden = alloc::vec!["soso-pkg", "actualizar", NOMBRE];
    if let Some(dir) = &o.catalogo { orden.extend(["--origen", dir.as_str()]); }
    if lanzar("/bin/soso-pkg", &orden) != Some(0) {
        println!("soso-update: no pude instalar la versión nueva; sigo con la que hay");
        return Paso::Seguir;
    }
    // En v12 el permiso es de este proceso y no se hereda: hay que pedirlo
    // para la nueva, y el kernel lo da si su firma es válida.
    if elevado { sys::cap_request(soso_abi::cap_mascara("SystemUpdate").unwrap_or(0)); }
    let mut argv = alloc::vec![NOMBRE];
    argv.extend(parts.iter().map(String::as_str));
    argv.push("--mismo-cliente");
    match lanzar(RUTA, &argv) {
        Some(codigo) => Paso::Hecho(codigo),
        None => {
            println!("soso-update: no pude pasar a la versión nueva; vuelve a lanzar la orden");
            Paso::Hecho(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_later_version_is_offered() {
        let v = |t: &str| soso_pkg_core::parse_version(t);
        assert_eq!(ofrecer("0.1.24", v("0.1.23").as_ref()), Some("0.1.24"));
        assert_eq!(ofrecer("0.1.23", v("0.1.23").as_ref()), None);
        assert_eq!(ofrecer("0.1.9", v("0.1.23").as_ref()), None);
        assert_eq!(ofrecer("0.1.9", None), Some("0.1.9"));
        assert_eq!(ofrecer("rota", None), None);
    }

    #[test]
    fn own_options_do_not_reach_the_command() {
        let args = |t: &str| t.split(' ').map(String::from).collect::<Vec<_>>();
        let mut p = args("aplicar --forzar --catalogo /tmp/c --cliente-nuevo --local /tmp/r");
        let o = separar(&mut p);
        assert_eq!(p, args("aplicar --forzar --local /tmp/r"));
        assert!(o.si && !o.omitir && o.catalogo.as_deref() == Some("/tmp/c"));
        assert!(separar(&mut args("aplicar --local /tmp/r")).omitir);
        let mut p = args("aplicar --mismo-cliente");
        assert!(separar(&mut p).omitir);
        assert_eq!(p, args("aplicar"));
    }
}
