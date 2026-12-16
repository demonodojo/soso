//! Profile selection is independent of guest I/O and of service fingerprints.
use super::yaml::Campo;
use alloc::{format, string::String, vec, vec::Vec};

fn nombre(s: &str) -> bool {
    s.len() >= 2 && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

struct Servicio<'a, 'b> {
    campo: &'a Campo<'b>,
    perfiles: Vec<String>,
    depende: Vec<String>,
}

fn activo(s: &Servicio<'_, '_>, activos: &[String]) -> bool {
    s.perfiles.is_empty() || activos.iter().any(|p| p == "*" || s.perfiles.contains(p))
}

pub(super) fn seleccionar<'a, 'b>(
    campos: &'a [Campo<'b>], perfiles: &[&str], alcance: super::Seleccion<'_>,
) -> Result<Vec<&'a Campo<'b>>, String> {
    let mut activos = Vec::new();
    for p in perfiles {
        if *p != "*" && !nombre(p) {
            return Err(format!("perfil no válido: {p}"));
        }
        activos.push(String::from(*p));
    }
    let mut servicios = Vec::new();
    for campo in campos {
        crate::nombre_valido(campo.clave)?;
        let mut s = Servicio { campo, perfiles: Vec::new(), depende: Vec::new() };
        for c in campo.mapa()? {
            match c.clave {
                "profiles" => {
                    s.perfiles = c.lista()?;
                    if s.perfiles.iter().any(|p| !nombre(p)) {
                        return Err("profiles contiene un nombre no válido".into());
                    }
                }
                "depends_on" if c.es_lista() => s.depende = c.lista()?,
                "depends_on" => s.depende = c.mapa()?.iter().map(|d| d.clave.into()).collect(),
                _ => (),
            }
        }
        servicios.push(s);
    }

    let objetivos = match alcance {
        super::Seleccion::ConDependencias(objetivos) => objetivos,
        super::Seleccion::Solo(nombre) => {
            let target = servicios.iter().find(|s| s.campo.clave == nombre)
                .ok_or_else(|| format!("servicio desconocido: {nombre}"))?;
            return Ok(vec![target.campo]);
        }
    };
    let mut elegidos = vec![false; servicios.len()];
    if objetivos.is_empty() {
        for (i, s) in servicios.iter().enumerate() {
            elegidos[i] = activo(s, &activos);
        }
    } else {
        for objetivo in objetivos {
            let i = servicios.iter().position(|s| s.campo.clave == *objetivo)
                .ok_or_else(|| format!("servicio desconocido: {objetivo}"))?;
            elegidos[i] = true;
            activos.extend(servicios[i].perfiles.iter().cloned());
        }
    }
    // Bounded fixed-point dependency closure. An inactive dependency is an
    // invalid Compose selection, not permission to start its whole profile.
    loop {
        let mut cambio = false;
        for (i, s) in servicios.iter().enumerate() {
            if !elegidos[i] { continue; }
            for d in &s.depende {
                let j = servicios.iter().position(|otro| otro.campo.clave == d.as_str())
                    .ok_or_else(|| format!("dependencia desconocida: {d}"))?;
                if !activo(&servicios[j], &activos) {
                    return Err(format!("{} depende de un servicio con perfil inactivo: {d}", s.campo.clave));
                }
                if !elegidos[j] {
                    elegidos[j] = true;
                    cambio = true;
                }
            }
        }
        if !cambio { break; }
    }
    Ok(servicios.into_iter().zip(elegidos).filter_map(|(s, elegido)| elegido.then_some(s.campo)).collect())
}

#[cfg(test)]
mod tests {
    use super::super::parsear_archivos_seleccionados;

    const YAML: &str = r#"services:
  db:
    image: minima
  web:
    image: minima
    depends_on: [db]
  debug:
    image: minima
    profiles: [debug]
    depends_on: [db]
    env_file: debug.env
    volumes: [datos:/data]
  tools:
    image: minima
    profiles: [debug]
volumes:
  datos: {}
"#;

    #[test]
    fn perfiles_default_wildcard_y_objetivos() {
        let p = parsear_archivos_seleccionados(&[YAML], "demo", None, "", "", &[], &[], |_| {
            Err("inactive env_file must not be read".into())
        }).unwrap();
        assert_eq!(p.servicios.iter().map(|s| s.nombre.as_str()).collect::<alloc::vec::Vec<_>>(), ["db", "web"]);
        assert!(p.volumenes.is_empty());
        for perfil in ["debug", "*"] {
            let p = parsear_archivos_seleccionados(&[YAML], "demo", None, "", "", &[perfil], &[], |_| Ok(Some("MODE=debug".into()))).unwrap();
            assert_eq!(p.servicios.len(), 4);
        }
        let p = parsear_archivos_seleccionados(&[YAML], "demo", None, "", "", &[], &["debug"], |_| Ok(Some("MODE=debug".into()))).unwrap();
        assert_eq!(p.servicios.iter().map(|s| s.nombre.as_str()).collect::<alloc::vec::Vec<_>>(), ["db", "debug"]);
        assert_eq!(p.volumenes.len(), 1);
    }

    #[test]
    fn perfiles_inactivos_dependencias_y_errores() {
        let bad = YAML.replace("depends_on: [db]", "depends_on: [debug]");
        assert!(parsear_archivos_seleccionados(&[&bad], "demo", None, "", "", &[], &[], |_| Ok(None)).is_err());
        assert!(parsear_archivos_seleccionados(&[YAML], "demo", None, "", "", &[], &["missing"], |_| Ok(None)).is_err());
        let bad = YAML.replace("profiles: [debug]", "profiles: [!bad]");
        assert!(parsear_archivos_seleccionados(&[&bad], "demo", None, "", "", &[], &[], |_| Ok(None)).is_err());
    }
}
