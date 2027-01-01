//! Validate desired replica sets before any runtime reconciliation.
//! Stable first replica preserves existing Socker container names; future
//! lifecycle reconciliation must discover owned instances, not delete names
//! merely because they share a prefix.
use super::Proyecto;
use alloc::{format, string::{String, ToString}, vec::Vec};

pub const MAX_REPLICAS: u32 = 64;
const MAX_INSTANCIAS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instancia {
    pub servicio: String,
    pub contenedor: String,
    pub replica: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Escala {
    pub servicio: String,
    pub replicas: u32,
}

pub(super) fn cantidad(n: &str) -> Result<u32, String> {
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return Err("scale requiere un entero no negativo".into());
    }
    let replicas = n.parse::<u32>().map_err(|_| "scale fuera de rango")?;
    if replicas > MAX_REPLICAS {
        return Err("scale supera el límite de réplicas".into());
    }
    Ok(replicas)
}

/// Loading a dependency for startup does not authorize deleting its extra layers.
pub fn permite_reduccion(nombre: &str, objetivos: &[&str], escalas: &[Escala]) -> bool {
    objetivos.is_empty() || objetivos.contains(&nombre) || escalas.iter().any(|e| e.servicio == nombre)
}

/// Match only canonical instance names. A foreign prefix is not ownership.
pub fn indice(base: &str, candidato: &str) -> Option<u32> {
    if base == candidato { return Some(1); }
    let sufijo = candidato.strip_prefix(base)?.strip_prefix('-')?;
    let n = cantidad(sufijo).ok()?;
    (n >= 2 && n.to_string() == sufijo).then_some(n)
}

/// Service recorded in an ownership marker, only if the marker was written by
/// exactly this file set and project.
pub fn servicio_marcado<'a>(marca: &'a str, identidad: &str, proyecto: &str) -> Option<&'a str> {
    let servicio = marca.strip_prefix("SOCKER-COMPOSE v1\n")?
        .strip_prefix(identidad)?.strip_prefix('\n')?
        .strip_prefix(proyecto)?.strip_prefix('\n')?
        .split_once('\n')?.0;
    crate::nombre_valido(servicio).ok().map(|_| servicio)
}

/// An owned container is an orphan when no service of the complete model
/// (every profile active) could have created it under that name.
pub fn es_huerfano(modelo: &Proyecto, servicio: &str, contenedor: &str) -> bool {
    !modelo.servicios.iter().any(|s| s.nombre == servicio
        && indice(&s.contenedor, contenedor).is_some_and(|i| i == 1 || !s.nombre_explicito))
}

impl Escala {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let (s, n) = spec.split_once('=').ok_or("scale requiere SERVICIO=N")?;
        crate::nombre_valido(s)?;
        Ok(Self { servicio: s.into(), replicas: cantidad(n)? })
    }
}

/// CLI overrides declared counts; callers must retain the effective count
/// until the actual instances are reconciled. This is a pure planner, not a
/// promise that DNS, health dependencies or deletion are implemented.
pub fn planificar(proyecto: &Proyecto, declaradas: &[Escala], cli: &[Escala]) -> Result<Vec<Instancia>, String> {
    for conjunto in [declaradas, cli] {
        let mut vistos = Vec::new();
        for e in conjunto {
            if e.replicas > MAX_REPLICAS || vistos.contains(&e.servicio.as_str())
                || !proyecto.servicios.iter().any(|s| s.nombre == e.servicio) {
                return Err("scale: servicio desconocido, repetido o límite excedido".into());
            }
            vistos.push(e.servicio.as_str());
        }
    }
    let cuenta = |nombre: &str| cli.iter().chain(declaradas).find(|e| e.servicio == nombre)
        .map_or_else(|| proyecto.servicios.iter().find(|s| s.nombre == nombre)
            .and_then(|s| s.replicas).unwrap_or(1), |e| e.replicas);
    let mut instancias = Vec::new();
    let mut nombres = Vec::new();
    let mut ips = Vec::new();
    for s in &proyecto.servicios {
        let n = cuenta(&s.nombre);
        if n > 1 {
            if s.red != crate::Red::Propia {
                return Err(format!("scale requiere red propia en {}", s.nombre));
            }
            if s.nombre_explicito || s.contenedor != format!("{}-{}", proyecto.nombre, s.nombre) {
                return Err(format!("scale no admite container_name fijo en {}", s.nombre));
            }
            if !s.tcp.is_empty() || !s.udp.is_empty() {
                return Err(format!("scale no admite puertos publicados fijos en {}", s.nombre));
            }
        }
        if n != 0 && s.depende.iter().any(|d| cuenta(d) == 0) {
            return Err(format!("{} depende de un servicio escalado a cero", s.nombre));
        }
        for i in 1..=n {
            if instancias.len() >= MAX_INSTANCIAS {
                return Err("demasiadas instancias Compose".into());
            }
            let nombre = if i == 1 { s.contenedor.clone() } else { format!("{}-{i}", s.contenedor) };
            crate::nombre_valido(&nombre)?;
            if nombres.contains(&nombre) {
                return Err(format!("scale: nombre de contenedor duplicado {nombre}"));
            }
            nombres.push(nombre.clone());
            if s.red == crate::Red::Propia {
                let ip = crate::ip_de_red(&nombre);
                if ips.contains(&ip) {
                    return Err("scale: colisión de subred de contenedor".into());
                }
                ips.push(ip);
            }
            instancias.push(Instancia { servicio: s.nombre.clone(), contenedor: nombre, replica: i });
        }
    }
    Ok(instancias)
}

