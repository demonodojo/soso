//! Admission plan for explicitly exported host directories.
//! A validated string is not a filesystem capability. The kernel must
//! atomically resolve and retain the source inode before exposing a mount.
use alloc::{format, string::String, vec::Vec};

pub const EXPORT_ROOT: &str = "/var/socker-bind";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bind {
    pub origen: String,
    pub destino: String,
    pub solo_lectura: bool,
}

fn normalizada(ruta: &str) -> bool {
    ruta.starts_with('/') && ruta.len() > 1 && ruta.len() <= 256
        && !ruta.contains(['\n', '\r', '\0', '\t', '|', ':'])
        && ruta[1..].split('/').all(|c| !matches!(c, "" | "." | ".." | ".socker-ocultos" | "@v12"))
}

impl Bind {
    /// Initial policy: directory sources explicitly exported by the host.
    /// No implicit host directory creation, relative traversal, or root bind.
    pub fn validar(origen: &str, destino: &str, solo_lectura: bool) -> Result<Self, String> {
        if !normalizada(origen) || !origen.strip_prefix(EXPORT_ROOT).is_some_and(|s| s.starts_with('/') && s.len() > 1) {
            return Err("bind requiere un directorio exportado bajo /var/socker-bind".into());
        }
        if !normalizada(destino) || destino == "/models" || destino.starts_with("/models/") {
            return Err("destino bind no válido".into());
        }
        Ok(Self { origen: origen.into(), destino: destino.into(), solo_lectura })
    }
}

/// Validate destinations against both named and bind mounts; reject mixed
/// aliases of the same or nested host roots before any side effects.
pub fn validar_conjunto(binds: &[Bind], nombrados: &[(String, String)]) -> Result<(), String> {
    fn solapa(a: &str, b: &str) -> bool {
        a == b || a.strip_prefix(b).is_some_and(|s| s.starts_with('/'))
            || b.strip_prefix(a).is_some_and(|s| s.starts_with('/'))
    }
    let mut vistos: Vec<&Bind> = Vec::new();
    for b in binds {
        Bind::validar(&b.origen, &b.destino, b.solo_lectura)?;
        if nombrados.iter().any(|(_, d)| solapa(&b.destino, d))
            || vistos.iter().any(|v| solapa(&b.destino, &v.destino) || solapa(&b.origen, &v.origen)) {
            return Err(format!("bind solapado: {}", b.destino));
        }
        vistos.push(b);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solo_exportaciones_explicitas() {
        assert!(Bind::validar("/var/socker-bind/proyecto/data", "/data", true).is_ok());
        for v in ["/", "/etc", "/models/x", "/var/socker-bind", "/var/socker-bind2/x", "/var/socker-bind/a/../b", "/var/socker-bind//a", "/var/socker-bind/a/", "/var/socker-bind/@v12", "./data", "/var/socker-bind/a\0b"] {
            assert!(Bind::validar(v, "/data", true).is_err(), "{v:?}");
        }
        for d in ["/", "/models", "/models/a", "/a/../b", "/a/.socker-ocultos"] {
            assert!(Bind::validar("/var/socker-bind/data", d, true).is_err());
        }
    }

    #[test]
    fn alias_y_solapamientos() {
        let a = Bind::validar("/var/socker-bind/a", "/data", true).unwrap();
        let b = Bind::validar("/var/socker-bind/ab", "/data2", false).unwrap();
        assert!(validar_conjunto(&[a.clone(), b], &[]).is_ok());
        for b in [
            Bind::validar("/var/socker-bind/a/sub", "/other", false).unwrap(),
            Bind::validar("/var/socker-bind/b", "/data/sub", false).unwrap(),
            Bind::validar("/var/socker-bind/a", "/other", false).unwrap(),
        ] { assert!(validar_conjunto(&[a.clone(), b], &[]).is_err()); }
        assert!(validar_conjunto(&[a], &[("vol".into(), "/data/sub".into())]).is_err());
    }
}
