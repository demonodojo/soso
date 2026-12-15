//! Ordered overlays for the supported Compose YAML subset.
//! Resolve every input before merging; quote values to prevent a second expansion.
use super::yaml::{self, Campo, Elemento};
use alloc::{format, string::String, vec::Vec};

#[derive(PartialEq)]
enum Nodo {
    Escalar(String),
    Mapa(Vec<(String, Nodo)>),
    Lista(Vec<ElementoPropio>),
}

#[derive(PartialEq)]
enum ElementoPropio {
    Texto(String),
    Mapa(Vec<(String, String)>),
}

fn clave(k: &str) -> Result<(), String> {
    if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) {
        return Err("clave no soportada en overlay Compose".into());
    }
    Ok(())
}

fn texto(s: String) -> Result<String, String> {
    if s.contains(['\n', '\r', '\0', '\t']) {
        return Err("escalar multilínea o con controles no soportado en overlay".into());
    }
    Ok(s)
}

fn mapa(campos: Vec<Campo<'_>>, nivel: usize) -> Result<Vec<(String, Nodo)>, String> {
    if nivel > 32 {
        return Err("overlay Compose demasiado profundo".into());
    }
    let mut salida = Vec::new();
    for campo in campos {
        clave(campo.clave)?;
        let nodo = if campo.es_lista() {
            let mut elementos = Vec::new();
            for elemento in campo.lista_mixta()? {
                elementos.push(match elemento {
                    Elemento::Texto(s) => ElementoPropio::Texto(texto(s)?),
                    Elemento::Mapa(m) => {
                        let mut valores = Vec::new();
                        for (k, v) in m {
                            clave(&k)?;
                            valores.push((k, texto(v)?));
                        }
                        ElementoPropio::Mapa(valores)
                    }
                });
            }
            Nodo::Lista(elementos)
        } else if !campo.hijos.is_empty() || campo.valor == "{}" {
            Nodo::Mapa(mapa(campo.mapa()?, nivel + 1)?)
        } else if matches!(campo.valor, "" | "null" | "Null" | "NULL" | "~") {
            // Empty resource declarations are valid maps in the supported subset.
            // Other null semantics are not implemented.
            if nivel == 1 {
                Nodo::Mapa(Vec::new())
            } else {
                return Err(format!("null no soportado en overlay: {}", campo.clave));
            }
        } else {
            Nodo::Escalar(texto(campo.texto()?)?)
        };
        salida.push((campo.clave.into(), nodo));
    }
    Ok(salida)
}

fn fusionar(a: &mut Vec<(String, Nodo)>, b: Vec<(String, Nodo)>, ruta: &str) -> Result<(), String> {
    for (k, nuevo) in b {
        let path = format!("{ruta}/{k}");
        let Some((_, viejo)) = a.iter_mut().find(|(nombre, _)| nombre == &k) else {
            a.push((k, nuevo));
            continue;
        };
        // Compose replaces command and healthcheck.test instead of appending.
        let servicio = ruta.starts_with("/services/") && ruta.matches('/').count() == 2;
        let healthcheck = ruta.starts_with("/services/") && ruta.ends_with("/healthcheck")
            && ruta.matches('/').count() == 3;
        if (servicio && k == "command") || (healthcheck && k == "test") {
            *viejo = nuevo;
            continue;
        }
        match (viejo, nuevo) {
            (Nodo::Mapa(a), Nodo::Mapa(b)) => fusionar(a, b, &path)?,
            (Nodo::Escalar(a), Nodo::Escalar(b)) => *a = b,
            (Nodo::Lista(a), Nodo::Lista(b)) if *a == b => {
                // Identical lists need no merge for unique resources, but
                // other sequences can have append semantics. Fail closed.
                return Err(format!("fusión de secuencias aún no soportada: {path}"));
            }
            _ => return Err(format!("fusión de tipos o secuencias aún no soportada: {path}")),
        }
    }
    Ok(())
}

fn citar(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn emitir(m: &[(String, Nodo)], nivel: usize, out: &mut String) {
    let sangria = " ".repeat(nivel);
    for (k, n) in m {
        out.push_str(&format!("{sangria}{k}:"));
        match n {
            Nodo::Escalar(s) => out.push_str(&format!(" {}\n", citar(s))),
            Nodo::Mapa(m) if m.is_empty() => out.push_str(" {}\n"),
            Nodo::Mapa(m) => {
                out.push('\n');
                emitir(m, nivel + 2, out);
            }
            Nodo::Lista(l) if l.is_empty() => out.push_str(" []\n"),
            Nodo::Lista(l) => {
                out.push('\n');
                for elemento in l {
                    match elemento {
                        ElementoPropio::Texto(s) => out.push_str(&format!("{sangria}  - {}\n", citar(s))),
                        ElementoPropio::Mapa(m) => {
                            for (i, (k, v)) in m.iter().enumerate() {
                                let prefijo = if i == 0 { "  - " } else { "    " };
                                out.push_str(&format!("{sangria}{prefijo}{k}: {}\n", citar(v)));
                            }
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn combinar(textos: &[&str], dotenv: &str, entorno: &str) -> Result<String, String> {
    let variables = yaml::variables(dotenv, entorno)?;
    let mut resultado = Vec::new();
    for (i, documento) in textos.iter().enumerate() {
        let parcial = (|| {
            let lineas = yaml::lineas(documento, &variables)?;
            let campos = mapa(yaml::mapa(&lineas)?, 0)?;
            fusionar(&mut resultado, campos, "")
        })();
        parcial.map_err(|e: String| format!("archivo Compose {}: {e}", i + 1))?;
    }
    let mut salida = String::new();
    emitir(&resultado, 0, &mut salida);
    Ok(salida)
}

#[cfg(test)]
mod tests {
    use super::super::parsear_archivos;

    #[test]
    fn merge_maps_scalars_commands_and_dependencies() {
        let base = "services:\n  web:\n    image: minima\n    environment:\n      MODE: dev\n      KEEP: yes\n    command: [echo, old]\n    volumes: [datos:/data]\n  db:\n    image: minima\nvolumes:\n  datos: {}\n";
        let override_ = "services:\n  web:\n    image: ${IMAGE:-minima}\n    environment:\n      MODE: prod\n      TOKEN: ${TOKEN}\n    command: echo new\n    depends_on: [db]\n";
        let p = parsear_archivos(&[base, override_], "demo", None, "", "TOKEN=x # y, $NO\n").unwrap();
        assert_eq!(p.servicios[0].nombre, "db");
        let s = &p.servicios[1];
        assert_eq!(s.entorno, ["MODE=prod", "KEEP=yes", "TOKEN=x # y, $NO"]);
        assert_eq!(s.comando, ["/bin/sosh", "-c", "echo new"]);
        assert_eq!(s.volumenes[0].0, "demo-datos");
    }

    #[test]
    fn merge_does_not_skip_interpolation_or_unsupported_options() {
        let base = "services:\n  app:\n    image: $MISSING\n";
        let overlay = "services:\n  app:\n    image: minima\n";
        assert!(parsear_archivos(&[base, overlay], "demo", None, "", "").is_err());
        let base = "services:\n  app:\n    image: minima\n    privileged: true\n";
        assert!(parsear_archivos(&[base, overlay], "demo", None, "", "").is_err());
        let base = "services:\n  app:\n    image: minima\n    ports: [8080:80]\n";
        let overlay = "services:\n  app:\n    ports: [8081:81]\n";
        assert!(parsear_archivos(&[base, overlay], "demo", None, "", "").is_err());
        assert!(parsear_archivos(&[], "demo", None, "", "").is_err());
    }
}