/// Expand the validated desired plan into independent container configs.
pub fn materializar(proyecto: &Proyecto, cli: &[Escala]) -> Result<Vec<super::Servicio>, String> {
    planificar(proyecto, &[], cli)?.into_iter().map(|i| {
        let mut s = proyecto.servicios.iter().find(|s| s.nombre == i.servicio)
            .ok_or("servicio desconocido")?.clone();
        s.contenedor = i.contenedor;
        s.replicas = None;
        s.replica = i.replica;
        Ok(s)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::parsear;

    #[test]
    fn reduccion_respeta_el_alcance_del_comando() {
        let escala = [Escala::parse("worker=1").unwrap()];
        assert!(permite_reduccion("worker", &[], &[]));
        assert!(permite_reduccion("worker", &["client", "worker"], &[]));
        assert!(!permite_reduccion("worker", &["client"], &[]));
        assert!(!permite_reduccion("db", &["client"], &escala));
        assert!(permite_reduccion("worker", &["client"], &escala));
    }

    #[test]
    fn huerfanos_exigen_marca_exacta_y_modelo_completo() {
        let marca = "SOCKER-COMPOSE v1\n/a/compose.yml\t/a/dev.yml\ndemo\nviejo\n0123\n";
        let id = "/a/compose.yml\t/a/dev.yml";
        assert_eq!(servicio_marcado(marca, id, "demo"), Some("viejo"));
        assert_eq!(servicio_marcado(marca, "/a/compose.yml", "demo"), None);
        assert_eq!(servicio_marcado(marca, id, "dem"), None);
        assert_eq!(servicio_marcado("one-off v1\n", id, "demo"), None);
        assert_eq!(servicio_marcado("SOCKER-COMPOSE v1\n/a\ndemo\n../x\n", "/a", "demo"), None);

        let yaml = "services:\n  web:\n    image: minima\n  job:\n    image: minima\n    profiles: [jobs]\n  fijo:\n    image: minima\n    container_name: propio\n";
        let modelo = super::super::parsear_seleccion(&[yaml], "demo", None, "", "", &["*"],
            super::super::Seleccion::ConDependencias(&[]), |_| Ok(None)).unwrap();
        // A service of an inactive profile and extra replicas are not orphans.
        for (servicio, contenedor) in [("web", "demo-web"), ("web", "demo-web-3"), ("job", "demo-job"), ("fijo", "propio")] {
            assert!(!es_huerfano(&modelo, servicio, contenedor), "{contenedor}");
        }
        // Removed services and names a service no longer uses are.
        for (servicio, contenedor) in [("viejo", "demo-viejo"), ("fijo", "demo-fijo"), ("fijo", "propio-2"), ("web", "demo-job")] {
            assert!(es_huerfano(&modelo, servicio, contenedor), "{contenedor}");
        }
    }

    #[test]
    fn scale_precedencia_nombres_estables_y_cero() {
        let p = parsear("services:\n  worker:\n    image: minima\n  extra:\n    image: minima\n", "demo", None).unwrap();
        let base = [Escala::parse("worker=2").unwrap()];
        let cli = [Escala::parse("worker=3").unwrap(), Escala::parse("extra=0").unwrap()];
        let plan = planificar(&p, &base, &cli).unwrap();
        assert_eq!(plan.iter().map(|i| i.contenedor.as_str()).collect::<Vec<_>>(), ["demo-worker", "demo-worker-2", "demo-worker-3"]);
        assert_eq!(plan[2].replica, 3);
        assert!(planificar(&p, &[], &[Escala::parse("missing=2").unwrap()]).is_err());
        assert!(planificar(&p, &[], &[base[0].clone(), base[0].clone()]).is_err());
    }

    #[test]
    fn declaradas_cli_y_nombres_canonicos() {
        let yaml = "services:\n  worker:\n    image: minima\n    deploy:\n      replicas: 2\n";
        let p = parsear(yaml, "demo", None).unwrap();
        assert_eq!(materializar(&p, &[]).unwrap().len(), 2);
        let s = materializar(&p, &[Escala::parse("worker=3").unwrap()]).unwrap();
        assert_eq!(s[2].contenedor, "demo-worker-3");
        assert_eq!(s[2].nombre, "worker");
        assert_eq!(s[2].replicas, None);
        assert_eq!(s[2].replica, 3);
        assert_eq!(s[0].replica, 1);
        assert!(materializar(&p, &[Escala::parse("worker=0").unwrap()]).unwrap().is_empty());
        assert_eq!(indice("demo-worker", "demo-worker"), Some(1));
        assert_eq!(indice("demo-worker", "demo-worker-2"), Some(2));
        for n in ["demo-worker-1", "demo-worker-02", "demo-worker-65", "demo-worker-other", "demo-worker2"] {
            assert_eq!(indice("demo-worker", n), None);
        }
        assert!(parsear(&format!("{yaml}    scale: 3\n"), "demo", None).is_err());
    }

    #[test]
    fn scale_rechaza_puertos_nombres_y_dependencias_invalidas() {
        let e = [Escala::parse("app=2").unwrap()];
        for campo in ["    container_name: custom\n", "    container_name: demo-app\n", "    ports: ['8080:80']\n"] {
            let p = parsear(&format!("services:\n  app:\n    image: minima\n{campo}"), "demo", None).unwrap();
            assert!(planificar(&p, &[], &e).is_err());
        }
        let p = parsear("services:\n  app:\n    image: minima\n    depends_on: [db]\n  db:\n    image: minima\n", "demo", None).unwrap();
        assert!(planificar(&p, &[], &[Escala::parse("db=0").unwrap()]).is_err());
        for v in ["worker=-1", "worker=65", "worker=+1", "worker=1.5", "=2", "worker"] {
            assert!(Escala::parse(v).is_err());
        }
    }
}
