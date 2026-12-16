//! File-backed Compose secrets/configs admission plan.
//! Only descriptors cross this boundary. The guest never reads the payload.
use super::yaml::{self, Campo, Elemento};
use alloc::{format, string::String, vec::Vec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tipo { Secreto, Config }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recurso {
    pub tipo: Tipo,
    pub nombre: String,
    pub archivo: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub servicio: String,
    pub tipo: Tipo,
    pub recurso: String,
    pub destino: String,
    pub modo: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub recursos: Vec<Recurso>,
    pub grants: Vec<Grant>,
}

fn componentes(ruta: &str) -> bool {
    !ruta.is_empty() && ruta.len() <= 256
        && !ruta.contains(['\n', '\r', '\0', '\t', '|', ':'])
        && ruta.split('/').all(|c| !matches!(c, "" | "." | ".." | ".socker-ocultos" | "@v12"))
}

fn archivo(ruta: &str) -> bool {
    let ruta = ruta.strip_prefix("./").unwrap_or(ruta);
    // Initial provider is an explicit regular file relative to the project.
    // The guest must later enforce no symlink escape at open time.
    componentes(ruta)
}

pub(super) fn destino(tipo: Tipo, origen: &str, objetivo: Option<&str>) -> Result<String, String> {
    let predeterminado = match tipo {
        Tipo::Secreto => format!("/run/secrets/{origen}"),
        Tipo::Config => format!("/{origen}"),
    };
    let ruta = match objetivo {
        None => predeterminado,
        Some(t) if t.starts_with('/') => t.into(),
        Some(t) if tipo == Tipo::Secreto => format!("/run/secrets/{t}"),
        Some(t) => format!("/{t}"),
    };
    let rel = ruta.strip_prefix('/').ok_or("destino no absoluto")?;
    if !componentes(rel) || ruta == "/models" || ruta.starts_with("/models/") {
        return Err("destino de recurso Compose no válido".into());
    }
    Ok(ruta)
}

fn modo(v: &str) -> Result<u16, String> {
    let v = v.strip_prefix("0o").unwrap_or(v);
    let n = u16::from_str_radix(v, 8).map_err(|_| "modo de recurso no válido")?;
    // Only read permission bits are supported by the first runtime provider.
    // Do not silently drop requested ownership, write or executable bits.
    if n & !0o444 != 0 { return Err("modo de recurso sólo admite permisos de lectura".into()); }
    Ok(n)
}

fn declarar(c: &Campo<'_>, tipo: Tipo, plan: &mut Plan) -> Result<(), String> {
    for r in c.mapa()? {
        crate::nombre_valido(r.clave)?;
        let mut file = None;
        for campo in r.mapa()? {
            match campo.clave {
                "file" => file = Some(campo.texto()?),
                _ => return Err(format!("proveedor de recurso no soportado: {}", campo.clave)),
            }
        }
        let file = file.ok_or("recurso requiere file")?;
        if !archivo(&file) { return Err("file de recurso debe ser relativo y normalizado".into()); }
        plan.recursos.push(Recurso { tipo, nombre: r.clave.into(), archivo: file });
    }
    Ok(())
}

fn solapa(a: &str, b: &str) -> bool {
    a == b || a.strip_prefix(b).is_some_and(|s| s.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|s| s.starts_with('/'))
}

fn grants(c: &Campo<'_>, servicio: &str, tipo: Tipo, montajes: &[String], plan: &mut Plan) -> Result<(), String> {
    for entrada in c.lista_mixta()? {
        let (mut source, mut target, mut permisos) = (None, None, 0o444);
        match entrada {
            Elemento::Texto(s) => source = Some(s),
            Elemento::Mapa(m) => for (k, v) in m {
                match k.as_str() {
                    "source" => source = Some(v),
                    "target" => target = Some(v),
                    "mode" => permisos = modo(&v)?,
                    _ => return Err(format!("grant de recurso no soportado: {k}")),
                }
            },
        }
        let source = source.ok_or("grant requiere source")?;
        if !plan.recursos.iter().any(|r| r.tipo == tipo && r.nombre == source) {
            return Err("grant hace referencia a un recurso no declarado".into());
        }
        let target = destino(tipo, &source, target.as_deref())?;
        if montajes.iter().any(|d| solapa(&target, d))
            || plan.grants.iter().any(|g| g.servicio == servicio
                && (solapa(&target, &g.destino) || (g.tipo == tipo && g.recurso == source))) {
            return Err("grant duplicado o destino solapado".into());
        }
        plan.grants.push(Grant { servicio: servicio.into(), tipo, recurso: source, destino: target, modo: permisos });
    }
    Ok(())
}

/// Plan the effective resource declarations of one document without reading
/// secret values. For multi-file input, pass the already merged document.
pub fn planificar(texto: &str, dotenv: &str, entorno: &str) -> Result<Plan, String> {
    let vars = yaml::variables(dotenv, entorno)?;
    let expandido = yaml::expandir_anclas(texto)?;
    let lineas = yaml::lineas(&expandido, &vars)?;
    let campos = yaml::mapa(&lineas)?;
    desde_campos(&campos)
}

pub(super) fn desde_campos(campos: &[Campo<'_>]) -> Result<Plan, String> {
    let mut plan = Plan { recursos: Vec::new(), grants: Vec::new() };
    let mut servicios = None;
    for c in campos {
        match c.clave {
            "secrets" => declarar(c, Tipo::Secreto, &mut plan)?,
            "configs" => declarar(c, Tipo::Config, &mut plan)?,
            "services" => servicios = Some(c.mapa()?),
            _ => (),
        }
    }
    for servicio in servicios.ok_or("falta services")? {
        crate::nombre_valido(servicio.clave)?;
        let campos = servicio.mapa()?;
        let mut montajes = Vec::new();
        if !campos.iter().any(|c| matches!(c.clave, "secrets" | "configs")) { continue; }
        for c in &campos {
            if c.clave == "volumes" {
                for entrada in c.lista_mixta()? {
                    let s = super::entrada_volumen(entrada)?;
                    let (spec, _) = super::montaje(&s)?;
                    let (_, d) = spec.split_once(':').ok_or("volumen no válido")?;
                    if !d.starts_with('/') || !componentes(&d[1..]) {
                        return Err("destino de volumen no válido".into());
                    }
                    montajes.push(String::from(d));
                }
            }
        }
        for c in &campos {
            match c.clave {
                "secrets" => grants(c, servicio.clave, Tipo::Secreto, &montajes, &mut plan)?,
                "configs" => grants(c, servicio.clave, Tipo::Config, &montajes, &mut plan)?,
                _ => (),
            }
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    const YAML: &str = r#"services:
  app:
    image: minima
    secrets:
      - password
    configs:
      - source: config
        target: /etc/app.conf
        mode: '0440'
  worker:
    image: minima
    configs: [config]
secrets:
  password:
    file: ./private/password
configs:
  config:
    file: app.conf
"#;
    #[test]
    fn grants_aislados_por_servicio() {
        let p = planificar(YAML, "", "").unwrap();
        assert_eq!(p.recursos.len(), 2);
        assert_eq!(p.grants.len(), 3);
        assert_eq!(p.grants[0].destino, "/run/secrets/password");
        assert_eq!(p.grants[1].modo, 0o440);
        assert_eq!(p.grants[2].destino, "/config");
        assert!(p.grants.iter().all(|g| g.tipo != Tipo::Secreto || g.servicio == "app"));
    }
    #[test]
    fn recursos_rechazan_escapes_y_opciones_no_aplicadas() {
        for (a, b) in [
            ("./private/password", "../password"),
            ("./private/password", "/etc/password"),
            ("file: app.conf", "external: true"),
            ("file: app.conf", "environment: SECRET"),
            ("source: config", "source: unknown"),
            ("target: /etc/app.conf", "target: /run/secrets/password"),
            ("target: /etc/app.conf", "target: /models/test"),
            ("mode: '0440'", "mode: '0644'"),
            ("mode: '0440'", "uid: '1000'"),
            ("image: minima\n    secrets:", "image: minima\n    volumes: [datos:/run]\n    secrets:"),
        ] {
            assert!(planificar(&YAML.replace(a, b), "", "").is_err(), "{b}");
        }
    }
}
